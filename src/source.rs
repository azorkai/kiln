//! Image sources: a local file or an https URL, plain or compressed. Compressed images are
//! decoded as a stream while writing; nothing is extracted to a temporary file.
//!
//! The format is detected from the file's magic bytes, not its name, so a mislabelled
//! `.img` that is really xz still works.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Format {
    Raw,
    Gzip,
    Xz,
    Zstd,
    Bzip2,
    Zip,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::Raw => "uncompressed",
            Format::Gzip => "gzip",
            Format::Xz => "xz",
            Format::Zstd => "zstd",
            Format::Bzip2 => "bzip2",
            Format::Zip => "zip",
        }
    }

    pub fn is_compressed(self) -> bool {
        self != Format::Raw
    }

    /// Detect from the first bytes of the file.
    pub fn sniff(head: &[u8]) -> Format {
        if head.starts_with(&[0x1f, 0x8b]) {
            Format::Gzip
        } else if head.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0x00]) {
            Format::Xz
        } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) || is_zstd_skippable(head) {
            Format::Zstd
        } else if head.len() >= 4 && head.starts_with(b"BZh") && (b'1'..=b'9').contains(&head[3]) {
            Format::Bzip2
        } else if head.starts_with(b"PK\x03\x04") {
            Format::Zip
        } else {
            Format::Raw
        }
    }
}

#[derive(Debug, Error)]
pub enum SourceError {
    #[error("cannot open {path}: {source}")]
    Open { path: String, source: io::Error },
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("the zip archive is invalid: {0}")]
    Zip(String),
    #[error(
        "the zip archive contains {0} files; kiln writes a zip only when it holds exactly one image. Extract it and pick the image file."
    )]
    ZipAmbiguous(usize),
    #[error("the zip archive contains no image file")]
    ZipEmpty,
    #[error("\"{0}\" in the zip is encrypted; extract it first")]
    ZipEncrypted(String),
    #[error(
        "\"{name}\" in the zip uses the {method} compression method; kiln reads stored and deflated zip entries. Extract the image first."
    )]
    ZipMethod { name: String, method: String },
    #[error("download failed: {0}")]
    Download(String),
    #[error("writing from a URL is not available in this build")]
    NoDownload,
    #[error("the file is empty")]
    Empty,
}

/// What we know about an image before writing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceInfo {
    /// Local path or URL, as given.
    pub location: String,
    /// File name for display.
    pub name: String,
    pub format: Format,
    /// Size of the file (or download) itself, when known.
    pub raw_size: Option<u64>,
    /// Size of the uncompressed image, when it can be known without decoding it all:
    /// plain files, xz (from its index), zstd (frame headers), zip (directory).
    pub image_size: Option<u64>,
    /// For zip archives, the entry being written.
    pub inner_name: Option<String>,
}

impl SourceInfo {
    pub fn is_url(&self) -> bool {
        is_url(&self.location)
    }
}

pub fn is_url(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://")
}

/// An open image: a reader yielding the uncompressed bytes.
pub struct OpenedSource {
    pub reader: Box<dyn Read + Send>,
    pub info: SourceInfo,
    /// Bytes consumed from the underlying file or download so far. With an unknown image
    /// size this drives the progress bar (compressed position / compressed size).
    pub raw_read: Arc<AtomicU64>,
}

struct Counting<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

fn file_name_of(location: &str) -> String {
    let trimmed = location.trim_end_matches(['/', '\\']);
    let no_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    no_query
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(location)
        .to_string()
}

fn open_file(path: &Path) -> Result<File, SourceError> {
    File::open(path).map_err(|e| SourceError::Open {
        path: path.display().to_string(),
        source: e,
    })
}

/// Inspect an image without writing anything. For a URL this starts the download, reads the
/// first bytes and stops.
pub fn probe(location: &str) -> Result<SourceInfo, SourceError> {
    if is_url(location) {
        let opened = open(location)?;
        return Ok(opened.info);
    }
    let path = Path::new(location);
    let mut f = open_file(path)?;
    let raw_size = f.metadata()?.len();
    if raw_size == 0 {
        return Err(SourceError::Empty);
    }
    let mut head = [0u8; 8];
    let n = crate::util::read_full(&mut f, &mut head)?;
    let format = Format::sniff(&head[..n]);
    let mut info = SourceInfo {
        location: location.to_string(),
        name: file_name_of(location),
        format,
        raw_size: Some(raw_size),
        image_size: None,
        inner_name: None,
    };
    match format {
        Format::Raw => info.image_size = Some(raw_size),
        Format::Xz => info.image_size = xz_uncompressed_size(&mut f).ok().flatten(),
        Format::Zstd => info.image_size = zstd_content_size(&mut f).ok().flatten(),
        Format::Zip => {
            let e = zip_entry(open_file(path)?)?;
            info.image_size = Some(e.size);
            info.inner_name = Some(e.name);
        }
        // gzip stores the size modulo 4 GiB, which is wrong for most disk images; bzip2
        // stores nothing.
        Format::Gzip | Format::Bzip2 => {}
    }
    Ok(info)
}

