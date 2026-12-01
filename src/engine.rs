//! The write + verify engine. Platform independent: it streams an [`OpenedSource`] into any
//! [`BlockTarget`].
//!
//! Order of operations, chosen so a failure at any point leaves an obviously blank drive
//! rather than a half-written one that looks valid:
//!
//! 1. Refuse if the image is known to be larger than the drive (nothing is touched).
//! 2. Zero the first and last MiB: old MBR / GPT and the backup GPT go away, so the OS will
//!    not mount stale partitions while (or after) we write.
//! 3. Write everything except the first chunk.
//! 4. Write the first chunk (the new partition table) last, then flush.
//! 5. Read the written range back and compare its SHA-256 with what was written.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::source::OpenedSource;
use crate::target::{AlignedBuf, BlockTarget};
use crate::util::{format_bytes, read_full, round_up};

/// Bytes moved per I/O. Large enough for full USB 3 speed, small enough for a smooth bar.
pub const CHUNK: usize = 4 << 20;
/// Zeroed at the start and end of the drive before writing.
pub const WIPE: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Preparing,
    Writing,
    Verifying,
    Finishing,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Preparing => "Preparing",
            Phase::Writing => "Writing",
            Phase::Verifying => "Verifying",
            Phase::Finishing => "Finishing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub phase: Phase,
    /// Image bytes written (or verified) so far.
    pub done: u64,
    /// Image size, when known.
    pub total: Option<u64>,
    /// 0..=1. From `done/total`, or from the compressed position when the image size is
    /// unknown.
    pub fraction: Option<f32>,
    pub bytes_per_sec: f64,
    pub eta_secs: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Bytes of image data written (not counting padding to the sector size).
    pub image_bytes: u64,
    /// SHA-256 of the uncompressed image as written.
    pub sha256: String,
    /// `Some(true)` verified OK, `None` verification skipped.
    pub verified: Option<bool>,
    pub write_ms: u64,
    pub verify_ms: u64,
}

#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlashError {
    #[error(
        "the image ({}) is larger than the drive ({})",
        format_bytes(*image),
        format_bytes(*capacity)
    )]
    ImageTooLarge {
        /// Image size, or the amount read so far when the size was not known in advance.
        image: u64,
        capacity: u64,
        /// True if the drive was already partly written when this was found out.
        touched: bool,
    },
    #[error("cancelled while {}", phase.label().to_lowercase())]
    Cancelled {
        phase: Phase,
        /// Image bytes written before the cancel.
        written: u64,
    },
    #[error(
        "verification failed: the data read back from the drive differs from the image. The drive may be faulty or counterfeit."
    )]
    VerifyMismatch { expected: String, actual: String },
    #[error("reading the image failed: {0}")]
    Source(String),
    #[error("writing to the drive failed at {}: {message}", format_bytes(*offset))]
    Write { offset: u64, message: String },
    #[error("reading back from the drive failed at {}: {message}", format_bytes(*offset))]
    Read { offset: u64, message: String },
    #[error("{0}")]
    Other(String),
}

impl FlashError {
    /// What state the drive is in after this error, in plain words.
    pub fn drive_state(&self) -> &'static str {
        match self {
            FlashError::ImageTooLarge { touched: false, .. } => "The drive was not modified.",
            FlashError::Cancelled {
                phase: Phase::Preparing,
                ..
            } => {
                "The drive's partition table may already be erased; its old contents should not be relied on."
            }
            FlashError::Cancelled {
                phase: Phase::Verifying | Phase::Finishing,
                ..
            } => "The image was written completely but not verified.",
            FlashError::VerifyMismatch { .. } => {
                "The drive holds a damaged copy of the image. Do not boot from it."
            }
            FlashError::Read { .. } => {
                "The image was written, but could not be read back to verify it."
            }
            FlashError::Other(_) => "The drive may not have been modified.",
            _ => {
                "The drive is only partly written and its partition table was erased: it will appear empty. Write it again or format it."
            }
        }
    }
}

