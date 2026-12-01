//! Linux drive discovery from `/sys/block`, `/proc/self/mounts` and `/proc/swaps`.
//!
//! The parsing works against a [`SysFs`] trait so it is unit tested on any OS with a fake
//! tree; `linux.rs` supplies the real one.

use std::collections::{HashMap, HashSet};

use crate::drive::{Bus, Drive, Partition};

pub trait SysFs {
    /// Entries of `/sys/block`.
    fn block_devices(&self) -> Vec<String>;
    /// Contents of `/sys/block/<dev>/<attr>` (attr may contain `/`), trimmed.
    fn read(&self, dev: &str, attr: &str) -> Option<String>;
    /// Entries of the directory `/sys/block/<dev>/<sub>` (empty `sub` = the device dir).
    fn list(&self, dev: &str, sub: &str) -> Vec<String>;
    /// Resolved device path, e.g. `/sys/devices/pci0000:00/.../usb2/2-1/.../block/sdb`.
    fn devpath(&self, dev: &str) -> String;
}

/// Mount points whose disk is the running system.
const SYSTEM_MOUNTS: &[&str] = &[
    "/",
    "/boot",
    "/boot/efi",
    "/efi",
    "/usr",
    "/var",
    "/home",
    // Live systems booted from a stick: the stick itself.
    "/run/live/medium",
    "/cdrom",
    "/run/archiso/bootmnt",
    "/run/initramfs/live",
    "/lib/live/mount/medium",
];

const SKIP_PREFIXES: &[&str] = &["loop", "ram", "zram", "sr", "fd", "dm-", "md", "nbd", "zd"];

#[derive(Debug, Clone)]
pub struct Mount {
    pub device: String,
    pub point: String,
    pub fs: String,
}

/// `/proc/self/mounts` lines: `device mountpoint fstype options 0 0`, with octal escapes.
pub fn parse_mounts(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some(Mount {
                device: unescape(it.next()?),
                point: unescape(it.next()?),
                fs: it.next()?.to_string(),
            })
        })
        .collect()
}

/// `/proc/swaps`: header line, then `filename type size used priority`.
pub fn parse_swaps(text: &str) -> Vec<String> {
    text.lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next().map(unescape))
        .collect()
}

/// Undo `\040`-style octal escapes (mounts) and `\x20`-style hex escapes (udev labels).
pub fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && b.len() >= i + 4 {
            // Work on bytes: slicing the str here could split a UTF-8 character.
            let d = &b[i + 1..i + 4];
            if d.iter().all(|c| (b'0'..=b'7').contains(c)) {
                let v = (d[0] - b'0') as u32 * 64 + (d[1] - b'0') as u32 * 8 + (d[2] - b'0') as u32;
                if v <= 255 {
                    out.push(v as u8);
                    i += 4;
                    continue;
                }
            }
            if d[0] == b'x'
                && let (Some(h), Some(l)) = (hex_val(d[1]), hex_val(d[2]))
            {
                out.push(h * 16 + l);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|v| v as u8)
}

fn bus_of(sys: &dyn SysFs, dev: &str) -> Bus {
    let path = sys.devpath(dev);
    if dev.starts_with("mmcblk") {
        return match sys.read(dev, "device/type").as_deref() {
            Some("SD") => Bus::Sd,
            _ => Bus::Mmc,
        };
    }
    if dev.starts_with("nvme") {
        return Bus::Nvme;
    }
    if path.contains("/usb") {
        return Bus::Usb;
    }
    if path.contains("/virtio") || dev.starts_with("vd") || dev.starts_with("xvd") {
        return Bus::Virtual;
    }
    if path.contains("/ata") {
        return Bus::Sata;
    }
    Bus::Scsi
}

/// Physical disks behind a device-mapper / md device (`dm-0` -> `sda2` -> `sda`), following
/// stacked devices (LVM on LUKS).
fn slaves_of(sys: &dyn SysFs, dev: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 8 {
        return;
    }
    let slaves = sys.list(dev, "slaves");
    if slaves.is_empty() {
        out.push(dev.to_string());
        return;
    }
    for s in slaves {
        slaves_of(sys, &s, depth + 1, out);
    }
}