/// Open an image for reading its uncompressed bytes from the start.
pub fn open(location: &str) -> Result<OpenedSource, SourceError> {
    let raw_read = Arc::new(AtomicU64::new(0));
    if is_url(location) {
        return open_url(location, raw_read);
    }
    let info = probe(location)?;
    let path = Path::new(location);
    if info.format == Format::Zip {
        let file = open_file(path)?;
        let entry = zip_entry(file)?;
        let mut file = open_file(path)?;
        file.seek(SeekFrom::Start(entry.data_start))?;
        raw_read.store(entry.data_start, Ordering::Relaxed);
        let limited = Counting {
            inner: BufReader::with_capacity(1 << 20, file),
            count: raw_read.clone(),
        }
        .take(entry.compressed_size);
        let decoded: Box<dyn Read + Send> = if entry.deflated {
            Box::new(flate2::read::DeflateDecoder::new(limited))
        } else {
            Box::new(limited)
        };
        let reader = Box::new(CrcCheck {
            inner: decoded,
            hasher: crc32fast::Hasher::new(),
            expected: entry.crc32,
            size: entry.size,
            seen: 0,
            name: entry.name,
        });
        return Ok(OpenedSource {
            reader,
            info,
            raw_read,
        });
    }
    let file = open_file(path)?;
    let counted = Counting {
        inner: file,
        count: raw_read.clone(),
    };
    let reader = decoder(info.format, Box::new(counted));
    Ok(OpenedSource {
        reader,
        info,
        raw_read,
    })
}

/// Wrap a raw byte stream in the decoder for `format` (not zip).
fn decoder(format: Format, raw: Box<dyn Read + Send>) -> Box<dyn Read + Send> {
    let buffered = BufReader::with_capacity(1 << 20, raw);
    match format {
        Format::Raw | Format::Zip => Box::new(buffered),
        Format::Gzip => Box::new(flate2::read::MultiGzDecoder::new(buffered)),
        Format::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(buffered)),
        Format::Xz => Box::new(lzma_rust2::XzReader::new(buffered, true)),
        Format::Zstd => Box::new(ZstdMulti::new(buffered)),
    }
}

#[cfg(feature = "download")]
fn open_url(url: &str, raw_read: Arc<AtomicU64>) -> Result<OpenedSource, SourceError> {
    let resp = ureq::get(url)
        .header("User-Agent", concat!("kiln/", env!("CARGO_PKG_VERSION")))
        .call()
        .map_err(|e| SourceError::Download(e.to_string()))?;
    let raw_size = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let body = resp.into_body().into_reader();
    let mut counted = Counting {
        inner: body,
        count: raw_read.clone(),
    };
    let mut head = vec![0u8; 8];
    let n = crate::util::read_full(&mut counted, &mut head)?;
    if n == 0 {
        return Err(SourceError::Empty);
    }
    head.truncate(n);
    let format = Format::sniff(&head);
    if format == Format::Zip {
        return Err(SourceError::Download(
            "zip archives cannot be written while downloading (their index is at the end); download the file first".into(),
        ));
    }
    let raw: Box<dyn Read + Send> = Box::new(io::Cursor::new(head).chain(counted));
    let info = SourceInfo {
        location: url.to_string(),
        name: file_name_of(url),
        format,
        raw_size,
        image_size: if format == Format::Raw {
            raw_size
        } else {
            None
        },
        inner_name: None,
    };
    Ok(OpenedSource {
        reader: decoder(format, raw),
        info,
        raw_read,
    })
}

#[cfg(not(feature = "download"))]
fn open_url(_url: &str, _raw_read: Arc<AtomicU64>) -> Result<OpenedSource, SourceError> {
    Err(SourceError::NoDownload)
}

/// The first `n` uncompressed bytes of an image (for the boot check).
pub fn read_head(location: &str, n: usize) -> Result<Vec<u8>, SourceError> {
    let mut s = open(location)?;
    let mut buf = vec![0u8; n];
    let got = crate::util::read_full(&mut s.reader, &mut buf)?;
    buf.truncate(got);
    Ok(buf)
}

