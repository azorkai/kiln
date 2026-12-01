//! macOS: drives from `diskutil`, writing to the raw `/dev/rdiskN` as root (the helper is
//! started through `osascript ... with administrator privileges`).

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::process::{Command, Stdio};

use super::OpenError;
use super::macos_plist::{self, DiskInfo};
use super::unix_disk::UnixDisk;
use crate::drive::Drive;
use crate::target::BlockTarget;

fn diskutil(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("diskutil")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run diskutil: {e}"))?;
    if !out.status.success() {
        return Err(format!("diskutil {} failed", args.join(" ")));
    }
    Ok(out.stdout)
}

fn info(target: &str) -> Result<DiskInfo, String> {
    macos_plist::parse_info(&diskutil(&["info", "-plist", target])?)
}

fn system_disks() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(root) = info("/")
        && let Some(parent) = root.parent_whole
    {
        if let Ok(container) = info(&parent) {
            for s in container.physical_stores {
                out.push(macos_plist::whole_disk(&s));
            }
        }
        out.push(parent);
    }
    out
}

pub fn list_drives() -> Result<Vec<Drive>, String> {
    let listed = macos_plist::parse_list(&diskutil(&["list", "-plist"])?)?;
    let infos: Vec<DiskInfo> = listed.iter().filter_map(|l| info(&l.ident).ok()).collect();
    Ok(macos_plist::build(&listed, &infos, &system_disks()))
}

fn disk_ident(id: &str) -> Result<String, OpenError> {
    let ident = id
        .strip_prefix("/dev/")
        .filter(|n| {
            n.starts_with("disk") && n.len() > 4 && n[4..].bytes().all(|b| b.is_ascii_digit())
        })
        .ok_or_else(|| OpenError::Failed(format!("not a whole-disk device: {id}")))?;
    Ok(ident.to_string())
}

const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;
const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419;

pub fn open_target(id: &str, expected_size: u64) -> Result<Box<dyn BlockTarget>, OpenError> {
    let ident = disk_ident(id)?;
    if !super::is_elevated() {
        return Err(OpenError::NeedsElevation(
            "writing a drive needs administrator rights".into(),
        ));
    }
    let ok = Command::new("diskutil")
        .args(["unmountDisk", "force", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return Err(OpenError::Failed(format!(
            "cannot unmount {id}: a volume on it is in use"
        )));
    }
    let raw = format!("/dev/r{ident}");
    let file: File = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&raw)
        .map_err(|e| OpenError::Failed(format!("cannot open {raw}: {e}")))?;
    let mut block: u32 = 0;
    let mut count: u64 = 0;
    // SAFETY: valid descriptor and out pointers of the documented types.
    unsafe {
        libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
        if libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKSIZE, &mut block) != 0
            || libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKCOUNT, &mut count) != 0
        {
            return Err(OpenError::Failed(format!("cannot read the size of {raw}")));
        }
    }
    let block = block.max(512);
    let size = count * block as u64;
    if size != expected_size {
        return Err(OpenError::Failed(format!(
            "the drive changed since it was selected (size {size} instead of {expected_size}); select it again"
        )));
    }
    Ok(Box::new(UnixDisk {
        id: id.to_string(),
        file,
        capacity: size,
        sector: block,
        direct: true,
    }))
}

pub fn eject(id: &str) -> Result<(), String> {
    disk_ident(id).map_err(|e| e.to_string())?;
    let ok = Command::new("diskutil")
        .args(["eject", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        Ok(())
    } else {
        Err("macOS refused to eject the drive; it may still be in use".into())
    }
}

pub fn spawn_elevated(exe: &str, args: &[String]) -> Result<std::process::Child, String> {
    let mut cmd = super::shell_quote(exe);
    for a in args {
        cmd.push(' ');
        cmd.push_str(&super::shell_quote(a));
    }
    Command::new("osascript")
        .arg("-e")
        .arg(macos_plist::osascript_admin(&cmd))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot ask for administrator rights: {e}"))
}
