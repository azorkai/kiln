//! Command-line interface: `kiln list`, `kiln info`, `kiln hash`, `kiln write`.
//! Uses the same policy, engine and helper as the window.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::bootcheck;
use crate::drive::{self, Drive};
use crate::engine::FlashError;
use crate::job::{Job, JobEvent, Launch, Request};
use crate::platform;
use crate::source;
use crate::util::{format_bytes, format_duration, format_rate};

pub const HELP: &str = "kiln - write disk images to USB drives and SD cards

USAGE:
  kiln                                   open the window
  kiln list [--all] [--json]             list drives (USB sticks and SD cards; --all: every drive)
  kiln info <image>                      show format, size and whether the image can boot from USB
  kiln hash <file>                       SHA-256 of a file (compare with the published checksum)
  kiln write <image> --to <drive> [--yes] [--no-verify] [--all]
                                         write an image to a drive and verify it
  kiln write <image> --to-file <file> [--no-verify]
                                         write into an existing regular file instead (for testing)
  kiln --version

<image> is a local file or an https:// URL: .iso .img .raw .bin, optionally compressed as
.xz .gz .zst .bz2, or a .zip holding one image.
<drive> is a name from `kiln list`: PhysicalDrive2 or 2 (Windows), sdb (Linux), disk4 (macOS).

kiln never lists the drive your system runs from as a target, and refuses to write it.";

/// Exit codes.
pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_REFUSED: i32 = 3;
pub const EXIT_CANCELLED: i32 = 130;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

fn install_ctrl_c() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        unsafe extern "system" fn handler(_ctrl: u32) -> windows_sys::core::BOOL {
            INTERRUPTED.store(true, Ordering::Relaxed);
            1
        }
        // SAFETY: registering a static handler.
        unsafe { SetConsoleCtrlHandler(Some(handler), 1) };
    }
    #[cfg(unix)]
    {
        extern "C" fn handler(_sig: libc::c_int) {
            INTERRUPTED.store(true, Ordering::Relaxed);
        }
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGINT, handler as *const () as libc::sighandler_t);
        }
    }
}

fn has(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

/// First argument that is not a flag or a flag's value.
fn positional(args: &[String]) -> Option<&str> {
    let with_value = ["--to", "--to-file"];
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if with_value.contains(&a.as_str()) {
            skip = true;
            continue;
        }
        if !a.starts_with("--") {
            return Some(a);
        }
    }
    None
}

/// Run a CLI command. `args` excludes the program name.
pub fn run(args: &[String]) -> i32 {
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let rest = &args[1.min(args.len())..];
    match cmd {
        "list" => list(rest),
        "info" => info(rest),
        "hash" => hash(rest),
        "write" => write(rest),
        "--version" | "-V" => {
            println!("kiln {}", env!("CARGO_PKG_VERSION"));
            EXIT_OK
        }
        "--help" | "-h" | "help" => {
            println!("{HELP}");
            EXIT_OK
        }
        other => {
            eprintln!("kiln: unknown command \"{other}\"\n\n{HELP}");
            EXIT_USAGE
        }
    }
}

fn mounts(d: &Drive) -> String {
    let m: Vec<String> = d
        .partitions
        .iter()
        .flat_map(|p| p.mounts.iter().cloned())
        .collect();
    if m.is_empty() {
        "-".into()
    } else {
        m.join(" ")
    }
}