// ---------------------------------------------------------------------------------------------
// zstd

/// A reader that can look ahead a few bytes without consuming them.
struct Peek<R> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
}

impl<R: Read> Peek<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            pos: 0,
        }
    }

    /// Up to `n` upcoming bytes (fewer only at the end of the stream).
    fn peek(&mut self, n: usize) -> io::Result<&[u8]> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        while self.buf.len() < n {
            let mut tmp = [0u8; 64];
            let want = (n - self.buf.len()).min(tmp.len());
            match self.inner.read(&mut tmp[..want]) {
                Ok(0) => break,
                Ok(k) => self.buf.extend_from_slice(&tmp[..k]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(&self.buf[..n.min(self.buf.len())])
    }

    fn skip(&mut self, mut n: u64) -> io::Result<()> {
        let buffered = ((self.buf.len() - self.pos) as u64).min(n);
        self.pos += buffered as usize;
        n -= buffered;
        if n > 0 {
            let copied = io::copy(&mut (&mut self.inner).take(n), &mut io::sink())?;
            if copied < n {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated zstd skippable frame",
                ));
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for Peek<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.buf.len() {
            let n = (self.buf.len() - self.pos).min(out.len());
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(out)
    }
}

fn is_zstd_skippable(magic: &[u8]) -> bool {
    magic.len() >= 4 && magic[0] & 0xF0 == 0x50 && magic[1..4] == [0x2A, 0x4D, 0x18]
}

/// zstd: ruzstd decodes one frame at a time; images made with pzstd or `zstd -T` may contain
/// several frames back to back, plus skippable frames.
struct ZstdMulti<R: Read> {
    inner: Option<Peek<R>>,
    frame: Option<ruzstd::decoding::StreamingDecoder<Peek<R>, ruzstd::decoding::FrameDecoder>>,
}

impl<R: Read> ZstdMulti<R> {
    fn new(inner: R) -> Self {
        Self {
            inner: Some(Peek::new(inner)),
            frame: None,
        }
    }
}

impl<R: Read> Read for ZstdMulti<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(dec) = self.frame.as_mut() {
                let n = dec.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                // Frame finished: take the reader back and look for another frame.
                let dec = self.frame.take().expect("frame present");
                self.inner = Some(dec.into_inner());
            }
            let Some(mut r) = self.inner.take() else {
                return Ok(0);
            };
            let head = r.peek(8)?;
            if head.is_empty() {
                return Ok(0);
            }
            if is_zstd_skippable(head) {
                if head.len() < 8 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated zstd skippable frame",
                    ));
                }
                let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as u64;
                r.skip(8 + len)?;
                self.inner = Some(r);
                continue;
            }
            let dec = ruzstd::decoding::StreamingDecoder::new(r)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            self.frame = Some(dec);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// zip

struct ZipEntry {
    name: String,
    data_start: u64,
    compressed_size: u64,
    size: u64,
    crc32: u32,
    deflated: bool,
}

fn is_metadata_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    lower.starts_with("__macosx/")
        || base == ".ds_store"
        || base.starts_with("._")
        || base.ends_with(".txt")
        || base.ends_with(".md")
        || base.ends_with(".sha256")
        || base.ends_with(".sha1")
        || base.ends_with(".md5")
        || base.ends_with(".sig")
        || base.ends_with(".asc")
        || base.ends_with(".json")
        || base.ends_with(".html")
}

fn zip_entry(file: File) -> Result<ZipEntry, SourceError> {
    let mut archive =
        zip::ZipArchive::new(BufReader::new(file)).map_err(|e| SourceError::Zip(e.to_string()))?;
    let mut candidates = Vec::new();
    let mut files = 0usize;
    for i in 0..archive.len() {
        let f = archive
            .by_index_raw(i)
            .map_err(|e| SourceError::Zip(e.to_string()))?;
        if f.is_dir() {
            continue;
        }
        files += 1;
        let name = f.name().map_err(|e| SourceError::Zip(e.to_string()))?;
        if !is_metadata_entry(&name) {
            candidates.push(i);
        }
    }
    let idx = match candidates.as_slice() {
        [] if files == 0 => return Err(SourceError::ZipEmpty),
        [] => return Err(SourceError::ZipEmpty),
        [one] => *one,
        many => return Err(SourceError::ZipAmbiguous(many.len())),
    };
    let f = archive
        .by_index_raw(idx)
        .map_err(|e| SourceError::Zip(e.to_string()))?;
    let name = f
        .name()
        .map_err(|e| SourceError::Zip(e.to_string()))?
        .to_string();
    if f.encrypted() {
        return Err(SourceError::ZipEncrypted(name));
    }
    let deflated = match f.compression() {
        zip::CompressionMethod::Stored => false,
        zip::CompressionMethod::Deflated => true,
        other => {
            return Err(SourceError::ZipMethod {
                name,
                method: format!("{other:?}"),
            });
        }
    };
    let data_start = f
        .data_start()
        .ok_or_else(|| SourceError::Zip("entry data offset unknown".into()))?;
    Ok(ZipEntry {
        name,
        data_start,
        compressed_size: f.compressed_size(),
        size: f.size(),
        crc32: f.crc32(),
        deflated,
    })
}

