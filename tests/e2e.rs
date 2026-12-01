//! End-to-end tests of the write path. Every target is a regular temporary file standing in
//! for a drive (`FileTarget`); no test opens a physical disk.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kiln::engine::{self, FlashError, Options, Phase};
use kiln::job::{Job, JobEvent, Launch, Request};
use kiln::source::{self, Format};
use kiln::target::{AlignedBuf, BlockTarget, FileTarget};
use sha2::{Digest, Sha256};

const MIB: usize = 1 << 20;

/// Deterministic pseudo-random image with an MBR, `len` bytes (deliberately not a multiple of
/// the sector size, so padding is exercised).
fn image(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut v = Vec::with_capacity(len);
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    if len >= 512 {
        v[446..510].fill(0);
        v[446 + 4] = 0x0C;
        v[446 + 12..446 + 16].copy_from_slice(&1000u32.to_le_bytes());
        v[510] = 0x55;
        v[511] = 0xAA;
    }
    v
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn compress(data: &[u8], fmt: Format, dir: &Path) -> PathBuf {
    let p = dir.join(match fmt {
        Format::Raw => "disk.img",
        Format::Gzip => "disk.img.gz",
        Format::Xz => "disk.img.xz",
        Format::Zstd => "disk.img.zst",
        Format::Bzip2 => "disk.img.bz2",
        Format::Zip => "disk.zip",
    });
    let bytes: Vec<u8> = match fmt {
        Format::Raw => data.to_vec(),
        Format::Gzip => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        }
        Format::Bzip2 => {
            let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        }
        Format::Zstd => {
            ruzstd::encoding::compress_to_vec(data, ruzstd::encoding::CompressionLevel::Fastest)
        }
        Format::Xz => {
            let mut out = Vec::new();
            let mut w =
                lzma_rust2::XzWriter::new(&mut out, lzma_rust2::XzOptions::with_preset(1)).unwrap();
            w.write_all(data).unwrap();
            w.finish().unwrap();
            out
        }
        Format::Zip => {
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            w.add_directory("img/", opts).unwrap();
            w.start_file("img/README.txt", opts).unwrap();
            w.write_all(b"not the image").unwrap();
            w.start_file("img/disk.img", opts).unwrap();
            w.write_all(data).unwrap();
            w.finish().unwrap().into_inner()
        }
    };
    fs::write(&p, bytes).unwrap();
    p
}

/// A target file pre-filled with a pattern (an "old" disk), `cap` bytes.
fn old_disk(dir: &Path, cap: usize) -> PathBuf {
    let p = dir.join("drive.bin");
    let mut f = File::create(&p).unwrap();
    let block = vec![0xABu8; MIB];
    let mut left = cap;
    while left > 0 {
        let n = left.min(MIB);
        f.write_all(&block[..n]).unwrap();
        left -= n;
    }
    p
}

/// 1 MiB chunks (several per test image) and a callback for every chunk.
fn small_chunks() -> Options {
    Options {
        verify: true,
        chunk: MIB,
        progress_interval: Duration::ZERO,
    }
}

fn check_written(target: &Path, img: &[u8]) {
    let got = fs::read(target).unwrap();
    assert_eq!(&got[..img.len()], img, "image bytes on the drive");
    let pad_end = img.len().div_ceil(512) * 512;
    assert!(
        got[img.len()..pad_end].iter().all(|&b| b == 0),
        "sector padding is zero"
    );
    // The last MiB was wiped (old backup GPT gone), unless the image covers it.
    let cap = got.len();
    if pad_end < cap - MIB {
        assert!(got[cap - MIB..].iter().all(|&b| b == 0), "tail wiped");
    }
}