/// Moving-window throughput meter.
pub struct Speed {
    samples: Vec<(Instant, u64)>,
    window: Duration,
}

impl Speed {
    pub fn new() -> Self {
        Self {
            samples: Vec::new(),
            window: Duration::from_secs(3),
        }
    }

    pub fn add(&mut self, at: Instant, done: u64) {
        self.samples.push((at, done));
        let cutoff = at.checked_sub(self.window);
        if let Some(cutoff) = cutoff {
            // Keep one sample older than the window so short windows still have a base.
            while self.samples.len() > 2 && self.samples[1].0 < cutoff {
                self.samples.remove(0);
            }
        }
    }

    pub fn rate(&self) -> f64 {
        match (self.samples.first(), self.samples.last()) {
            (Some(a), Some(b)) if b.0 > a.0 => {
                (b.1.saturating_sub(a.1)) as f64 / (b.0 - a.0).as_secs_f64()
            }
            _ => 0.0,
        }
    }
}

impl Default for Speed {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub verify: bool,
    pub chunk: usize,
    /// Minimum time between progress callbacks (phase changes are always reported).
    pub progress_interval: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            verify: true,
            chunk: CHUNK,
            progress_interval: Duration::from_millis(100),
        }
    }
}

struct Reporter<'a> {
    cb: &'a mut dyn FnMut(&Progress),
    speed: Speed,
    last: Option<Instant>,
    interval: Duration,
}

impl Reporter<'_> {
    fn emit(
        &mut self,
        phase: Phase,
        done: u64,
        total: Option<u64>,
        fraction: Option<f32>,
        force: bool,
    ) {
        let now = Instant::now();
        self.speed.add(now, done);
        if !force && self.last.is_some_and(|l| now - l < self.interval) {
            return;
        }
        self.last = Some(now);
        let rate = self.speed.rate();
        let eta_secs = match (fraction, rate > 0.0) {
            (Some(f), true) if f > 0.0 && f < 1.0 => {
                // Remaining work in image bytes, estimated from the fraction.
                let est_total = done as f64 / f as f64;
                Some((est_total - done as f64).max(0.0) / rate)
            }
            (Some(f), _) if f >= 1.0 => Some(0.0),
            _ => None,
        };
        (self.cb)(&Progress {
            phase,
            done,
            total,
            fraction,
            bytes_per_sec: rate,
            eta_secs,
        });
    }

    fn reset_speed(&mut self) {
        self.speed = Speed::new();
        self.last = None;
    }
}

fn cancelled(flag: &AtomicBool) -> bool {
    flag.load(Ordering::Relaxed)
}

