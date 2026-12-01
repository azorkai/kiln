//! OS-specific drive listing, raw device access, elevation and eject.
//!
//! Every platform exposes the same small set of functions; the rest of kiln is shared.

use crate::drive::Drive;
use crate::target::BlockTarget;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::quote_arg;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "linux", test))]
pub mod linux_sysfs;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", test))]
pub mod macos_plist;

#[cfg(unix)]
mod unix_disk;

/// Why a device could not be opened for writing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// Needs administrator / root rights: retry through the elevated helper.
    NeedsElevation(String),
    Failed(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::NeedsElevation(m) | OpenError::Failed(m) => f.write_str(m),
        }
    }
}

/// Lists the drives of this machine. Read-only and needs no special rights.
pub fn list_drives() -> Result<Vec<Drive>, String> {
    #[cfg(windows)]
    return windows::list_drives();
    #[cfg(target_os = "linux")]
    return linux::list_drives();
    #[cfg(target_os = "macos")]
    return macos::list_drives();
    #[allow(unreachable_code)]
    Err("drive listing is not supported on this operating system".into())
}

/// Opens a drive for raw writing: unmounts / locks its volumes first and checks it still has
/// the size the user saw when selecting it.
pub fn open_target(id: &str, expected_size: u64) -> Result<Box<dyn BlockTarget>, OpenError> {
    #[cfg(windows)]
    return windows::open_target(id, expected_size).map_err(|m| {
        if m.starts_with("access denied") {
            OpenError::NeedsElevation(m)
        } else {
            OpenError::Failed(m)
        }
    });
    #[cfg(target_os = "linux")]
    return linux::open_target(id, expected_size);
    #[cfg(target_os = "macos")]
    return macos::open_target(id, expected_size);
    #[allow(unreachable_code)]
    {
        let _ = (id, expected_size);
        Err(OpenError::Failed(
            "not supported on this operating system".into(),
        ))
    }
}

/// Running with administrator / root rights?
pub fn is_elevated() -> bool {
    #[cfg(windows)]
    return windows::is_elevated();
    #[cfg(unix)]
    // SAFETY: geteuid has no preconditions.
    return unsafe { libc::geteuid() } == 0;
    #[allow(unreachable_code)]
    false
}

/// Safely remove the drive after writing.
pub fn eject(id: &str) -> Result<(), String> {
    #[cfg(windows)]
    return windows::eject(id);
    #[cfg(target_os = "linux")]
    return linux::eject(id);
    #[cfg(target_os = "macos")]
    return macos::eject(id);
    #[allow(unreachable_code)]
    {
        let _ = id;
        Err("eject is not supported on this operating system".into())
    }
}

/// A running helper process.
pub enum Child {
    Plain(std::process::Child),
    #[cfg(windows)]
    Elevated(windows::ElevatedChild),
}

impl Child {
    /// Exit code once the process has ended.
    pub fn try_wait(&mut self) -> Option<i32> {
        match self {
            Child::Plain(c) => c.try_wait().ok().flatten().map(|s| s.code().unwrap_or(-1)),
            #[cfg(windows)]
            Child::Elevated(c) => c.try_wait(),
        }
    }
}

/// Start `exe` (normally kiln itself) with `args`. With `elevate` it asks for administrator rights
/// (UAC on Windows, polkit's pkexec on Linux, the macOS password prompt). The process never
/// shows a window.
pub fn spawn_self_with(
    exe: &std::path::Path,
    args: &[String],
    elevate: bool,
) -> Result<Child, String> {
    let exe = exe.to_string_lossy().to_string();
    if elevate {
        #[cfg(windows)]
        return windows::spawn_elevated(&exe, args).map(Child::Elevated);
        #[cfg(target_os = "linux")]
        return linux::spawn_elevated(&exe, args).map(Child::Plain);
        #[cfg(target_os = "macos")]
        return macos::spawn_elevated(&exe, args).map(Child::Plain);
    }
    spawn_plain(&exe, args).map(Child::Plain)
}

/// Start `exe args` without elevation and without a console window.
pub fn spawn_plain(exe: &str, args: &[String]) -> Result<std::process::Child, String> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().map_err(|e| format!("cannot start {exe}: {e}"))
}

/// Quote one argument for a POSIX shell.
pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@,+".contains(&b))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_quoting() {
        assert_eq!(shell_quote("/dev/disk4"), "/dev/disk4");
        assert_eq!(shell_quote("my image.iso"), "'my image.iso'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }
}