#[test]
fn every_format_writes_and_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(5 * MIB + 333);
    for fmt in [
        Format::Raw,
        Format::Gzip,
        Format::Xz,
        Format::Zstd,
        Format::Bzip2,
        Format::Zip,
    ] {
        let src_path = compress(&img, fmt, dir.path());
        let info = source::probe(src_path.to_str().unwrap()).unwrap();
        assert_eq!(info.format, fmt);
        match fmt {
            Format::Raw | Format::Xz | Format::Zip => {
                assert_eq!(
                    info.image_size,
                    Some(img.len() as u64),
                    "{fmt:?} size known"
                )
            }
            // ruzstd's encoder does not store the content size (zstd's CLI does; see
            // `zstd_frames_with_content_size`).
            Format::Gzip | Format::Bzip2 | Format::Zstd => assert_eq!(info.image_size, None),
        }
        let target = old_disk(dir.path(), 16 * MIB);
        let mut t = FileTarget::open(&target, 512).unwrap();
        let mut src = source::open(src_path.to_str().unwrap()).unwrap();
        let mut phases = Vec::new();
        let report = engine::flash(
            &mut src,
            &mut t,
            &small_chunks(),
            &AtomicBool::new(false),
            &mut |p| {
                if phases.last() != Some(&p.phase) {
                    phases.push(p.phase);
                }
                if let Some(f) = p.fraction {
                    assert!((0.0..=1.0).contains(&f), "{fmt:?} fraction {f}");
                }
            },
        )
        .unwrap_or_else(|e| panic!("{fmt:?}: {e}"));
        drop(t);
        assert_eq!(report.image_bytes, img.len() as u64, "{fmt:?}");
        assert_eq!(report.sha256, sha(&img), "{fmt:?}");
        assert_eq!(report.verified, Some(true), "{fmt:?}");
        assert_eq!(
            phases,
            [
                Phase::Preparing,
                Phase::Writing,
                Phase::Finishing,
                Phase::Verifying
            ],
            "{fmt:?}"
        );
        check_written(&target, &img);
        fs::remove_file(&src_path).unwrap();
    }
}

/// zstd frames made of raw blocks, each declaring its content size, like `zstd` writes for
/// files and `pzstd` writes in several frames.
fn zstd_raw_frames(data: &[u8], frame: usize) -> Vec<u8> {
    let mut out = Vec::new();
    // A skippable frame first (seen in pzstd output).
    out.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(b"skip");
    for part in data.chunks(frame) {
        out.extend_from_slice(&0xFD2F_B528u32.to_le_bytes());
        // FCS flag 3 (8 bytes), single segment, no checksum, no dictionary.
        out.push(0b1110_0000);
        out.extend_from_slice(&(part.len() as u64).to_le_bytes());
        let blocks: Vec<&[u8]> = part.chunks(128 * 1024).collect();
        for (i, b) in blocks.iter().enumerate() {
            let last = (i + 1 == blocks.len()) as u32;
            let h = last | ((b.len() as u32) << 3);
            out.extend_from_slice(&h.to_le_bytes()[..3]);
            out.extend_from_slice(b);
        }
    }
    out
}

#[test]
fn zstd_frames_with_content_size() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(3 * MIB + 77);
    let p = dir.path().join("multi.img.zst");
    fs::write(&p, zstd_raw_frames(&img, MIB)).unwrap();
    let info = source::probe(p.to_str().unwrap()).unwrap();
    assert_eq!(info.format, Format::Zstd);
    assert_eq!(info.image_size, Some(img.len() as u64));
    let target = old_disk(dir.path(), 8 * MIB);
    let mut t = FileTarget::open(&target, 512).unwrap();
    let mut src = source::open(p.to_str().unwrap()).unwrap();
    let r = engine::flash(
        &mut src,
        &mut t,
        &small_chunks(),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(r.sha256, sha(&img));
    drop(t);
    check_written(&target, &img);
}

#[test]
fn image_larger_than_drive_is_refused_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(3 * MIB);
    let src_path = compress(&img, Format::Raw, dir.path());
    let target = old_disk(dir.path(), 2 * MIB);
    let mut t = FileTarget::open(&target, 512).unwrap();
    let mut src = source::open(src_path.to_str().unwrap()).unwrap();
    let e = engine::flash(
        &mut src,
        &mut t,
        &small_chunks(),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(e, FlashError::ImageTooLarge { touched: false, .. }),
        "{e:?}"
    );
    assert_eq!(e.drive_state(), "The drive was not modified.");
    drop(t);
    assert!(
        fs::read(&target).unwrap().iter().all(|&b| b == 0xAB),
        "drive untouched"
    );
}

