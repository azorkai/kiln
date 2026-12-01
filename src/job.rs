//! A flash job as the UI and the CLI see it: started in the background, reports progress
//! over a channel, can be cancelled.
//!
//! The job runs either in this process (already elevated, or Linux with udisks2) or in a
//! helper: this same executable started with `--helper`, elevated through UAC / pkexec /
//! the macOS password prompt. The helper appends JSON lines to an events file the job reads;
//! cancelling creates a marker file the helper polls. Files work the same on all three
//! systems, need no extra privileges and survive the UAC boundary.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::drive::{Blocked, Drive};
use crate::engine::{self, FlashError, Options, Progress, Report};
use crate::platform::{self, OpenError};
use crate::source;
use crate::target::{BlockTarget, FileTarget};

/// What to write where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// Image path or URL.
    pub image: String,
    /// Device id (`\\.\PhysicalDrive2`, `/dev/sdb`).
    pub drive: String,
    /// Size the user saw when selecting the drive; the writer refuses if it changed
    /// (another drive took the same number after a replug).
    pub expect_size: u64,
    pub verify: bool,
    /// The user enabled "Show all drives" (non-removable drives allowed; system never).
    pub allow_hidden: bool,
    /// Test mode: write to this regular file instead of a device.
    pub target_file: Option<PathBuf>,
}

/// Messages from a running job.
#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    /// Free-form status, e.g. waiting for the permission prompt.
    Status(String),
    Progress(Progress),
    Finished(Result<Report, FlashError>),
}

/// Events written by the helper, one JSON object per line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HelperEvent {
    Started { pid: u32 },
    Progress(Progress),
    Done(Report),
    Failed { error: FlashError },
}

/// Check a request against the drive list with the same policy the UI uses.
pub fn validate(drives: &[Drive], req: &Request) -> Result<Drive, FlashError> {
    let d = drives
        .iter()
        .find(|d| d.id.eq_ignore_ascii_case(&req.drive))
        .ok_or_else(|| FlashError::Other(format!("{} is not connected", req.drive)))?;
    // The image size is checked by the engine once the source is open.
    match d.blocked(req.allow_hidden, None) {
        None => {}
        Some(Blocked::System(why)) => {
            return Err(FlashError::Other(format!(
                "refusing to write {}: it {why}",
                d.id
            )));
        }
        Some(other) => return Err(FlashError::Other(format!("cannot write {}: {other}", d.id))),
    }
    if d.size != req.expect_size {
        return Err(FlashError::Other(format!(
            "{} changed since it was selected (its size is different); select it again",
            d.id
        )));
    }
    Ok(d.clone())
}

fn open_for(req: &Request) -> Result<Box<dyn BlockTarget>, OpenError> {
    if let Some(path) = &req.target_file {
        let t = FileTarget::open(path, 512)
            .map_err(|e| OpenError::Failed(format!("cannot open {}: {e}", path.display())))?;
        return Ok(Box::new(t));
    }
    let drives = platform::list_drives().map_err(OpenError::Failed)?;
    validate(&drives, req).map_err(|e| OpenError::Failed(e.to_string()))?;
    platform::open_target(&req.drive, req.expect_size)
}

/// Run the whole job in this thread with an already open target.
fn run_with_target(
    req: &Request,
    target: &mut dyn BlockTarget,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&Progress),
) -> Result<Report, FlashError> {
    let mut src = source::open(&req.image).map_err(|e| FlashError::Source(e.to_string()))?;
    let opts = Options {
        verify: req.verify,
        ..Options::default()
    };
    engine::flash(&mut src, target, &opts, cancel, on)
}

/// Run in this process: open the target (validating it first) and flash.
pub fn run_in_process(
    req: &Request,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&Progress),
) -> Result<Report, FlashError> {
    let mut target = open_for(req).map_err(|e| FlashError::Other(e.to_string()))?;
    run_with_target(req, target.as_mut(), cancel, on)
}

/// How to run a job.
#[derive(Debug, Clone)]
pub enum Launch {
    /// In-process when we have the rights, otherwise through the elevated helper.
    Auto,
    /// Always in this process.
    InProcess,
    /// Through a helper started without elevation from `exe` (tests, `--target-file`).
    PlainHelper { exe: PathBuf },
}

