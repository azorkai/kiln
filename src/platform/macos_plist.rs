//! Parsing of `diskutil list -plist` and `diskutil info -plist` output (macOS). Pure functions,
//! unit tested on every OS with captured output.

use plist::{Dictionary, Value};

use crate::drive::{Bus, Drive, Partition};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ListedDisk {
    pub ident: String,
    pub size: u64,
    pub partitions: Vec<Partition>,
}

fn dict_str(d: &Dictionary, k: &str) -> Option<String> {
    d.get(k)
        .and_then(Value::as_string)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

fn dict_u64(d: &Dictionary, k: &str) -> Option<u64> {
    d.get(k).and_then(|v| v.as_unsigned_integer())
}

fn dict_bool(d: &Dictionary, k: &str) -> Option<bool> {
    d.get(k).and_then(Value::as_boolean)
}

fn partition_of(d: &Dictionary) -> Partition {
    Partition {
        label: dict_str(d, "VolumeName"),
        mounts: dict_str(d, "MountPoint").into_iter().collect(),
        fs: dict_str(d, "Content"),
        size: dict_u64(d, "Size").unwrap_or(0),
    }
}

/// `diskutil list -plist`: whole disks with their partitions (and APFS volumes).
pub fn parse_list(xml: &[u8]) -> Result<Vec<ListedDisk>, String> {
    let v: Value = plist::from_bytes(xml).map_err(|e| format!("bad diskutil output: {e}"))?;
    let root = v.as_dictionary().ok_or("bad diskutil output")?;
    let all = root
        .get("AllDisksAndPartitions")
        .and_then(Value::as_array)
        .ok_or("diskutil output has no AllDisksAndPartitions")?;
    let mut out = Vec::new();
    for disk in all.iter().filter_map(Value::as_dictionary) {
        let Some(ident) = dict_str(disk, "DeviceIdentifier") else {
            continue;
        };
        let mut partitions: Vec<Partition> = Vec::new();
        for key in ["Partitions", "APFSVolumes"] {
            if let Some(arr) = disk.get(key).and_then(Value::as_array) {
                partitions.extend(
                    arr.iter()
                        .filter_map(Value::as_dictionary)
                        .map(partition_of),
                );
            }
        }
        if partitions.is_empty() && disk.contains_key("MountPoint") {
            partitions.push(partition_of(disk));
        }
        out.push(ListedDisk {
            ident,
            size: dict_u64(disk, "Size").unwrap_or(0),
            partitions,
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiskInfo {
    pub ident: String,
    pub name: String,
    pub size: u64,
    pub block_size: u32,
    pub internal: bool,
    pub removable: bool,
    pub writable: bool,
    pub virtual_disk: bool,
    pub bus: Bus,
    pub parent_whole: Option<String>,
    pub physical_stores: Vec<String>,
}

/// `diskutil info -plist <disk>`.
pub fn parse_info(xml: &[u8]) -> Result<DiskInfo, String> {
    let v: Value = plist::from_bytes(xml).map_err(|e| format!("bad diskutil output: {e}"))?;
    let d = v.as_dictionary().ok_or("bad diskutil output")?;
    let bus = match dict_str(d, "BusProtocol").as_deref() {
        Some("USB") => Bus::Usb,
        Some("Secure Digital") | Some("SD") => Bus::Sd,
        Some("SATA") => Bus::Sata,
        Some("PCI-Express") | Some("PCI") | Some("Apple Fabric") => Bus::Nvme,
        Some("Disk Image") | Some("Virtual Interface") => Bus::Virtual,
        Some("SAS") | Some("SCSI") | Some("Fibre Channel Interface") => Bus::Scsi,
        _ => Bus::Other,
    };
    let stores = d
        .get("APFSPhysicalStores")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_dictionary)
                .filter_map(|s| dict_str(s, "APFSPhysicalStore"))
                .collect()
        })
        .unwrap_or_default();
    Ok(DiskInfo {
        ident: dict_str(d, "DeviceIdentifier").unwrap_or_default(),
        name: dict_str(d, "MediaName")
            .or_else(|| dict_str(d, "IORegistryEntryName"))
            .unwrap_or_default(),
        size: dict_u64(d, "TotalSize")
            .or_else(|| dict_u64(d, "Size"))
            .unwrap_or(0),
        block_size: dict_u64(d, "DeviceBlockSize").unwrap_or(512) as u32,
        internal: dict_bool(d, "Internal").unwrap_or(true),
        removable: dict_bool(d, "RemovableMedia")
            .or_else(|| dict_bool(d, "Removable"))
            .unwrap_or(false)
            || dict_bool(d, "Ejectable").unwrap_or(false) && bus == Bus::Sd,
        writable: dict_bool(d, "WritableMedia").unwrap_or(true),
        virtual_disk: dict_str(d, "VirtualOrPhysical").as_deref() == Some("Virtual"),
        bus,
        parent_whole: dict_str(d, "ParentWholeDisk"),
        physical_stores: stores,
    })
}

/// `disk0s2` -> `disk0`.
pub fn whole_disk(ident: &str) -> String {
    let rest = ident.strip_prefix("disk").unwrap_or(ident);
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    format!("disk{digits}")
}

/// Combine `list` and per-disk `info` into drives. `system_disks` are whole-disk identifiers
/// that hold the running macOS.
pub fn build(listed: &[ListedDisk], infos: &[DiskInfo], system_disks: &[String]) -> Vec<Drive> {
    let mut out = Vec::new();
    for l in listed {
        let Some(info) = infos.iter().find(|i| i.ident == l.ident) else {
            continue;
        };
        // APFS containers and disk images are synthesized; the physical disk is listed too.
        if info.virtual_disk && info.bus != Bus::Usb {
            continue;
        }
        let system = system_disks
            .contains(&l.ident)
            .then(|| "contains the running macOS".to_string());
        out.push(Drive {
            id: format!("/dev/{}", l.ident),
            name: info.name.clone(),
            size: if info.size > 0 { info.size } else { l.size },
            bus: info.bus,
            removable: info.removable || (!info.internal && info.bus == Bus::Sd),
            system,
            read_only: !info.writable,
            sector_size: info.block_size.max(512),
            partitions: l.partitions.clone(),
        });
    }
    out
}

/// `osascript` argument that runs `command` as root with the standard password prompt.
pub fn osascript_admin(command: &str) -> String {
    let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
    format!("do shell script \"{escaped}\" with administrator privileges")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>AllDisksAndPartitions</key>
  <array>
    <dict>
      <key>Content</key><string>GUID_partition_scheme</string>
      <key>DeviceIdentifier</key><string>disk0</string>
      <key>Partitions</key>
      <array>
        <dict><key>Content</key><string>EFI</string><key>DeviceIdentifier</key><string>disk0s1</string><key>Size</key><integer>209715200</integer><key>VolumeName</key><string>EFI</string></dict>
        <dict><key>Content</key><string>Apple_APFS</string><key>DeviceIdentifier</key><string>disk0s2</string><key>Size</key><integer>499898105856</integer></dict>
      </array>
      <key>Size</key><integer>500107862016</integer>
    </dict>
    <dict>
      <key>APFSVolumes</key>
      <array>
        <dict><key>DeviceIdentifier</key><string>disk3s1</string><key>MountPoint</key><string>/</string><key>Size</key><integer>499898105856</integer><key>VolumeName</key><string>Macintosh HD</string></dict>
      </array>
      <key>DeviceIdentifier</key><string>disk3</string>
      <key>Size</key><integer>499898105856</integer>
    </dict>
    <dict>
      <key>Content</key><string>FDisk_partition_scheme</string>
      <key>DeviceIdentifier</key><string>disk4</string>
      <key>Partitions</key>
      <array>
        <dict><key>Content</key><string>DOS_FAT_32</string><key>DeviceIdentifier</key><string>disk4s1</string><key>MountPoint</key><string>/Volumes/STICK</string><key>Size</key><integer>31914983424</integer><key>VolumeName</key><string>STICK</string></dict>
      </array>
      <key>Size</key><integer>32015679488</integer>
    </dict>
  </array>
</dict>
</plist>"#;

    fn info(ident: &str, extra: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>DeviceIdentifier</key><string>{ident}</string>{extra}</dict></plist>"#
        )
    }

    #[test]
    fn parses_list() {
        let l = parse_list(LIST.as_bytes()).unwrap();
        assert_eq!(l.len(), 3);
        assert_eq!(l[0].ident, "disk0");
        assert_eq!(l[0].partitions.len(), 2);
        assert_eq!(l[2].partitions[0].mounts, vec!["/Volumes/STICK"]);
        assert_eq!(l[2].partitions[0].label.as_deref(), Some("STICK"));
    }

    #[test]
    fn builds_drives_and_marks_system() {
        let l = parse_list(LIST.as_bytes()).unwrap();
        let i0 = parse_info(info("disk0", "<key>Internal</key><true/><key>BusProtocol</key><string>Apple Fabric</string><key>MediaName</key><string>APPLE SSD AP0512Q</string><key>TotalSize</key><integer>500107862016</integer><key>VirtualOrPhysical</key><string>Physical</string>").as_bytes()).unwrap();
        let i3 = parse_info(info("disk3", "<key>Internal</key><true/><key>VirtualOrPhysical</key><string>Virtual</string><key>APFSPhysicalStores</key><array><dict><key>APFSPhysicalStore</key><string>disk0s2</string></dict></array>").as_bytes()).unwrap();
        let i4 = parse_info(info("disk4", "<key>Internal</key><false/><key>BusProtocol</key><string>USB</string><key>RemovableMedia</key><true/><key>MediaName</key><string>SanDisk Ultra</string><key>TotalSize</key><integer>32015679488</integer><key>WritableMedia</key><true/><key>DeviceBlockSize</key><integer>512</integer>").as_bytes()).unwrap();
        assert_eq!(i3.physical_stores, vec!["disk0s2"]);
        let system = vec![whole_disk(&i3.physical_stores[0]), "disk3".to_string()];
        let drives = build(&l, &[i0, i3, i4], &system);
        assert_eq!(drives.len(), 2, "the synthesized APFS container is skipped");
        let ssd = &drives[0];
        assert_eq!(ssd.id, "/dev/disk0");
        assert!(ssd.system.is_some());
        assert!(ssd.blocked(true, None).is_some());
        let usb = &drives[1];
        assert_eq!(usb.id, "/dev/disk4");
        assert_eq!(usb.bus, Bus::Usb);
        assert!(usb.removable && usb.system.is_none());
        assert!(usb.is_default_visible());
        assert_eq!(usb.name, "SanDisk Ultra");
    }

    #[test]
    fn helpers() {
        assert_eq!(whole_disk("disk0s2"), "disk0");
        assert_eq!(whole_disk("disk12"), "disk12");
        assert_eq!(
            osascript_admin(r#"'/Applications/kiln' --helper "x""#),
            r#"do shell script "'/Applications/kiln' --helper \"x\"" with administrator privileges"#
        );
    }
}