fn list(args: &[String]) -> i32 {
    let all = has(args, "--all");
    let drives = match platform::list_drives() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("kiln: cannot list drives: {e}");
            return EXIT_FAILED;
        }
    };
    let shown: Vec<&Drive> = drives.iter().filter(|d| d.is_listed(all)).collect();
    if has(args, "--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&shown).unwrap_or_else(|_| "[]".into())
        );
        return EXIT_OK;
    }
    if shown.is_empty() {
        println!("No USB drives or SD cards found.");
        let hidden = drives.len();
        if !all && hidden > 0 {
            println!("({hidden} other drive(s) hidden; `kiln list --all` shows them.)");
        }
        return EXIT_OK;
    }
    println!(
        "{:<22} {:>9}  {:<5} {:<28} {:<14} STATUS",
        "DRIVE", "SIZE", "BUS", "NAME", "MOUNTED"
    );
    for d in &shown {
        let status = match d.blocked(all, None) {
            None => "ok".to_string(),
            Some(b) => b.to_string(),
        };
        println!(
            "{:<22} {:>9}  {:<5} {:<28} {:<14} {}",
            d.id,
            format_bytes(d.size),
            d.bus.label(),
            truncate(&d.name, 28),
            truncate(&mounts(d), 14),
            status
        );
    }
    let hidden = drives.len() - shown.len();
    if hidden > 0 {
        println!("({hidden} system or fixed drive(s) hidden; `kiln list --all` shows them.)");
    }
    EXIT_OK
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n.saturating_sub(1)).collect();
        format!("{t}~")
    }
}

fn describe_image(location: &str) -> Result<(source::SourceInfo, bootcheck::BootInfo), String> {
    let info = source::probe(location).map_err(|e| e.to_string())?;
    let head = source::read_head(location, bootcheck::HEAD_LEN).map_err(|e| e.to_string())?;
    Ok((info, bootcheck::inspect(&head)))
}

fn info(args: &[String]) -> i32 {
    let Some(img) = positional(args) else {
        eprintln!("usage: kiln info <image>");
        return EXIT_USAGE;
    };
    match describe_image(img) {
        Ok((i, b)) => {
            println!("image:      {}", i.name);
            if let Some(inner) = &i.inner_name {
                println!("inside:     {inner}");
            }
            println!("format:     {}", i.format.label());
            if let Some(r) = i.raw_size {
                println!("file size:  {} ({r} bytes)", format_bytes(r));
            }
            match i.image_size {
                Some(s) => println!("image size: {} ({s} bytes)", format_bytes(s)),
                None => println!("image size: unknown until decompressed"),
            }
            println!("boot:       {}", b.summary());
            if let Some(v) = &b.volume_id {
                println!("volume id:  {v}");
            }
            if let Some(w) = b.warning() {
                println!("\nwarning: {w}");
            }
            EXIT_OK
        }
        Err(e) => {
            eprintln!("kiln: {e}");
            EXIT_FAILED
        }
    }
}

fn hash(args: &[String]) -> i32 {
    let Some(file) = positional(args) else {
        eprintln!("usage: kiln hash <file>");
        return EXIT_USAGE;
    };
    install_ctrl_c();
    match crate::hash::sha256_file(std::path::Path::new(file), &INTERRUPTED, &mut |_, _| {}) {
        Ok(Some(h)) => {
            println!("{h}  {file}");
            EXIT_OK
        }
        Ok(None) => EXIT_CANCELLED,
        Err(e) => {
            eprintln!("kiln: {file}: {e}");
            EXIT_FAILED
        }
    }
}