pub struct Job {
    rx: Receiver<JobEvent>,
    cancel: Arc<AtomicBool>,
}

impl Job {
    pub fn start(req: Request, launch: Launch) -> Job {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let c = cancel.clone();
        std::thread::Builder::new()
            .name("kiln-job".into())
            .spawn(move || run_job(req, launch, c, tx))
            .expect("spawn job thread");
        Job { rx, cancel }
    }

    /// Ask the job to stop at the next chunk. A `Finished(Err(Cancelled))` follows.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn try_recv(&self) -> Option<JobEvent> {
        self.rx.try_recv().ok()
    }

    pub fn recv_timeout(&self, d: Duration) -> Option<JobEvent> {
        self.rx.recv_timeout(d).ok()
    }
}

fn run_job(req: Request, launch: Launch, cancel: Arc<AtomicBool>, tx: Sender<JobEvent>) {
    let send_progress = |tx: &Sender<JobEvent>| {
        let tx = tx.clone();
        move |p: &Progress| {
            let _ = tx.send(JobEvent::Progress(p.clone()));
        }
    };
    let result = match launch {
        Launch::InProcess => run_in_process(&req, &cancel, &mut send_progress(&tx)),
        Launch::PlainHelper { exe } => run_helper(&req, &exe, false, &cancel, &tx),
        Launch::Auto => {
            if platform::is_elevated() || req.target_file.is_some() {
                run_in_process(&req, &cancel, &mut send_progress(&tx))
            } else if cfg!(target_os = "linux") {
                // udisks2 can hand us the device without root (polkit asks the user).
                match open_for(&req) {
                    Ok(mut t) => {
                        run_with_target(&req, t.as_mut(), &cancel, &mut send_progress(&tx))
                    }
                    Err(OpenError::NeedsElevation(_)) => match std::env::current_exe() {
                        Ok(exe) => run_helper(&req, &exe, true, &cancel, &tx),
                        Err(e) => Err(FlashError::Other(e.to_string())),
                    },
                    Err(OpenError::Failed(m)) => Err(FlashError::Other(m)),
                }
            } else {
                match std::env::current_exe() {
                    Ok(exe) => run_helper(&req, &exe, true, &cancel, &tx),
                    Err(e) => Err(FlashError::Other(e.to_string())),
                }
            }
        }
    };
    let _ = tx.send(JobEvent::Finished(result));
}

/// Command line for the helper.
pub fn helper_args(req: &Request, events: &Path, cancel: &Path) -> Vec<String> {
    let mut a = vec![
        "--helper".to_string(),
        "--events".into(),
        events.display().to_string(),
        "--cancel".into(),
        cancel.display().to_string(),
        "--image".into(),
        req.image.clone(),
        "--drive".into(),
        req.drive.clone(),
        "--expect-size".into(),
        req.expect_size.to_string(),
    ];
    if !req.verify {
        a.push("--no-verify".into());
    }
    if req.allow_hidden {
        a.push("--allow-hidden".into());
    }
    if let Some(t) = &req.target_file {
        a.push("--target-file".into());
        a.push(t.display().to_string());
    }
    a
}

/// Parsed `--helper` command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperCommand {
    pub events: PathBuf,
    pub cancel: PathBuf,
    pub req: Request,
}

pub fn parse_helper_args(args: &[String]) -> Result<HelperCommand, String> {
    let mut events = None;
    let mut cancel = None;
    let mut image = None;
    let mut drive = None;
    let mut size = None;
    let mut verify = true;
    let mut allow_hidden = false;
    let mut target_file = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{a} needs a value"))
        };
        match a.as_str() {
            "--helper" => {}
            "--events" => events = Some(PathBuf::from(val()?)),
            "--cancel" => cancel = Some(PathBuf::from(val()?)),
            "--image" => image = Some(val()?),
            "--drive" => drive = Some(val()?),
            "--expect-size" => {
                size = Some(
                    val()?
                        .parse::<u64>()
                        .map_err(|_| "--expect-size must be a number".to_string())?,
                )
            }
            "--no-verify" => verify = false,
            "--allow-hidden" => allow_hidden = true,
            "--target-file" => target_file = Some(PathBuf::from(val()?)),
            other => return Err(format!("unknown helper argument {other}")),
        }
    }
    Ok(HelperCommand {
        events: events.ok_or("--events is required")?,
        cancel: cancel.ok_or("--cancel is required")?,
        req: Request {
            image: image.ok_or("--image is required")?,
            drive: drive.ok_or("--drive is required")?,
            expect_size: size.ok_or("--expect-size is required")?,
            verify,
            allow_hidden,
            target_file,
        },
    })
}

