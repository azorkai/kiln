//! Drive model and the selection policy: which drives are shown and which may be written.
//!
//! The policy lives here, separate from the platform code that fills in [`Drive`], so it is the
//! same on every OS and is unit tested. The elevated helper applies it again before it opens a
//! device, so a crafted command line cannot reach the system disk either.

use serde::{Deserialize, Serialize};

use crate::util::format_bytes;

/// USB drives larger than this that do not report removable media are treated as external hard
/// disks: hidden unless "Show all drives" is on. Real USB sticks and SD cards above 256 GB
/// almost always report removable media.
pub const LARGE_FIXED_USB: u64 = 256_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Bus {
    Usb,
    Sd,
    Mmc,
    Sata,
    Nvme,
    Scsi,
    Virtual,
    #[default]
    Other,
}

impl Bus {
    pub fn label(self) -> &'static str {
        match self {
            Bus::Usb => "USB",
            Bus::Sd => "SD",
            Bus::Mmc => "MMC",
            Bus::Sata => "SATA",
            Bus::Nvme => "NVMe",
            Bus::Scsi => "SCSI",
            Bus::Virtual => "Virtual",
            Bus::Other => "Other",
        }
    }

    pub fn is_card_or_usb(self) -> bool {
        matches!(self, Bus::Usb | Bus::Sd | Bus::Mmc)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Partition {
    /// Volume label, if the file system has one.
    pub label: Option<String>,
    /// Drive letters (`E:\`) or mount points (`/media/usb`).
    pub mounts: Vec<String>,
    /// File system name (`FAT32`, `exfat`, `ext4`), if known.
    pub fs: Option<String>,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drive {
    /// Device path used to open the drive for writing:
    /// `\\.\PhysicalDrive2`, `/dev/sdb`, `/dev/disk4`.
    pub id: String,
    /// Vendor and model, e.g. "SanDisk Ultra".
    pub name: String,
    pub size: u64,
    pub bus: Bus,
    /// The device reports removable media.
    pub removable: bool,
    /// Why this drive must never be written (holds the running OS, the page file, kiln itself).
    pub system: Option<String>,
    pub read_only: bool,
    /// Logical sector size in bytes (I/O alignment).
    pub sector_size: u32,
    pub partitions: Vec<Partition>,
}

/// Why a drive cannot be picked right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// Holds the running operating system (or kiln itself). Never selectable.
    System(String),
    /// Not a USB stick or memory card; only listed with "Show all drives".
    Hidden,
    ReadOnly,
    /// No medium (empty card reader slot) or size unknown.
    NoMedia,
    TooSmall {
        need: u64,
        have: u64,
    },
}

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Blocked::System(why) => write!(f, "system drive: {why}"),
            Blocked::Hidden => write!(f, "not a removable drive (enable \"Show all drives\")"),
            Blocked::ReadOnly => write!(f, "write-protected"),
            Blocked::NoMedia => write!(f, "no medium inserted"),
            Blocked::TooSmall { need, have } => write!(
                f,
                "too small: image needs {}, drive has {}",
                format_bytes(*need),
                format_bytes(*have)
            ),
        }
    }
}

impl Drive {
    /// Shown in the default list: USB sticks and memory cards that do not hold the system.
    pub fn is_default_visible(&self) -> bool {
        if self.system.is_some() || (self.size == 0 && !self.bus.is_card_or_usb()) {
            return false;
        }
        match self.bus {
            Bus::Sd => true,
            // eMMC soldered to the board reports MMC without removable media.
            Bus::Mmc => self.removable,
            Bus::Usb => self.removable || self.size <= LARGE_FIXED_USB,
            _ => self.removable && !matches!(self.bus, Bus::Nvme | Bus::Virtual),
        }
    }

    /// Listed at all? System drives are listed only with "Show all drives", and even then
    /// they are greyed out.
    pub fn is_listed(&self, show_all: bool) -> bool {
        show_all || self.is_default_visible()
    }

    /// `None` if the drive may be written with an image of `image_size` bytes (when known).
    pub fn blocked(&self, show_all: bool, image_size: Option<u64>) -> Option<Blocked> {
        if let Some(why) = &self.system {
            return Some(Blocked::System(why.clone()));
        }
        if !show_all && !self.is_default_visible() {
            return Some(Blocked::Hidden);
        }
        if self.size == 0 {
            return Some(Blocked::NoMedia);
        }
        if self.read_only {
            return Some(Blocked::ReadOnly);
        }
        if let Some(need) = image_size
            && need > self.size
        {
            return Some(Blocked::TooSmall {
                need,
                have: self.size,
            });
        }
        None
    }

    /// Short name for lists and dialogs: "SanDisk Ultra (E:)".
    pub fn display_name(&self) -> String {
        let mounts: Vec<&str> = self
            .partitions
            .iter()
            .flat_map(|p| p.mounts.iter().map(|m| m.trim_end_matches(['\\', '/'])))
            .filter(|m| !m.is_empty())
            .collect();
        let name = if self.name.trim().is_empty() {
            "Unnamed drive"
        } else {
            self.name.trim()
        };
        if mounts.is_empty() {
            name.to_string()
        } else {
            format!("{name} ({})", mounts.join(", "))
        }
    }

