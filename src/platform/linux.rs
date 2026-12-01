//! Linux: drives from sysfs; writing through udisks2 (D-Bus, polkit asks for permission and
//! hands us a file descriptor) or, as root / via pkexec, by opening the device directly.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd};
use std::path::Path;
use std::process::{Command, Stdio};

use super::OpenError;
use super::linux_sysfs::{self, SysFs};
use super::unix_disk::UnixDisk;
use crate::drive::Drive;
use crate::target::BlockTarget;

struct RealSys;

impl SysFs for RealSys {
    fn block_devices(&self) -> Vec<String> {
        list_dir(Path::new("/sys/block"))
    }
    fn read(&self, dev: &str, attr: &str) -> Option<String> {
        fs::read_to_string(format!("/sys/block/{dev}/{attr}"))
            .ok()
            .map(|s| s.trim().to_string())
    }
    fn list(&self, dev: &str, sub: &str) -> Vec<String> {
        let p = if sub.is_empty() {
            format!("/sys/block/{dev}")
        } else {
            format!("/sys/block/{dev}/{sub}")
        };
        list_dir(Path::new(&p))
    }
    fn devpath(&self, dev: &str) -> String {
        fs::canonicalize(format!("/sys/block/{dev}"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

fn list_dir(p: &Path) -> Vec<String> {
    fs::read_dir(p)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn labels() -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Ok(rd) = fs::read_dir("/dev/disk/by-label") {
        for e in rd.flatten() {
            if let Ok(target) = fs::read_link(e.path())
                && let Some(dev) = target.file_name()
            {
                out.insert(
                    dev.to_string_lossy().into_owned(),
                    linux_sysfs::unescape(&e.file_name().to_string_lossy()),
                );
            }
        }
    }
    out
}

pub fn list_drives() -> Result<Vec<Drive>, String> {
    let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let swaps = fs::read_to_string("/proc/swaps").unwrap_or_default();
    Ok(linux_sysfs::scan(
        &RealSys,
        &linux_sysfs::parse_mounts(&mounts),
        &linux_sysfs::parse_swaps(&swaps),
        &labels(),
    ))
}

const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;
const BLKSSZGET: libc::c_ulong = 0x1268;

fn device_geometry(f: &File) -> Result<(u64, u32), String> {
    let mut size: u64 = 0;
    let mut sector: libc::c_int = 0;
    // SAFETY: valid descriptor and out pointers of the documented types.
    unsafe {
        if libc::ioctl(f.as_raw_fd(), BLKGETSIZE64 as _, &mut size) != 0 {
            return Err(format!(
                "cannot read the device size: {}",
                std::io::Error::last_os_error()
            ));
        }
        if libc::ioctl(f.as_raw_fd(), BLKSSZGET as _, &mut sector) != 0 {
            sector = 512;
        }
    }
    Ok((size, sector.max(512) as u32))
}

fn check_id(id: &str) -> Result<String, OpenError> {
    let name = id
        .strip_prefix("/dev/")
        .filter(|n| !n.is_empty() && !n.contains('/') && !n.contains(".."))
        .ok_or_else(|| OpenError::Failed(format!("not a block device path: {id}")))?;
    if !Path::new(&format!("/sys/block/{name}")).exists() {
        return Err(OpenError::Failed(format!("{id} is not a whole disk")));
    }
    Ok(name.to_string())
}

pub fn open_target(id: &str, expected_size: u64) -> Result<Box<dyn BlockTarget>, OpenError> {
    let name = check_id(id)?;
    let (file, direct) = if super::is_elevated() {
        open_as_root(id)?
    } else {
        open_with_udisks(&name).map_err(OpenError::NeedsElevation)?
    };
    let (size, sector) = device_geometry(&file).map_err(OpenError::Failed)?;
    if size != expected_size {
        return Err(OpenError::Failed(format!(
            "the drive changed since it was selected (size {size} instead of {expected_size}); select it again"
        )));
    }
    Ok(Box::new(UnixDisk {
        id: id.to_string(),
        file,
        capacity: size / sector as u64 * sector as u64,
        sector,
        direct,
    }))
}

fn open_as_root(id: &str) -> Result<(File, bool), OpenError> {
    // Unmount every mounted partition of the disk first.
    let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    for m in linux_sysfs::parse_mounts(&mounts) {
        if m.device.starts_with(id) {
            let ok = Command::new("umount")
                .arg(&m.point)
                .stdin(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                return Err(OpenError::Failed(format!(
                    "cannot unmount {}: it is in use",
                    m.point
                )));
            }
        }
    }
    let open = |flags: i32| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags)
            .open(id)
    };
    match open(libc::O_EXCL | libc::O_DIRECT) {
        Ok(f) => Ok((f, true)),
        Err(_) => open(libc::O_EXCL)
            .map(|f| (f, false))
            .map_err(|e| OpenError::Failed(format!("cannot open {id}: {e}"))),
    }
}

/// Unmount through udisks and get a read-write descriptor from `Block.OpenDevice`.
fn open_with_udisks(name: &str) -> Result<(File, bool), String> {
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{OwnedFd, OwnedObjectPath, Value};

    let conn = Connection::system().map_err(|e| format!("D-Bus unavailable: {e}"))?;
    let base = "/org/freedesktop/UDisks2/block_devices";
    // Partitions of the disk: names in /sys/block/<disk>/ starting with the disk name.
    let parts: Vec<String> = list_dir(Path::new(&format!("/sys/block/{name}")))
        .into_iter()
        .filter(|p| p.starts_with(name) && p != name)
        .collect();
    let empty: HashMap<&str, Value> = HashMap::new();
    for p in parts.iter().chain(std::iter::once(&name.to_string())) {
        let path = format!("{base}/{}", p.replace('-', "_2d"));
        let Ok(fs_proxy) = Proxy::new(
            &conn,
            "org.freedesktop.UDisks2",
            path.as_str(),
            "org.freedesktop.UDisks2.Filesystem",
        ) else {
            continue;
        };
        let mount_points: Result<Vec<Vec<u8>>, _> = fs_proxy.get_property("MountPoints");
        if mount_points.is_ok_and(|m| !m.is_empty()) {
            let r: Result<(), zbus::Error> = fs_proxy.call("Unmount", &(&empty,));
            if let Err(e) = r {
                return Err(format!("cannot unmount /dev/{p}: {e}"));
            }
        }
    }
    let disk_path: OwnedObjectPath = format!("{base}/{}", name.replace('-', "_2d"))
        .try_into()
        .map_err(|e| format!("bad object path: {e}"))?;
    let block = Proxy::new(
        &conn,
        "org.freedesktop.UDisks2",
        disk_path,
        "org.freedesktop.UDisks2.Block",
    )
    .map_err(|e| format!("udisks2 is not available: {e}"))?;
    let open = |flags: i32| -> Result<OwnedFd, zbus::Error> {
        let mut opts: HashMap<&str, Value> = HashMap::new();
        opts.insert("flags", Value::from(flags));
        block.call("OpenDevice", &("rw", opts))
    };
    let (fd, direct) = match open(libc::O_EXCL | libc::O_DIRECT) {
        Ok(fd) => (fd, true),
        Err(_) => (
            open(libc::O_EXCL).map_err(|e| format!("udisks2 refused to open the drive: {e}"))?,
            false,
        ),
    };
    let raw: std::os::fd::OwnedFd = fd.into();
    // SAFETY: we own the descriptor returned over D-Bus.
    let file = unsafe { File::from_raw_fd(raw.into_raw_fd()) };
    Ok((file, direct))
}

pub fn eject(id: &str) -> Result<(), String> {
    check_id(id).map_err(|e| e.to_string())?;
    let try_cmd = |prog: &str, args: &[&str]| {
        Command::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if try_cmd("udisksctl", &["power-off", "-b", id]) || try_cmd("eject", &[id]) {
        Ok(())
    } else {
        Err(
            "could not eject the drive (udisksctl and eject failed); unplug it after a few seconds"
                .into(),
        )
    }
}

pub fn spawn_elevated(exe: &str, args: &[String]) -> Result<std::process::Child, String> {
    Command::new("pkexec")
        .arg(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run pkexec (polkit) to get root rights: {e}"))
}