#[test]
fn image_larger_than_drive_with_unknown_size_stops_at_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(3 * MIB + 10);
    let src_path = compress(&img, Format::Gzip, dir.path());
    let target = old_disk(dir.path(), 2 * MIB);
    let mut t = FileTarget::open(&target, 512).unwrap();
    let mut src = source::open(src_path.to_str().unwrap()).unwrap();
    let e = engine::flash(
        &mut src,
        &mut t,
        &small_chunks(),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(e, FlashError::ImageTooLarge { touched: true, .. }),
        "{e:?}"
    );
    drop(t);
    // Nothing was written past the end (the file did not grow) and the start is wiped, so
    // the half-written drive does not look like a valid disk.
    let got = fs::read(&target).unwrap();
    assert_eq!(got.len(), 2 * MIB);
    assert!(
        got[..512].iter().all(|&b| b == 0),
        "partition table cleared"
    );
}

#[test]
fn image_exactly_the_drive_size_fits() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(4 * MIB);
    let src_path = compress(&img, Format::Bzip2, dir.path());
    let target = old_disk(dir.path(), 4 * MIB);
    let mut t = FileTarget::open(&target, 512).unwrap();
    let mut src = source::open(src_path.to_str().unwrap()).unwrap();
    let r = engine::flash(
        &mut src,
        &mut t,
        &small_chunks(),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(r.verified, Some(true));
    drop(t);
    assert_eq!(fs::read(&target).unwrap(), img);
}

