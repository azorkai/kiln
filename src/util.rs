//! Small formatting and I/O helpers shared by the UI, the CLI and the engine.

use std::io::{self, Read};
use std::time::Duration;

/// Human-readable size with decimal units, the way drive vendors label capacity
/// ("16 GB" stick = 16,000,000,000 bytes).
pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if n < 1000 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1000.0 && unit < UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[unit])
    } else if v >= 10.0 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{v:.2} {}", UNITS[unit])
    }
}

/// Transfer rate, e.g. "38.4 MB/s".
pub fn format_rate(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "-".into();
    }
    format!("{}/s", format_bytes(bytes_per_sec as u64))
}

/// "1 h 02 min", "4 min 05 s", "12 s".
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{} h {:02} min", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{} min {:02} s", s / 60, s % 60)
    } else {
        format!("{s} s")
    }
}

/// Read until `buf` is full or the reader is at EOF. Returns the number of bytes read.
/// Unlike `read_exact`, a short read at EOF is not an error.
pub fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Round `n` up to a multiple of `align` (a power of two or any positive value).
pub fn round_up(n: u64, align: u64) -> u64 {
    if align <= 1 {
        return n;
    }
    n.div_ceil(align) * align
}

/// Normalise a user-typed SHA-256: trims, lowercases, drops a "sha256:" prefix and anything
/// after the first whitespace (so a pasted `sha256sum` line works). `None` if it is not 64 hex
/// digits.
pub fn parse_sha256(input: &str) -> Option<String> {
    let s = input.trim();
    let s = s
        .strip_prefix("sha256:")
        .or_else(|| s.strip_prefix("SHA256:"))
        .unwrap_or(s);
    let s = s.split_whitespace().next()?;
    let s = s.to_ascii_lowercase();
    (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_000), "1.00 KB");
        assert_eq!(format_bytes(15_931_539_456), "15.9 GB");
        assert_eq!(format_bytes(128_043_712_512), "128 GB");
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(Duration::from_secs(12)), "12 s");
        assert_eq!(format_duration(Duration::from_secs(245)), "4 min 05 s");
        assert_eq!(format_duration(Duration::from_secs(3720)), "1 h 02 min");
    }

    #[test]
    fn rounding() {
        assert_eq!(round_up(0, 512), 0);
        assert_eq!(round_up(1, 512), 512);
        assert_eq!(round_up(512, 512), 512);
        assert_eq!(round_up(513, 4096), 4096);
        assert_eq!(round_up(7, 1), 7);
    }

    #[test]
    fn sha_parsing() {
        let h = "a".repeat(64);
        assert_eq!(parse_sha256(&h), Some(h.clone()));
        assert_eq!(
            parse_sha256(&format!("  {}  ubuntu.iso\n", h.to_uppercase())),
            Some(h.clone())
        );
        assert_eq!(parse_sha256(&format!("sha256:{h}")), Some(h.clone()));
        assert_eq!(parse_sha256("abc"), None);
        assert_eq!(parse_sha256(&"g".repeat(64)), None);
    }

    #[test]
    fn read_full_short() {
        let data = [1u8, 2, 3];
        let mut r: &[u8] = &data;
        let mut buf = [0u8; 8];
        assert_eq!(read_full(&mut r, &mut buf).unwrap(), 3);
        assert_eq!(&buf[..3], &data);
    }
}