/// Every drive in `/sys/block`, with partitions, mounts, labels and the system flag.
/// `labels` maps a device name (`sdb1`) to its file system label.
pub fn scan(
    sys: &dyn SysFs,
    mounts: &[Mount],
    swaps: &[String],
    labels: &HashMap<String, String>,
) -> Vec<Drive> {
    let devices = sys.block_devices();

    // dm / md names: `/dev/mapper/<name>` -> `dm-N`.
    let mut mapper: HashMap<String, String> = HashMap::new();
    for d in &devices {
        if let Some(name) = sys.read(d, "dm/name") {
            mapper.insert(name, d.clone());
        }
    }

    // partition name -> disk name, for every disk.
    let mut part_of: HashMap<String, String> = HashMap::new();
    let mut disks = Vec::new();
    for d in &devices {
        if SKIP_PREFIXES.iter().any(|p| d.starts_with(p)) {
            continue;
        }
        disks.push(d.clone());
        part_of.insert(d.clone(), d.clone());
        for p in sys.list(d, "") {
            if p.starts_with(d.as_str())
                && p != *d
                && sys.read(&format!("{d}/{p}"), "partition").is_some()
            {
                part_of.insert(p, d.clone());
            }
        }
    }

    // Resolve a mounted device (`/dev/sda1`, `/dev/mapper/root`, `/dev/dm-0`) to disks.
    let resolve = |device: &str| -> Vec<String> {
        let name = device.trim_start_matches("/dev/");
        let name = if let Some(m) = name.strip_prefix("mapper/") {
            mapper.get(m).cloned().unwrap_or_else(|| m.to_string())
        } else {
            name.to_string()
        };
        let mut leaves = Vec::new();
        slaves_of(sys, &name, 0, &mut leaves);
        let mut out: Vec<String> = leaves
            .iter()
            .filter_map(|l| part_of.get(l).cloned())
            .collect();
        out.dedup();
        out
    };

    let mut system: HashMap<String, String> = HashMap::new();
    for m in mounts {
        if SYSTEM_MOUNTS.contains(&m.point.as_str()) {
            for disk in resolve(&m.device) {
                system.entry(disk).or_insert_with(|| {
                    format!("holds the running system ({} is mounted here)", m.point)
                });
            }
        }
    }
    for s in swaps {
        for disk in resolve(s) {
            system
                .entry(disk)
                .or_insert_with(|| "holds the system's swap space".to_string());
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for d in disks {
        if !seen.insert(d.clone()) {
            continue;
        }
        let sectors: u64 = sys
            .read(&d, "size")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let sector_size: u32 = sys
            .read(&d, "queue/logical_block_size")
            .and_then(|s| s.parse().ok())
            .unwrap_or(512);
        let vendor = sys.read(&d, "device/vendor").unwrap_or_default();
        let model = sys
            .read(&d, "device/model")
            .or_else(|| sys.read(&d, "device/name"))
            .unwrap_or_default();
        let name = format!("{vendor} {model}")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        let mut part_names: Vec<String> = part_of
            .iter()
            .filter(|(p, disk)| **disk == d && **p != d)
            .map(|(p, _)| p.clone())
            .collect();
        part_names.sort();
        if part_names.is_empty() {
            // A file system directly on the disk (superfloppy).
            part_names.push(d.clone());
        }
        let partitions = part_names
            .iter()
            .map(|p| {
                let dev = format!("/dev/{p}");
                let ms: Vec<&Mount> = mounts.iter().filter(|m| m.device == dev).collect();
                let psize = if *p == d {
                    sectors * 512
                } else {
                    sys.read(&format!("{d}/{p}"), "size")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0)
                        * 512
                };
                Partition {
                    label: labels.get(p).cloned(),
                    mounts: ms.iter().map(|m| m.point.clone()).collect(),
                    fs: ms.first().map(|m| m.fs.clone()),
                    size: psize,
                }
            })
            .collect();

        out.push(Drive {
            id: format!("/dev/{d}"),
            name,
            size: sectors * 512,
            bus: bus_of(sys, &d),
            removable: sys.read(&d, "removable").as_deref() == Some("1"),
            system: system.get(&d).cloned(),
            read_only: sys.read(&d, "ro").as_deref() == Some("1"),
            sector_size,
            partitions,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake /sys/block: attributes keyed by "dev/attr", listings keyed by "dev/sub".
    #[derive(Default)]
    struct Fake {
        devices: Vec<String>,
        attrs: HashMap<String, String>,
        dirs: HashMap<String, Vec<String>>,
        paths: HashMap<String, String>,
    }

    impl Fake {
        fn attr(&mut self, k: &str, v: &str) {
            self.attrs.insert(k.into(), v.into());
        }
        fn dir(&mut self, k: &str, v: &[&str]) {
            self.dirs
                .insert(k.into(), v.iter().map(|s| s.to_string()).collect());
        }
    }

    impl SysFs for Fake {
        fn block_devices(&self) -> Vec<String> {
            self.devices.clone()
        }
        fn read(&self, dev: &str, attr: &str) -> Option<String> {
            self.attrs.get(&format!("{dev}/{attr}")).cloned()
        }
        fn list(&self, dev: &str, sub: &str) -> Vec<String> {
            let k = if sub.is_empty() {
                dev.to_string()
            } else {
                format!("{dev}/{sub}")
            };
            self.dirs.get(&k).cloned().unwrap_or_default()
        }
        fn devpath(&self, dev: &str) -> String {
            self.paths.get(dev).cloned().unwrap_or_default()
        }
    }

    fn machine() -> Fake {
        let mut f = Fake {
            devices: ["nvme0n1", "sda", "sdb", "mmcblk0", "loop0", "dm-0"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ..Default::default()
        };
        // NVMe system disk, root on LUKS+LVM: dm-0 -> nvme0n1p2.
        f.attr("nvme0n1/size", "1953525168");
        f.attr("nvme0n1/removable", "0");
        f.attr("nvme0n1/device/model", "Samsung SSD 980 PRO 1TB");
        f.dir("nvme0n1", &["nvme0n1p1", "nvme0n1p2", "queue"]);
        f.attr("nvme0n1/nvme0n1p1/partition", "1");
        f.attr("nvme0n1/nvme0n1p1/size", "1048576");
        f.attr("nvme0n1/nvme0n1p2/partition", "2");
        f.attr("nvme0n1/nvme0n1p2/size", "1952476592");
        f.attr("dm-0/dm/name", "cryptroot");
        f.dir("dm-0/slaves", &["nvme0n1p2"]);
        f.paths.insert(
            "nvme0n1".into(),
            "/sys/devices/pci0000:00/0000:00:01.1/nvme/nvme0/nvme0n1".into(),
        );
        // SATA data disk, not mounted.
        f.attr("sda/size", "7814037168");
        f.attr("sda/removable", "0");
        f.attr("sda/device/vendor", "ATA");
        f.attr("sda/device/model", "WDC WD40EZRZ");
        f.attr("sda/queue/logical_block_size", "512");
        f.paths.insert(
            "sda".into(),
            "/sys/devices/pci0000:00/0000:00:17.0/ata3/host2/target2:0:0/2:0:0:0/block/sda".into(),
        );
        // USB stick with one FAT partition mounted.
        f.attr("sdb/size", "62531584");
        f.attr("sdb/removable", "1");
        f.attr("sdb/device/vendor", "SanDisk");
        f.attr("sdb/device/model", "Ultra");
        f.dir("sdb", &["sdb1", "holders", "queue"]);
        f.attr("sdb/sdb1/partition", "1");
        f.attr("sdb/sdb1/size", "62529536");
        f.paths.insert("sdb".into(), "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdb".into());
        // SD card in a built-in reader.
        f.attr("mmcblk0/size", "31116288");
        f.attr("mmcblk0/removable", "0");
        f.attr("mmcblk0/device/type", "SD");
        f.attr("mmcblk0/device/name", "SC32G");
        f.dir("mmcblk0", &["mmcblk0p1", "mmcblk0p2"]);
        f.attr("mmcblk0/mmcblk0p1/partition", "1");
        f.attr("mmcblk0/mmcblk0p1/size", "524288");
        f.attr("mmcblk0/mmcblk0p2/partition", "2");
        f.attr("mmcblk0/mmcblk0p2/size", "30588928");
        f.attr("loop0/size", "100");
        f
    }

    const MOUNTS: &str = "\
/dev/mapper/cryptroot / ext4 rw,relatime 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
/dev/sdb1 /media/user/MY\\040STICK vfat rw,nosuid 0 0
/dev/mmcblk0p1 /media/user/bootfs vfat rw 0 0
tmpfs /tmp tmpfs rw 0 0
";

    #[test]
    fn scans_a_typical_machine() {
        let f = machine();
        let mut labels = HashMap::new();
        labels.insert("sdb1".to_string(), "MY STICK".to_string());
        let drives = scan(&f, &parse_mounts(MOUNTS), &[], &labels);
        let ids: Vec<&str> = drives.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            ["/dev/mmcblk0", "/dev/nvme0n1", "/dev/sda", "/dev/sdb"]
        );

        let nvme = drives.iter().find(|d| d.id == "/dev/nvme0n1").unwrap();
        assert_eq!(nvme.bus, Bus::Nvme);
        assert!(
            nvme.system.as_deref().unwrap().contains("/"),
            "root via LUKS is detected"
        );
        assert!(nvme.blocked(true, None).is_some());

        let sda = drives.iter().find(|d| d.id == "/dev/sda").unwrap();
        assert_eq!(sda.bus, Bus::Sata);
        assert!(sda.system.is_none());
        assert!(!sda.is_default_visible());

        let sdb = drives.iter().find(|d| d.id == "/dev/sdb").unwrap();
        assert_eq!(sdb.bus, Bus::Usb);
        assert!(sdb.removable);
        assert_eq!(sdb.size, 62531584 * 512);
        assert_eq!(sdb.name, "SanDisk Ultra");
        assert_eq!(sdb.partitions.len(), 1);
        assert_eq!(sdb.partitions[0].mounts, vec!["/media/user/MY STICK"]);
        assert_eq!(sdb.partitions[0].label.as_deref(), Some("MY STICK"));
        assert!(sdb.is_default_visible());

        let sd = drives.iter().find(|d| d.id == "/dev/mmcblk0").unwrap();
        assert_eq!(sd.bus, Bus::Sd);
        assert_eq!(sd.partitions.len(), 2);
        assert!(sd.is_default_visible());
    }

    #[test]
    fn swap_and_live_media_are_system() {
        let f = machine();
        let mounts = parse_mounts("/dev/sdb1 /run/live/medium iso9660 ro 0 0\n");
        let swaps = parse_swaps("Filename Type Size Used Priority\n/dev/sda2 partition 1 0 -2\n");
        let mut f2 = f;
        f2.dir("sda", &["sda2"]);
        f2.attr("sda/sda2/partition", "2");
        let drives = scan(&f2, &mounts, &swaps, &HashMap::new());
        let sdb = drives.iter().find(|d| d.id == "/dev/sdb").unwrap();
        assert!(sdb.system.is_some(), "the live USB we booted from");
        let sda = drives.iter().find(|d| d.id == "/dev/sda").unwrap();
        assert!(sda.system.as_deref().unwrap().contains("swap"));
    }

    #[test]
    fn escapes() {
        assert_eq!(unescape(r"MY\040STICK"), "MY STICK");
        assert_eq!(unescape(r"MY\x20STICK"), "MY STICK");
        assert_eq!(unescape(r"plain"), "plain");
        assert_eq!(unescape(r"trail\"), r"trail\");
    }
}