#[test]
fn cancel_reports_partial_write_and_leaves_no_partition_table() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(12 * MIB);
    let src_path = compress(&img, Format::Raw, dir.path());
    let target = old_disk(dir.path(), 16 * MIB);
    let mut t = FileTarget::open(&target, 512).unwrap();
    let mut src = source::open(src_path.to_str().unwrap()).unwrap();
    let cancel = AtomicBool::new(false);
    let e = engine::flash(&mut src, &mut t, &small_chunks(), &cancel, &mut |p| {
        if p.phase == Phase::Writing && p.done >= 4 * MIB as u64 {
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap_err();
    match &e {
        FlashError::Cancelled { phase, written } => {
            assert_eq!(*phase, Phase::Writing);
            assert!(
                *written >= 3 * MIB as u64 && *written < 12 * MIB as u64,
                "{written}"
            );
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert!(e.drive_state().contains("partly written"));
    drop(t);
    let got = fs::read(&target).unwrap();
    // The first chunk (with the image's MBR) is written last, so after a cancel the drive
    // starts with zeros, not with a partition table pointing at missing data.
    assert!(got[..MIB].iter().all(|&b| b == 0), "head not written");
    assert_eq!(
        &got[MIB..2 * MIB],
        &img[MIB..2 * MIB],
        "some data was written"
    );
    assert!(
        got[12 * MIB..15 * MIB].iter().all(|&b| b == 0xAB),
        "rest untouched"
    );
}

#[test]
fn cancel_during_verify_is_reported_as_unverified() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(6 * MIB);
    let src_path = compress(&img, Format::Raw, dir.path());
    let target = old_disk(dir.path(), 8 * MIB);
    let mut t = FileTarget::open(&target, 512).unwrap();
    let mut src = source::open(src_path.to_str().unwrap()).unwrap();
    let cancel = AtomicBool::new(false);
    let e = engine::flash(&mut src, &mut t, &small_chunks(), &cancel, &mut |p| {
        if p.phase == Phase::Verifying && p.done > 0 {
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap_err();
    assert!(
        matches!(
            e,
            FlashError::Cancelled {
                phase: Phase::Verifying,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(e.drive_state().contains("not verified"));
    drop(t);
    assert_eq!(&fs::read(&target).unwrap()[..img.len()], &img[..]);
}

/// A drive that returns a flipped bit on read: verification must catch it.
struct Flaky(FileTarget);

impl BlockTarget for Flaky {
    fn describe(&self) -> String {
        self.0.describe()
    }
    fn capacity(&self) -> u64 {
        self.0.capacity()
    }
    fn sector_size(&self) -> u32 {
        self.0.sector_size()
    }
    fn write_at(&mut self, o: u64, b: &[u8]) -> std::io::Result<()> {
        self.0.write_at(o, b)
    }
    fn read_at(&mut self, o: u64, b: &mut [u8]) -> std::io::Result<()> {
        self.0.read_at(o, b)?;
        if o <= 3 * MIB as u64 && o + b.len() as u64 > 3 * MIB as u64 {
            let i = (3 * MIB as u64 - o) as usize;
            b[i] ^= 0x10;
        }
        Ok(())
    }
    fn sync(&mut self) -> std::io::Result<()> {
        self.0.sync()
    }
}

#[test]
fn verification_catches_bad_reads() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(5 * MIB);
    let src_path = compress(&img, Format::Zstd, dir.path());
    let target = old_disk(dir.path(), 8 * MIB);
    let mut t = Flaky(FileTarget::open(&target, 512).unwrap());
    let mut src = source::open(src_path.to_str().unwrap()).unwrap();
    let e = engine::flash(
        &mut src,
        &mut t,
        &small_chunks(),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(matches!(e, FlashError::VerifyMismatch { .. }), "{e:?}");
}

#[test]
fn write_errors_are_reported_with_offset() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(6 * MIB);
    let src_path = compress(&img, Format::Raw, dir.path());
    let target = old_disk(dir.path(), 8 * MIB);
    let mut t = FileTarget::open(&target, 512).unwrap();
    t.fail_at = Some(3 * MIB as u64 + 100);
    let mut src = source::open(src_path.to_str().unwrap()).unwrap();
    let e = engine::flash(
        &mut src,
        &mut t,
        &small_chunks(),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap_err();
    match e {
        FlashError::Write { offset, .. } => assert_eq!(offset, 3 * MIB as u64),
        other => panic!("{other:?}"),
    }
}

#[test]
fn corrupt_archive_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(4 * MIB);
    let p = compress(&img, Format::Xz, dir.path());
    let mut bytes = fs::read(&p).unwrap();
    let mid = bytes.len() / 2;
    for b in &mut bytes[mid..mid + 64] {
        *b ^= 0x5A;
    }
    fs::write(&p, &bytes).unwrap();
    let target = old_disk(dir.path(), 8 * MIB);
    let mut t = FileTarget::open(&target, 512).unwrap();
    let mut src = source::open(p.to_str().unwrap()).unwrap();
    let e = engine::flash(
        &mut src,
        &mut t,
        &small_chunks(),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(matches!(e, FlashError::Source(_)), "{e:?}");
}

#[test]
fn unaligned_sector_sizes_and_4k_drives() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(2 * MIB + 1);
    let src_path = compress(&img, Format::Raw, dir.path());
    let target = old_disk(dir.path(), 4 * MIB);
    let mut t = FileTarget::open(&target, 4096).unwrap();
    let mut src = source::open(src_path.to_str().unwrap()).unwrap();
    let r = engine::flash(
        &mut src,
        &mut t,
        &small_chunks(),
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(r.verified, Some(true));
    drop(t);
    let got = fs::read(&target).unwrap();
    assert_eq!(&got[..img.len()], &img[..]);
    assert!(got[img.len()..2 * MIB + 4096].iter().all(|&b| b == 0));
}

fn wait(job: &Job) -> Result<engine::Report, FlashError> {
    loop {
        match job.recv_timeout(Duration::from_secs(60)) {
            Some(JobEvent::Finished(r)) => return r,
            Some(_) => {}
            None => panic!("job timed out"),
        }
    }
}

fn file_request(img: &Path, target: &Path) -> Request {
    Request {
        image: img.to_string_lossy().into_owned(),
        drive: target.to_string_lossy().into_owned(),
        expect_size: fs::metadata(target).unwrap().len(),
        verify: true,
        allow_hidden: false,
        target_file: Some(target.to_path_buf()),
    }
}

#[test]
fn job_in_process() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(3 * MIB + 7);
    let src = compress(&img, Format::Gzip, dir.path());
    let target = old_disk(dir.path(), 8 * MIB);
    let job = Job::start(file_request(&src, &target), Launch::InProcess);
    let r = wait(&job).unwrap();
    assert_eq!(r.sha256, sha(&img));
    check_written(&target, &img);
}

#[test]
fn job_through_helper_process() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(3 * MIB + 7);
    let src = compress(&img, Format::Zip, dir.path());
    let target = old_disk(dir.path(), 8 * MIB);
    let job = Job::start(
        file_request(&src, &target),
        Launch::PlainHelper {
            exe: PathBuf::from(env!("CARGO_BIN_EXE_kiln")),
        },
    );
    let mut progress = 0;
    let r = loop {
        match job.recv_timeout(Duration::from_secs(60)) {
            Some(JobEvent::Finished(r)) => break r,
            Some(JobEvent::Progress(_)) => progress += 1,
            Some(JobEvent::Status(_)) => {}
            None => panic!("helper timed out"),
        }
    }
    .unwrap();
    assert!(progress > 0, "progress lines arrive from the helper");
    assert_eq!(r.verified, Some(true));
    assert_eq!(r.sha256, sha(&img));
    check_written(&target, &img);
}

#[test]
fn helper_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(96 * MIB);
    let src = compress(&img, Format::Raw, dir.path());
    let target = old_disk(dir.path(), 100 * MIB);
    let job = Job::start(
        file_request(&src, &target),
        Launch::PlainHelper {
            exe: PathBuf::from(env!("CARGO_BIN_EXE_kiln")),
        },
    );
    let r = loop {
        match job.recv_timeout(Duration::from_secs(60)) {
            Some(JobEvent::Progress(p)) if p.phase == Phase::Writing => job.cancel(),
            Some(JobEvent::Finished(r)) => break r,
            Some(_) => {}
            None => panic!("helper timed out"),
        }
    };
    match r {
        Err(FlashError::Cancelled { .. }) => {}
        // On a very fast disk the whole write can finish before the cancel file is seen.
        Ok(_) => eprintln!("note: helper finished before the cancel arrived"),
        Err(e) => panic!("unexpected error {e:?}"),
    }
}

#[test]
fn cli_write_to_file_and_info() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(2 * MIB + 99);
    let src = compress(&img, Format::Zstd, dir.path());
    let target = old_disk(dir.path(), 4 * MIB);
    let exe = env!("CARGO_BIN_EXE_kiln");
    let out = Command::new(exe)
        .args([
            "write",
            src.to_str().unwrap(),
            "--to-file",
            target.to_str().unwrap(),
            "--yes",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("verified"), "{stdout}");
    assert!(stdout.contains(&sha(&img)), "{stdout}");
    check_written(&target, &img);

    let out = Command::new(exe)
        .args(["info", src.to_str().unwrap()])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(
        stdout.contains("zstd") && stdout.contains("disk image"),
        "{stdout}"
    );

    // Too large, size known in advance: refused with the safety exit code, target untouched.
    let raw = compress(&img, Format::Raw, dir.path());
    let small = dir.path().join("small.bin");
    fs::write(&small, vec![0xCDu8; MIB]).unwrap();
    let out = Command::new(exe)
        .args([
            "write",
            raw.to_str().unwrap(),
            "--to-file",
            small.to_str().unwrap(),
            "--yes",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(fs::read(&small).unwrap().iter().all(|&b| b == 0xCD));
}

#[test]
fn cli_refuses_unknown_drive() {
    let out = Command::new(env!("CARGO_BIN_EXE_kiln"))
        .args(["write", "nothing.img", "--to", "PhysicalDrive999", "--yes"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

/// Serve one file over plain HTTP on localhost, once.
fn serve_once(body: Vec<u8>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        // probe() and open() each make a request; serve a few.
        for _ in 0..4 {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let mut req = [0u8; 4096];
            let _ = s.read(&mut req);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(&body);
        }
    });
    format!("http://{addr}/images/disk.img.gz")
}

#[test]
fn write_from_url() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(3 * MIB + 5);
    let gz = fs::read(compress(&img, Format::Gzip, dir.path())).unwrap();
    let url = serve_once(gz.clone());
    let mut src = source::open(&url).unwrap();
    assert_eq!(src.info.format, Format::Gzip);
    assert_eq!(src.info.raw_size, Some(gz.len() as u64));
    assert_eq!(src.info.name, "disk.img.gz");
    let target = old_disk(dir.path(), 8 * MIB);
    let mut t = FileTarget::open(&target, 512).unwrap();
    let mut last_fraction = 0.0;
    let r = engine::flash(
        &mut src,
        &mut t,
        &small_chunks(),
        &AtomicBool::new(false),
        &mut |p| {
            if p.phase == Phase::Writing {
                last_fraction = p.fraction.unwrap_or(0.0);
            }
        },
    )
    .unwrap();
    assert_eq!(r.sha256, sha(&img));
    assert!(
        last_fraction > 0.9,
        "progress from the download position: {last_fraction}"
    );
    drop(t);
    check_written(&target, &img);
}

#[test]
fn aligned_buffer_reuse() {
    // Sanity check of the public buffer type used by targets.
    let b = AlignedBuf::new(MIB + 1);
    assert_eq!(b.len() % 4096, 0);
}
