//! Raw block device target shared by Linux and macOS.

use std::fs::File;
use std::io;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;

use crate::target::{BlockTarget, read_exact_at, write_all_at};

pub struct UnixDisk {
    pub id: String,
    pub file: File,
    pub capacity: u64,
    pub sector: u32,
    /// The descriptor bypasses the page cache (O_DIRECT / F_NOCACHE). Only consulted on Linux:
    /// macOS always opens the raw device with F_NOCACHE.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub direct: bool,
}

impl UnixDisk {
    fn drop_cache(&self) {
        #[cfg(target_os = "linux")]
        if !self.direct {
            // SAFETY: valid descriptor; advisory call.
            unsafe {
                libc::posix_fadvise(self.file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
            }
        }
    }
}

impl BlockTarget for UnixDisk {
    fn describe(&self) -> String {
        self.id.clone()
    }
    fn capacity(&self) -> u64 {
        self.capacity
    }
    fn sector_size(&self) -> u32 {
        self.sector
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        write_all_at(&self.file, offset, buf)
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        read_exact_at(&self.file, offset, buf)
    }
    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()?;
        // So the verify pass reads the medium, not what we just wrote into RAM.
        self.drop_cache();
        Ok(())
    }
    fn finish(&mut self) -> io::Result<()> {
        let r = self.file.sync_all();
        #[cfg(target_os = "linux")]
        {
            // Ask the kernel to re-read the partition table (needs CAP_SYS_ADMIN; best effort).
            const BLKRRPART: libc::c_ulong = 0x125f;
            // SAFETY: valid descriptor, no argument.
            unsafe {
                libc::ioctl(self.file.as_raw_fd(), BLKRRPART as _);
            }
        }
        r
    }
}