/// Write `src` to `target`, then (optionally) verify. `cancel` is polled between chunks.
pub fn flash(
    src: &mut OpenedSource,
    target: &mut dyn BlockTarget,
    opts: &Options,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<Report, FlashError> {
    let result = flash_inner(src, target, opts, cancel, on_progress);
    // Always let the target flush and release its locks, but keep the first error.
    let finish = target.finish();
    match (result, finish) {
        (Ok(r), Ok(())) => Ok(r),
        (Ok(_), Err(e)) => Err(FlashError::Write {
            offset: 0,
            message: format!("final flush failed: {e}"),
        }),
        (Err(e), _) => Err(e),
    }
}

fn flash_inner(
    src: &mut OpenedSource,
    target: &mut dyn BlockTarget,
    opts: &Options,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<Report, FlashError> {
    let capacity = target.capacity();
    let sector = target.sector_size().max(512) as u64;
    if capacity == 0 || !capacity.is_multiple_of(sector) {
        return Err(FlashError::Other(format!(
            "the drive reports an unusable size ({capacity} bytes, sector {sector})"
        )));
    }
    let image_total = src.info.image_size;
    if let Some(size) = image_total
        && size > capacity
    {
        return Err(FlashError::ImageTooLarge {
            image: size,
            capacity,
            touched: false,
        });
    }
    let raw_total = src.info.raw_size;
    let chunk = round_up(opts.chunk.max(sector as usize) as u64, sector) as usize;
    let mut rep = Reporter {
        cb: on_progress,
        speed: Speed::new(),
        last: None,
        interval: opts.progress_interval,
    };

    // 1. Read the first chunk before touching the drive: a source that cannot even be read
    //    (wrong password, corrupt archive) must not cost the user their data.
    let mut head = AlignedBuf::new(chunk);
    let head_len = read_full(&mut src.reader, &mut head[..chunk])
        .map_err(|e| FlashError::Source(e.to_string()))?;
    if head_len == 0 {
        return Err(FlashError::Source("the image is empty".into()));
    }
    if cancelled(cancel) {
        return Err(FlashError::Cancelled {
            phase: Phase::Preparing,
            written: 0,
        });
    }

    // 2. Wipe old partition tables (start and end of the drive).
    rep.emit(Phase::Preparing, 0, image_total, Some(0.0), true);
    let wipe = WIPE.min(capacity);
    let zeros = AlignedBuf::new(wipe as usize);
    target
        .write_at(0, &zeros[..wipe as usize])
        .map_err(|e| FlashError::Write {
            offset: 0,
            message: e.to_string(),
        })?;
    if capacity > wipe {
        let tail = (capacity - wipe).max(wipe);
        let tail_len = (capacity - tail) as usize;
        if tail_len > 0 {
            target
                .write_at(tail, &zeros[..tail_len])
                .map_err(|e| FlashError::Write {
                    offset: tail,
                    message: e.to_string(),
                })?;
        }
    }

    // 3. Stream the rest.
    let mut hasher = Sha256::new();
    hasher.update(&head[..head_len]);
    let mut written: u64 = head_len as u64;
    let started = Instant::now();
    rep.reset_speed();
    let fraction = |done: u64, raw: u64| -> Option<f32> {
        if let Some(t) = image_total {
            Some(if t == 0 {
                1.0
            } else {
                (done as f64 / t as f64) as f32
            })
        } else {
            raw_total
                .filter(|&t| t > 0)
                .map(|t| (raw as f64 / t as f64).min(1.0) as f32)
        }
    };
    let raw_counter = src.raw_read.clone();
    let raw_now = || src_raw(&raw_counter);
    rep.emit(
        Phase::Writing,
        written,
        image_total,
        fraction(written, raw_now()),
        true,
    );

    let mut buf = AlignedBuf::new(chunk);
    let mut eof = head_len < chunk;
    let mut offset = chunk as u64;
    while !eof {
        if cancelled(cancel) {
            return Err(FlashError::Cancelled {
                phase: Phase::Writing,
                written: written - head_len as u64,
            });
        }
        let n = read_full(&mut src.reader, &mut buf[..chunk])
            .map_err(|e| FlashError::Source(e.to_string()))?;
        if n == 0 {
            break;
        }
        eof = n < chunk;
        let padded = round_up(n as u64, sector) as usize;
        if offset + padded as u64 > capacity {
            return Err(FlashError::ImageTooLarge {
                image: offset + n as u64,
                capacity,
                touched: true,
            });
        }
        if padded > n {
            buf[n..padded].fill(0);
        }
        hasher.update(&buf[..n]);
        target
            .write_at(offset, &buf[..padded])
            .map_err(|e| FlashError::Write {
                offset,
                message: e.to_string(),
            })?;
        offset += padded as u64;
        written += n as u64;
        rep.emit(
            Phase::Writing,
            written,
            image_total,
            fraction(written, raw_now()),
            false,
        );
    }
    // A source whose size was not known could still end exactly at capacity and then have
    // more: checked above per chunk. A known size that does not match what we read means a
    // truncated or damaged file.
    if let Some(t) = image_total
        && t != written
    {
        return Err(FlashError::Source(format!(
            "the image ended after {written} bytes but should be {t} bytes; the file is truncated or damaged"
        )));
    }

    // 4. The partition table goes in last.
    if cancelled(cancel) {
        return Err(FlashError::Cancelled {
            phase: Phase::Writing,
            written: written - head_len as u64,
        });
    }
    let head_padded = round_up(head_len as u64, sector) as usize;
    if head_padded as u64 > capacity {
        return Err(FlashError::ImageTooLarge {
            image: head_len as u64,
            capacity,
            touched: true,
        });
    }
    head[head_len..head_padded].fill(0);
    target
        .write_at(0, &head[..head_padded])
        .map_err(|e| FlashError::Write {
            offset: 0,
            message: e.to_string(),
        })?;
    rep.emit(Phase::Finishing, written, Some(written), Some(1.0), true);
    target.sync().map_err(|e| FlashError::Write {
        offset: written,
        message: format!("flush failed: {e}"),
    })?;
    let write_ms = started.elapsed().as_millis() as u64;
    let sha256 = hex::encode(hasher.finalize());

    // 5. Verify.
    if !opts.verify {
        return Ok(Report {
            image_bytes: written,
            sha256,
            verified: None,
            write_ms,
            verify_ms: 0,
        });
    }
    let vstart = Instant::now();
    rep.reset_speed();
    rep.emit(Phase::Verifying, 0, Some(written), Some(0.0), true);
    let mut check = Sha256::new();
    let mut pos: u64 = 0;
    while pos < written {
        if cancelled(cancel) {
            return Err(FlashError::Cancelled {
                phase: Phase::Verifying,
                written,
            });
        }
        let want = (written - pos).min(chunk as u64) as usize;
        let padded = round_up(want as u64, sector) as usize;
        target
            .read_at(pos, &mut buf[..padded])
            .map_err(|e| FlashError::Read {
                offset: pos,
                message: e.to_string(),
            })?;
        check.update(&buf[..want]);
        pos += want as u64;
        rep.emit(
            Phase::Verifying,
            pos,
            Some(written),
            Some((pos as f64 / written as f64) as f32),
            false,
        );
    }
    let actual = hex::encode(check.finalize());
    if actual != sha256 {
        return Err(FlashError::VerifyMismatch {
            expected: sha256,
            actual,
        });
    }
    rep.emit(Phase::Verifying, written, Some(written), Some(1.0), true);
    Ok(Report {
        image_bytes: written,
        sha256,
        verified: Some(true),
        write_ms,
        verify_ms: vstart.elapsed().as_millis() as u64,
    })
}

fn src_raw(a: &std::sync::atomic::AtomicU64) -> u64 {
    a.load(Ordering::Relaxed)
}

/// Turns an `io::Error` into the engine's error type for callers that open targets.
pub fn open_error(what: &str, e: io::Error) -> FlashError {
    FlashError::Other(format!("cannot open {what}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_meter() {
        let mut s = Speed::new();
        let t0 = Instant::now();
        s.add(t0, 0);
        s.add(t0 + Duration::from_secs(1), 10_000_000);
        s.add(t0 + Duration::from_secs(2), 20_000_000);
        let r = s.rate();
        assert!((r - 10_000_000.0).abs() < 1.0, "{r}");
        // Old samples fall out of the window.
        s.add(t0 + Duration::from_secs(10), 30_000_000);
        assert!(s.rate() < 10_000_000.0);
    }

    #[test]
    fn drive_state_messages() {
        let e = FlashError::ImageTooLarge {
            image: 10,
            capacity: 5,
            touched: false,
        };
        assert_eq!(e.drive_state(), "The drive was not modified.");
        let c = FlashError::Cancelled {
            phase: Phase::Writing,
            written: 5,
        };
        assert!(c.drive_state().contains("partly written"));
    }
}
