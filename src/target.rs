//! Write targets. The engine only sees [`BlockTarget`]; a regular file ([`FileTarget`]) and a
//! physical disk (in `platform`) are two implementations. All tests write to files.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Alignment of every I/O buffer. Unbuffered device I/O needs buffers aligned to the sector
/// size; 4096 covers 512-byte and 4K-native drives.
pub const BUF_ALIGN: usize = 4096;

/// A device (or a file standing in for one) the engine writes an image to.
///
/// Offsets and lengths passed to `write_at` / `read_at` are multiples of [`sector_size`],
/// buffers are aligned to [`BUF_ALIGN`] and `offset + len` never exceeds [`capacity`]: the
/// engine guarantees this so implementations can use unbuffered I/O directly.
///
/// [`sector_size`]: BlockTarget::sector_size
/// [`capacity`]: BlockTarget::capacity
pub trait BlockTarget: Send {
    /// Human-readable description for errors ("\\.\PhysicalDrive2", a file path).
    fn describe(&self) -> String;
    fn capacity(&self) -> u64;
    fn sector_size(&self) -> u32;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Flush every write to the medium.
    fn sync(&mut self) -> io::Result<()>;
    /// Called once at the end (also after a failure or cancel): flush caches, tell the OS to
    /// re-read the partition table, release volume locks.
    fn finish(&mut self) -> io::Result<()> {
        self.sync()
    }
}

/// A heap buffer aligned to [`BUF_ALIGN`], zero-initialised.
pub struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
}

// The buffer owns its allocation exclusively.
unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    /// `len` is rounded up to a multiple of [`BUF_ALIGN`] (and at least one block).
    pub fn new(len: usize) -> Self {
        let len = len.max(1).div_ceil(BUF_ALIGN) * BUF_ALIGN;
        let layout = Layout::from_size_align(len, BUF_ALIGN).expect("valid layout");
        // SAFETY: layout has non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Self { ptr, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl std::ops::Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: ptr is valid for len bytes for the lifetime of self.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl std::ops::DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: ptr is valid for len bytes and uniquely borrowed.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.len, BUF_ALIGN).expect("valid layout");
        // SAFETY: allocated in `new` with this exact layout.
        unsafe { dealloc(self.ptr, layout) };
    }
}

/// Positional write that loops until the whole buffer is written.
pub fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, buf, offset)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "the device accepted no more data",
            ));
        }
        offset += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}

/// Positional read that loops until the whole buffer is filled.
pub fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected end of device",
            ));
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// A regular file pretending to be a disk of a fixed capacity. Used by the tests and by the
/// helper's `--target-file` test mode. It enforces the same alignment rules as a real
/// unbuffered device, so engine bugs that would fail on hardware fail here too.
pub struct FileTarget {
    path: PathBuf,
    file: File,
    capacity: u64,
    sector: u32,
    /// For tests: fail the write that would touch this offset (simulates a pulled drive).
    pub fail_at: Option<u64>,
}

impl FileTarget {
    /// Create (or truncate) `path` as a sparse file of `capacity` bytes.
    pub fn create(path: &Path, capacity: u64, sector: u32) -> io::Result<Self> {
        reject_device_path(path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.set_len(capacity)?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            capacity,
            sector,
            fail_at: None,
        })
    }

    /// Open an existing file; its current length is the capacity.
    pub fn open(path: &Path, sector: u32) -> io::Result<Self> {
        reject_device_path(path)?;
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let capacity = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            file,
            capacity,
            sector,
            fail_at: None,
        })
    }

    fn check(&self, offset: u64, len: usize) -> io::Result<()> {
        let s = self.sector as u64;
        if !offset.is_multiple_of(s) || !(len as u64).is_multiple_of(s) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unaligned I/O: offset {offset}, length {len}, sector {s}"),
            ));
        }
        if offset + len as u64 > self.capacity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "I/O past the end: {}..{} > {}",
                    offset,
                    offset + len as u64,
                    self.capacity
                ),
            ));
        }
        Ok(())
    }
}

/// A `FileTarget` must never be pointed at a real device.
fn reject_device_path(path: &Path) -> io::Result<()> {
    let s = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let unix = path.to_string_lossy().to_string();
    if s.starts_with(r"\\.\") || s.starts_with(r"\\?\globalroot") || unix.starts_with("/dev/") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "a test file target cannot be a device path",
        ));
    }
    Ok(())
}

impl BlockTarget for FileTarget {
    fn describe(&self) -> String {
        self.path.display().to_string()
    }

    fn capacity(&self) -> u64 {
        self.capacity
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.check(offset, buf.len())?;
        if !(buf.as_ptr() as usize).is_multiple_of(BUF_ALIGN) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unaligned buffer",
            ));
        }
        if let Some(f) = self.fail_at
            && f >= offset
            && f < offset + buf.len() as u64
        {
            return Err(io::Error::other("simulated device failure"));
        }
        write_all_at(&self.file, offset, buf)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check(offset, buf.len())?;
        read_exact_at(&self.file, offset, buf)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_buffer() {
        let mut b = AlignedBuf::new(10);
        assert_eq!(b.len(), BUF_ALIGN);
        assert_eq!(b.as_ptr() as usize % BUF_ALIGN, 0);
        assert!(b.iter().all(|&x| x == 0));
        b[0] = 7;
        assert_eq!(b[0], 7);
    }

    #[test]
    fn file_target_enforces_alignment_and_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = FileTarget::create(&dir.path().join("disk.bin"), 8192, 512).unwrap();
        let buf = AlignedBuf::new(4096);
        t.write_at(0, &buf[..512]).unwrap();
        assert!(t.write_at(100, &buf[..512]).is_err());
        assert!(t.write_at(0, &buf[..100]).is_err());
        assert!(t.write_at(4096, &buf[..4096]).is_ok());
        assert!(t.write_at(8192 - 512, &buf[..1024]).is_err());
    }

    #[test]
    fn device_paths_are_rejected() {
        let e = FileTarget::open(Path::new(r"\\.\PhysicalDrive0"), 512);
        assert!(e.is_err());
        assert_eq!(e.err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        assert!(FileTarget::create(Path::new("/dev/sda"), 1024, 512).is_err());
        assert!(FileTarget::create(Path::new("//./PhysicalDrive1"), 1024, 512).is_err());
    }
}