/// Entry point of `kiln --helper ...`. Returns the process exit code.
pub fn helper_main(args: &[String]) -> i32 {
    let cmd = match parse_helper_args(args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("kiln helper: {e}");
            return 2;
        }
    };
    // Append only, never create: the events file is made by the unprivileged side.
    let mut events = match OpenOptions::new().append(true).open(&cmd.events) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("kiln helper: cannot open events file: {e}");
            return 2;
        }
    };
    let emit = |f: &mut File, ev: &HelperEvent| {
        if let Ok(mut line) = serde_json::to_string(ev) {
            line.push('\n');
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }
    };
    emit(
        &mut events,
        &HelperEvent::Started {
            pid: std::process::id(),
        },
    );

    let cancel = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    {
        let cancel = cancel.clone();
        let finished = finished.clone();
        let path = cmd.cancel.clone();
        std::thread::spawn(move || {
            while !finished.load(Ordering::Relaxed) {
                if path.exists() {
                    cancel.store(true, Ordering::Relaxed);
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        });
    }

    let mut ev_file = events.try_clone().ok();
    let result = run_in_process(&cmd.req, &cancel, &mut |p| {
        if let Some(f) = ev_file.as_mut() {
            emit(f, &HelperEvent::Progress(p.clone()));
        }
    });
    finished.store(true, Ordering::Relaxed);
    match result {
        Ok(r) => {
            emit(&mut events, &HelperEvent::Done(r));
            0
        }
        Err(error) => {
            emit(&mut events, &HelperEvent::Failed { error });
            1
        }
    }
}

/// Reads complete lines appended to a file.
struct Tail {
    file: File,
    pending: Vec<u8>,
}

impl Tail {
    fn lines(&mut self) -> Vec<String> {
        let mut buf = Vec::new();
        let _ = self.file.read_to_end(&mut buf);
        self.pending.extend_from_slice(&buf);
        let mut out = Vec::new();
        while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=pos).collect();
            let s = String::from_utf8_lossy(&line).trim().to_string();
            if !s.is_empty() {
                out.push(s);
            }
        }
        out
    }
}