/// Checks a zip entry's CRC-32 and length once it is fully read.
struct CrcCheck {
    inner: Box<dyn Read + Send>,
    hasher: crc32fast::Hasher,
    expected: u32,
    size: u64,
    seen: u64,
    name: String,
}

impl Read for CrcCheck {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.seen += n as u64;
            return Ok(n);
        }
        if !buf.is_empty() {
            let crc = self.hasher.clone().finalize();
            if self.seen != self.size || crc != self.expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "\"{}\" in the zip is damaged (CRC or length mismatch)",
                        self.name
                    ),
                ));
            }
        }
        Ok(0)
    }
}

// ---------------------------------------------------------------------------------------------
// Uncompressed sizes from container metadata.

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut v: u64 = 0;
    for i in 0..9 {
        let b = *buf.get(*pos)?;
        *pos += 1;
        v |= ((b & 0x7f) as u64) << (7 * i);
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// Sum of the uncompressed sizes in the index of every stream of an .xz file.
pub(crate) fn xz_uncompressed_size<R: Read + Seek>(f: &mut R) -> io::Result<Option<u64>> {
    let mut end = f.seek(SeekFrom::End(0))?;
    let mut total: u64 = 0;
    let mut streams = 0;
    while end > 0 {
        // Stream padding: groups of four zero bytes.
        let mut word = [0u8; 4];
        f.seek(SeekFrom::Start(end - 4))?;
        f.read_exact(&mut word)?;
        if word == [0; 4] {
            end -= 4;
            continue;
        }
        if end < 24 {
            return Ok(None);
        }
        let mut footer = [0u8; 12];
        f.seek(SeekFrom::Start(end - 12))?;
        f.read_exact(&mut footer)?;
        if &footer[10..12] != b"YZ" {
            return Ok(None);
        }
        let backward =
            (u32::from_le_bytes([footer[4], footer[5], footer[6], footer[7]]) as u64 + 1) * 4;
        if backward + 12 > end || backward > 64 << 20 {
            return Ok(None);
        }
        let index_start = end - 12 - backward;
        let mut index = vec![0u8; backward as usize];
        f.seek(SeekFrom::Start(index_start))?;
        f.read_exact(&mut index)?;
        if index.first() != Some(&0) {
            return Ok(None);
        }
        let mut pos = 1;
        let Some(records) = read_varint(&index, &mut pos) else {
            return Ok(None);
        };
        let mut blocks_size: u64 = 0;
        for _ in 0..records {
            let (Some(unpadded), Some(uncompressed)) =
                (read_varint(&index, &mut pos), read_varint(&index, &mut pos))
            else {
                return Ok(None);
            };
            blocks_size += unpadded.div_ceil(4) * 4;
            total += uncompressed;
        }
        let stream_size = 12 + blocks_size + backward + 12;
        if stream_size > end {
            return Ok(None);
        }
        end -= stream_size;
        streams += 1;
        if streams > 10_000 {
            return Ok(None);
        }
    }
    Ok(Some(total))
}

/// Sum of the frame content sizes of a .zst file; `None` if any frame does not declare it.
pub(crate) fn zstd_content_size<R: Read + Seek>(f: &mut R) -> io::Result<Option<u64>> {
    let len = f.seek(SeekFrom::End(0))?;
    let mut pos = 0u64;
    let mut total = 0u64;
    let mut guard = 0u64;
    while pos < len {
        guard += 1;
        if guard > 50_000_000 {
            return Ok(None);
        }
        f.seek(SeekFrom::Start(pos))?;
        let mut magic = [0u8; 4];
        f.read_exact(&mut magic)?;
        let m = u32::from_le_bytes(magic);
        if m & 0xFFFF_FFF0 == 0x184D_2A50 {
            // Skippable frame.
            let mut sz = [0u8; 4];
            f.read_exact(&mut sz)?;
            pos += 8 + u32::from_le_bytes(sz) as u64;
            continue;
        }
        if m != 0xFD2F_B528 {
            return Ok(None);
        }
        let mut fhd = [0u8; 1];
        f.read_exact(&mut fhd)?;
        let fhd = fhd[0];
        let fcs_flag = fhd >> 6;
        let single = (fhd >> 5) & 1 == 1;
        let checksum = (fhd >> 2) & 1 == 1;
        let dict_size = [0u64, 1, 2, 4][(fhd & 3) as usize];
        let fcs_size = match (fcs_flag, single) {
            (0, false) => 0u64,
            (0, true) => 1,
            (1, _) => 2,
            (2, _) => 4,
            _ => 8,
        };
        let window = if single { 0 } else { 1 };
        let mut header = 5 + window + dict_size;
        if fcs_size == 0 {
            return Ok(None);
        }
        f.seek(SeekFrom::Start(pos + header))?;
        let mut fcs = [0u8; 8];
        f.read_exact(&mut fcs[..fcs_size as usize])?;
        let mut size = u64::from_le_bytes(fcs);
        if fcs_size == 2 {
            size += 256;
        }
        total += size;
        header += fcs_size;
        // Walk the blocks to find where the frame ends.
        let mut bpos = pos + header;
        loop {
            f.seek(SeekFrom::Start(bpos))?;
            let mut bh = [0u8; 3];
            f.read_exact(&mut bh)?;
            let h = u32::from_le_bytes([bh[0], bh[1], bh[2], 0]);
            let last = h & 1 == 1;
            let btype = (h >> 1) & 3;
            let bsize = (h >> 3) as u64;
            bpos += 3 + match btype {
                1 => 1, // RLE: one byte
                3 => return Ok(None),
                _ => bsize,
            };
            if last {
                break;
            }
        }
        if checksum {
            bpos += 4;
        }
        pos = bpos;
    }
    Ok(Some(total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn sniffing() {
        assert_eq!(Format::sniff(&[0x1f, 0x8b, 8, 0]), Format::Gzip);
        assert_eq!(
            Format::sniff(&[0xfd, b'7', b'z', b'X', b'Z', 0, 0]),
            Format::Xz
        );
        assert_eq!(Format::sniff(&[0x28, 0xb5, 0x2f, 0xfd, 0]), Format::Zstd);
        assert_eq!(Format::sniff(&[0x50, 0x2a, 0x4d, 0x18, 4, 0]), Format::Zstd);
        assert_eq!(Format::sniff(b"BZh9..."), Format::Bzip2);
        assert_eq!(Format::sniff(b"BZhx"), Format::Raw);
        assert_eq!(Format::sniff(b"PK\x03\x04"), Format::Zip);
        assert_eq!(Format::sniff(&[0u8; 8]), Format::Raw);
        assert_eq!(Format::sniff(&[]), Format::Raw);
    }

    #[test]
    fn names() {
        assert_eq!(file_name_of(r"C:\img\raspios.img.xz"), "raspios.img.xz");
        assert_eq!(
            file_name_of("https://example.com/a/b/debian.iso?x=1"),
            "debian.iso"
        );
        assert!(is_url("HTTPS://x"));
        assert!(!is_url("C:/https/x"));
    }

    #[test]
    fn varints() {
        let buf = [0x7f, 0x80, 0x01, 0xff, 0xff, 0x03];
        let mut p = 0;
        assert_eq!(read_varint(&buf, &mut p), Some(127));
        assert_eq!(read_varint(&buf, &mut p), Some(128));
        assert_eq!(read_varint(&buf, &mut p), Some(65535));
        assert_eq!(read_varint(&buf, &mut p), None);
    }

    #[test]
    fn metadata_entries() {
        assert!(is_metadata_entry("__MACOSX/._x.img"));
        assert!(is_metadata_entry("README.txt"));
        assert!(is_metadata_entry("dir/.DS_Store"));
        assert!(!is_metadata_entry("2024-raspios.img"));
        assert!(!is_metadata_entry("dir/disk.iso"));
    }

    #[test]
    fn zip_ambiguity() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("two.zip");
        let mut w = zip::ZipWriter::new(File::create(&p).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        w.start_file("a.img", opts).unwrap();
        w.write_all(&[1; 1000]).unwrap();
        w.start_file("b.img", opts).unwrap();
        w.write_all(&[2; 1000]).unwrap();
        w.finish().unwrap();
        assert!(matches!(
            probe(p.to_str().unwrap()),
            Err(SourceError::ZipAmbiguous(2))
        ));
    }
}