    /// Volume labels joined, for the drive card ("BOOT, rootfs").
    pub fn labels(&self) -> String {
        self.partitions
            .iter()
            .filter_map(|p| p.label.as_deref())
            .filter(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Matches what the user typed after `--to` against the list: the full id
/// (`\\.\PhysicalDrive2`, `/dev/sdb`), the bare name (`PhysicalDrive2`, `sdb`, `disk4`) or,
/// on Windows, just the disk number (`2`).
pub fn find_drive<'a>(drives: &'a [Drive], wanted: &str) -> Option<&'a Drive> {
    let w = wanted.trim();
    if w.is_empty() {
        return None;
    }
    let lw = w.to_ascii_lowercase();
    drives.iter().find(|d| {
        let id = d.id.to_ascii_lowercase();
        if id == lw {
            return true;
        }
        let bare = id
            .trim_start_matches(r"\\.\")
            .trim_start_matches("/dev/")
            .to_string();
        if bare == lw || format!("/dev/{bare}") == lw || format!("/dev/r{bare}") == lw {
            return true;
        }
        if let Some(n) = bare.strip_prefix("physicaldrive") {
            return n == lw;
        }
        false
    })
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub fn usb_stick() -> Drive {
        Drive {
            id: r"\\.\PhysicalDrive2".into(),
            name: "SanDisk Ultra".into(),
            size: 32_017_047_552,
            bus: Bus::Usb,
            removable: true,
            system: None,
            read_only: false,
            sector_size: 512,
            partitions: vec![Partition {
                label: Some("SANDISK".into()),
                mounts: vec![r"E:\".into()],
                fs: Some("FAT32".into()),
                size: 32_000_000_000,
            }],
        }
    }

    pub fn system_ssd() -> Drive {
        Drive {
            id: r"\\.\PhysicalDrive0".into(),
            name: "Samsung SSD 980".into(),
            size: 1_000_204_886_016,
            bus: Bus::Nvme,
            removable: false,
            system: Some("contains the running Windows (C:)".into()),
            read_only: false,
            sector_size: 512,
            partitions: vec![],
        }
    }

    pub fn data_hdd() -> Drive {
        Drive {
            id: r"\\.\PhysicalDrive1".into(),
            name: "WDC WD40EZRZ".into(),
            size: 4_000_787_030_016,
            bus: Bus::Sata,
            removable: false,
            system: None,
            read_only: false,
            sector_size: 4096,
            partitions: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn usb_stick_is_visible_and_selectable() {
        let d = usb_stick();
        assert!(d.is_default_visible());
        assert_eq!(d.blocked(false, Some(4_000_000_000)), None);
    }

    #[test]
    fn system_drive_is_never_selectable() {
        let d = system_ssd();
        assert!(!d.is_default_visible());
        assert!(matches!(d.blocked(false, None), Some(Blocked::System(_))));
        // Not even with "Show all drives".
        assert!(matches!(d.blocked(true, None), Some(Blocked::System(_))));
        // A system drive on USB (Windows To Go, booted from a stick) is still protected.
        let mut usb_system = usb_stick();
        usb_system.system = Some("contains the running Windows".into());
        assert!(!usb_system.is_default_visible());
        assert!(matches!(
            usb_system.blocked(true, Some(1)),
            Some(Blocked::System(_))
        ));
    }

    #[test]
    fn fixed_disks_need_show_all() {
        let d = data_hdd();
        assert!(!d.is_default_visible());
        assert_eq!(d.blocked(false, None), Some(Blocked::Hidden));
        assert_eq!(d.blocked(true, None), None);
    }

    #[test]
    fn large_usb_hdd_is_hidden_by_default() {
        let mut d = usb_stick();
        d.removable = false;
        d.size = 2_000_398_934_016;
        assert!(!d.is_default_visible());
        // Small fixed-reporting USB sticks still show up.
        d.size = 64_000_000_000;
        assert!(d.is_default_visible());
    }

    #[test]
    fn image_larger_than_drive_is_refused() {
        let d = usb_stick();
        let b = d.blocked(false, Some(d.size + 1));
        assert_eq!(
            b,
            Some(Blocked::TooSmall {
                need: d.size + 1,
                have: d.size
            })
        );
        assert_eq!(d.blocked(false, Some(d.size)), None);
    }

    #[test]
    fn read_only_and_empty_readers() {
        let mut d = usb_stick();
        d.read_only = true;
        assert_eq!(d.blocked(false, None), Some(Blocked::ReadOnly));
        let mut e = usb_stick();
        e.bus = Bus::Sd;
        e.size = 0;
        assert!(e.is_default_visible());
        assert_eq!(e.blocked(false, None), Some(Blocked::NoMedia));
    }

    #[test]
    fn find_by_various_names() {
        let mut lin = usb_stick();
        lin.id = "/dev/sdb".into();
        let mut mac = usb_stick();
        mac.id = "/dev/disk4".into();
        let drives = vec![system_ssd(), usb_stick(), lin, mac];
        assert_eq!(
            find_drive(&drives, "2").map(|d| d.id.as_str()),
            Some(r"\\.\PhysicalDrive2")
        );
        assert_eq!(
            find_drive(&drives, "physicaldrive2").map(|d| d.id.as_str()),
            Some(r"\\.\PhysicalDrive2")
        );
        assert_eq!(
            find_drive(&drives, r"\\.\PHYSICALDRIVE0").map(|d| d.id.as_str()),
            Some(r"\\.\PhysicalDrive0")
        );
        assert_eq!(
            find_drive(&drives, "sdb").map(|d| d.id.as_str()),
            Some("/dev/sdb")
        );
        assert_eq!(
            find_drive(&drives, "/dev/rdisk4").map(|d| d.id.as_str()),
            Some("/dev/disk4")
        );
        assert!(find_drive(&drives, "9").is_none());
        assert!(find_drive(&drives, "").is_none());
    }

    #[test]
    fn display_names() {
        assert_eq!(usb_stick().display_name(), "SanDisk Ultra (E:)");
        assert_eq!(usb_stick().labels(), "SANDISK");
        let mut d = usb_stick();
        d.name = " ".into();
        d.partitions.clear();
        assert_eq!(d.display_name(), "Unnamed drive");
    }
}
