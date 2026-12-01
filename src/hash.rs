//! SHA-256 of an image file as downloaded (compressed or not), to compare with the checksum a
//! distribution publishes.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::{Digest, Sha256};

/// Hash `path`, calling `progress(done, total)` now and then. Returns `Ok(None)` if cancelled.
pub fn sha256_file(
    path: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> io::Result<Option<String>> {
    let mut f = File::open(path)?;
    let total = f.metadata()?.len();
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
        done += n as u64;
        progress(done, total);
    }
    Ok(Some(hex::encode(h.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digest() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("abc.txt");
        std::fs::write(&p, b"abc").unwrap();
        let mut calls = 0;
        let h = sha256_file(&p, &AtomicBool::new(false), &mut |d, t| {
            calls += 1;
            assert_eq!((d, t), (3, 3));
        })
        .unwrap();
        assert_eq!(
            h.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(calls, 1);
        assert_eq!(
            sha256_file(&p, &AtomicBool::new(true), &mut |_, _| {}).unwrap(),
            None
        );
    }
}