fn confirm(prompt: &str) -> bool {
    eprint!("{prompt} ");
    let _ = io::stderr().flush();
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn write(args: &[String]) -> i32 {
    let Some(img) = positional(args) else {
        eprintln!("usage: kiln write <image> --to <drive> [--yes] [--no-verify] [--all]");
        return EXIT_USAGE;
    };
    let yes = has(args, "--yes") || has(args, "-y");
    let verify = !has(args, "--no-verify");
    let all = has(args, "--all");

    let (info, boot) = match describe_image(img) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("kiln: {e}");
            return EXIT_FAILED;
        }
    };
    let size_text = info
        .image_size
        .map(format_bytes)
        .unwrap_or_else(|| "unknown size".into());
    eprintln!(
        "image: {} ({}, {size_text})",
        info.name,
        info.format.label()
    );
    if let Some(w) = boot.warning() {
        eprintln!("warning: {w}");
        if !yes && !confirm("Write it anyway? [y/N]") {
            return EXIT_CANCELLED;
        }
    }

    let req = if let Some(file) = value(args, "--to-file") {
        let path = PathBuf::from(file);
        let size = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m.len(),
            _ => {
                eprintln!(
                    "kiln: --to-file needs an existing regular file (its size is the capacity)"
                );
                return EXIT_USAGE;
            }
        };
        Request {
            image: img.to_string(),
            drive: file.to_string(),
            expect_size: size,
            verify,
            allow_hidden: false,
            target_file: Some(path),
        }
    } else {
        let Some(wanted) = value(args, "--to") else {
            eprintln!("kiln: --to <drive> is required (see `kiln list`)");
            return EXIT_USAGE;
        };
        let drives = match platform::list_drives() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("kiln: cannot list drives: {e}");
                return EXIT_FAILED;
            }
        };
        let Some(d) = drive::find_drive(&drives, wanted) else {
            eprintln!("kiln: no drive \"{wanted}\" (see `kiln list --all`)");
            return EXIT_USAGE;
        };
        if let Some(b) = d.blocked(all, info.image_size) {
            eprintln!("kiln: refusing to write {}: {b}", d.id);
            return EXIT_REFUSED;
        }
        eprintln!(
            "drive: {} - {} {}, {}",
            d.id,
            d.display_name(),
            d.bus.label(),
            format_bytes(d.size)
        );
        if !yes
            && !confirm(&format!(
                "ALL DATA on {} ({}) will be erased. Continue? [y/N]",
                d.display_name(),
                format_bytes(d.size)
            ))
        {
            return EXIT_CANCELLED;
        }
        Request {
            image: img.to_string(),
            drive: d.id.clone(),
            expect_size: d.size,
            verify,
            allow_hidden: all,
            target_file: None,
        }
    };

    install_ctrl_c();
    let job = Job::start(req, Launch::Auto);
    let mut cancel_sent = false;
    let mut last_phase = None;
    loop {
        if INTERRUPTED.load(Ordering::Relaxed) && !cancel_sent {
            eprintln!("\ncancelling...");
            job.cancel();
            cancel_sent = true;
        }
        let Some(ev) = job.recv_timeout(Duration::from_millis(200)) else {
            continue;
        };
        match ev {
            JobEvent::Status(s) => eprintln!("{s}"),
            JobEvent::Progress(p) => {
                if last_phase.is_some() && last_phase != Some(p.phase) {
                    eprintln!();
                }
                last_phase = Some(p.phase);
                let pct = p
                    .fraction
                    .map(|f| format!("{:5.1}%", f * 100.0))
                    .unwrap_or_else(|| "    ?".into());
                let total = p.total.map(format_bytes).unwrap_or_else(|| "?".into());
                let eta = p
                    .eta_secs
                    .map(|s| format!("  ETA {}", format_duration(Duration::from_secs_f64(s))))
                    .unwrap_or_default();
                eprint!(
                    "\r{:<10} {pct}  {} / {total}  {}{eta}          ",
                    p.phase.label(),
                    format_bytes(p.done),
                    format_rate(p.bytes_per_sec)
                );
                let _ = io::stderr().flush();
            }
            JobEvent::Finished(r) => {
                eprintln!();
                return match r {
                    Ok(rep) => {
                        let secs = (rep.write_ms + rep.verify_ms) as f64 / 1000.0;
                        println!(
                            "done: wrote {} in {}{}",
                            format_bytes(rep.image_bytes),
                            format_duration(Duration::from_secs_f64(secs)),
                            match rep.verified {
                                Some(true) => ", verified",
                                _ => " (not verified)",
                            }
                        );
                        println!("image sha256: {}", rep.sha256);
                        EXIT_OK
                    }
                    Err(e) => {
                        eprintln!("kiln: {e}");
                        eprintln!("{}", e.drive_state());
                        match e {
                            FlashError::Cancelled { .. } => EXIT_CANCELLED,
                            FlashError::ImageTooLarge { .. } => EXIT_REFUSED,
                            _ => EXIT_FAILED,
                        }
                    }
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn arg_helpers() {
        let a = s(&["--to", "2", "img.iso", "--yes"]);
        assert_eq!(positional(&a), Some("img.iso"));
        assert_eq!(value(&a, "--to"), Some("2"));
        assert!(has(&a, "--yes"));
        assert_eq!(positional(&s(&["--yes"])), None);
    }

    #[test]
    fn truncation() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 4), "abc~");
    }
}