fn run_helper(
    req: &Request,
    exe: &Path,
    elevate: bool,
    cancel: &AtomicBool,
    tx: &Sender<JobEvent>,
) -> Result<Report, FlashError> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("kiln-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| FlashError::Other(format!("temp dir: {e}")))?;
    let _cleanup = RemoveOnDrop(dir.clone());
    let events = dir.join("events.jsonl");
    let cancel_file = dir.join("cancel");
    File::create(&events).map_err(|e| FlashError::Other(format!("events file: {e}")))?;
    let args = helper_args(req, &events, &cancel_file);

    if elevate {
        let _ = tx.send(JobEvent::Status(
            "Waiting for administrator permission...".into(),
        ));
    }
    let mut child = if elevate {
        platform::spawn_self_with(exe, &args, true)
    } else {
        platform::spawn_plain(&exe.to_string_lossy(), &args).map(platform::Child::Plain)
    }
    .map_err(FlashError::Other)?;

    let mut tail = Tail {
        file: File::open(&events).map_err(|e| FlashError::Other(format!("events file: {e}")))?,
        pending: Vec::new(),
    };
    let mut cancel_sent = false;
    let mut started = false;
    let launched = Instant::now();
    loop {
        for line in tail.lines() {
            match serde_json::from_str::<HelperEvent>(&line) {
                Ok(HelperEvent::Started { .. }) => {
                    started = true;
                    let _ = tx.send(JobEvent::Status("Preparing the drive...".into()));
                }
                Ok(HelperEvent::Progress(p)) => {
                    let _ = tx.send(JobEvent::Progress(p));
                }
                Ok(HelperEvent::Done(r)) => return Ok(r),
                Ok(HelperEvent::Failed { error }) => return Err(error),
                Err(_) => {}
            }
        }
        if cancel.load(Ordering::Relaxed) && !cancel_sent {
            cancel_sent = File::create(&cancel_file).is_ok();
        }
        if let Some(code) = child.try_wait() {
            // Read whatever was written right before exiting.
            for line in tail.lines() {
                match serde_json::from_str::<HelperEvent>(&line) {
                    Ok(HelperEvent::Done(r)) => return Ok(r),
                    Ok(HelperEvent::Failed { error }) => return Err(error),
                    _ => {}
                }
            }
            return Err(FlashError::Other(if started {
                format!("the writer process stopped unexpectedly (exit code {code})")
            } else {
                format!("the writer process could not start (exit code {code})")
            }));
        }
        // A helper that never confirms it started (blocked by policy, stuck prompt).
        if !started && cancel_sent && launched.elapsed() > Duration::from_secs(2) {
            return Err(FlashError::Cancelled {
                phase: engine::Phase::Preparing,
                written: 0,
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::fixtures::*;

    fn req(drive: &Drive) -> Request {
        Request {
            image: "x.img".into(),
            drive: drive.id.clone(),
            expect_size: drive.size,
            verify: true,
            allow_hidden: false,
            target_file: None,
        }
    }

    #[test]
    fn helper_args_round_trip() {
        let mut r = req(&usb_stick());
        r.image = r"C:\Images\my disk.img.xz".into();
        r.verify = false;
        r.allow_hidden = true;
        r.target_file = Some(PathBuf::from("t.bin"));
        let a = helper_args(&r, Path::new("ev.jsonl"), Path::new("cancel"));
        let parsed = parse_helper_args(&a).unwrap();
        assert_eq!(parsed.req, r);
        assert_eq!(parsed.events, PathBuf::from("ev.jsonl"));
        assert!(parse_helper_args(&["--helper".into()]).is_err());
        assert!(parse_helper_args(&["--bogus".into()]).is_err());
    }

    #[test]
    fn validate_refuses_system_drive_even_with_show_all() {
        let drives = vec![system_ssd(), usb_stick(), data_hdd()];
        let mut r = req(&system_ssd());
        r.allow_hidden = true;
        let e = validate(&drives, &r).unwrap_err();
        assert!(e.to_string().contains("refusing"), "{e}");
    }

    #[test]
    fn validate_policy() {
        let drives = vec![system_ssd(), usb_stick(), data_hdd()];
        assert!(validate(&drives, &req(&usb_stick())).is_ok());
        // Fixed disk only with allow_hidden.
        assert!(validate(&drives, &req(&data_hdd())).is_err());
        let mut r = req(&data_hdd());
        r.allow_hidden = true;
        assert!(validate(&drives, &r).is_ok());
        // Size changed (different stick on the same number).
        let mut r = req(&usb_stick());
        r.expect_size += 512;
        assert!(
            validate(&drives, &r)
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
        // Unplugged.
        let mut r = req(&usb_stick());
        r.drive = r"\\.\PhysicalDrive9".into();
        assert!(validate(&drives, &r).is_err());
    }

    #[test]
    fn events_serialize() {
        let ev = HelperEvent::Failed {
            error: FlashError::Cancelled {
                phase: engine::Phase::Writing,
                written: 42,
            },
        };
        let s = serde_json::to_string(&ev).unwrap();
        assert!(s.contains("\"type\":\"failed\""));
        assert_eq!(serde_json::from_str::<HelperEvent>(&s).unwrap(), ev);
        let p = HelperEvent::Progress(Progress {
            phase: engine::Phase::Verifying,
            done: 1,
            total: Some(2),
            fraction: Some(0.5),
            bytes_per_sec: 3.0,
            eta_secs: None,
        });
        let s = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<HelperEvent>(&s).unwrap(), p);
    }
}
