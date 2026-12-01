//! Looks at the first 64 KiB of an image and tells whether a raw byte-for-byte copy can boot.
//!
//! USB boot needs a partition table (MBR or GPT) at the start of the stick. Linux distribution
//! ISOs are "hybrid": an ISO 9660 file system that also carries an MBR, so `dd` works. A plain
//! ISO (Windows installation media, many older or vendor ISOs) only has the CD/DVD El Torito
//! boot record: written raw it does not boot from USB.

use serde::{Deserialize, Serialize};

/// How many leading bytes [`inspect`] wants. Volume descriptors start at 32 KiB.
pub const HEAD_LEN: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootKind {
    /// A disk image with an MBR or GPT (Raspberry Pi OS, Armbian, ...).
    DiskImage,
    /// ISO 9660 with an MBR too: writes and boots fine (Ubuntu, Fedora, Debian, ...).
    HybridIso,
    /// ISO / UDF without a partition table: written raw it will not boot from USB.
    PlainIso,
    /// A Windows installation ISO (also plain): needs a tool that builds a bootable
    /// Windows USB from its files.
    WindowsIso,
    /// Nothing recognised (could be a raw file system or data). Written as is.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootInfo {
    pub kind: BootKind,
    pub mbr: bool,
    pub gpt: bool,
    pub iso9660: bool,
    pub udf: bool,
    pub el_torito: bool,
    /// ISO 9660 volume identifier, trimmed.
    pub volume_id: Option<String>,
}

impl BootInfo {
    /// A warning to show before writing, if any.
    pub fn warning(&self) -> Option<&'static str> {
        match self.kind {
            BootKind::WindowsIso => Some(
                "This is a Windows installation ISO. Windows ISOs are not hybrid images: written byte-for-byte (like dd or kiln do) the stick will not boot. Use a tool that builds a Windows installer from the ISO's files, such as Microsoft's Media Creation Tool or Rufus.",
            ),
            BootKind::PlainIso => Some(
                "This ISO has no MBR or GPT partition table (it is not a hybrid ISO). Written byte-for-byte it will most likely not boot from USB. It may only boot from a CD/DVD.",
            ),
            _ => None,
        }
    }

    pub fn summary(&self) -> &'static str {
        match self.kind {
            BootKind::DiskImage => "disk image (partition table found)",
            BootKind::HybridIso => "hybrid ISO, bootable from USB",
            BootKind::PlainIso => "non-hybrid ISO (no partition table)",
            BootKind::WindowsIso => "Windows installation ISO",
            BootKind::Unknown => "no partition table found",
        }
    }
}

fn has_mbr_signature(head: &[u8]) -> bool {
    head.len() >= 512 && head[510] == 0x55 && head[511] == 0xAA
}

fn has_gpt(head: &[u8]) -> bool {
    // "EFI PART" in LBA 1, for 512-byte and 4096-byte sectors.
    [512usize, 4096]
        .iter()
        .any(|&off| head.len() >= off + 8 && &head[off..off + 8] == b"EFI PART")
}

/// An MBR whose partition entries are all empty is just a boot-sector signature, as written
/// by some ISO tools. Hybrid ISOs have at least one real entry.
fn mbr_has_partition(head: &[u8]) -> bool {
    (0..4).any(|i| {
        let e = &head[446 + i * 16..446 + (i + 1) * 16];
        let ptype = e[4];
        let sectors = u32::from_le_bytes([e[12], e[13], e[14], e[15]]);
        ptype != 0 && sectors != 0
    })
}

pub fn inspect(head: &[u8]) -> BootInfo {
    let gpt = has_gpt(head);
    let mbr = has_mbr_signature(head) && (mbr_has_partition(head) || gpt);
    let mut iso9660 = false;
    let mut udf = false;
    let mut el_torito = false;
    let mut volume_id = None;
    // Volume descriptors: 2048-byte sectors from sector 16.
    let mut off = 16 * 2048;
    while off + 2048 <= head.len() {
        let d = &head[off..off + 2048];
        let ident = &d[1..6];
        match ident {
            b"CD001" => {
                iso9660 = true;
                match d[0] {
                    0 if d[7..30].starts_with(b"EL TORITO SPECIFICATION") => el_torito = true,
                    1 if volume_id.is_none() => {
                        let raw = String::from_utf8_lossy(&d[40..72]);
                        let v = raw.trim().trim_end_matches('\0').trim().to_string();
                        if !v.is_empty() {
                            volume_id = Some(v);
                        }
                    }
                    255 => {}
                    _ => {}
                }
            }
            b"BEA01" | b"NSR02" | b"NSR03" | b"TEA01" => udf = true,
            _ => {}
        }
        off += 2048;
    }
    let windows = volume_id.as_deref().is_some_and(is_windows_volume_id);
    let kind = if iso9660 || udf {
        if mbr || gpt {
            BootKind::HybridIso
        } else if windows || (udf && !iso9660) {
            BootKind::WindowsIso
        } else {
            BootKind::PlainIso
        }
    } else if mbr || gpt {
        BootKind::DiskImage
    } else {
        BootKind::Unknown
    };
    BootInfo {
        kind,
        mbr,
        gpt,
        iso9660,
        udf,
        el_torito,
        volume_id,
    }
}

/// Volume labels Microsoft uses on Windows install media: `CCCOMA_X64FRE_EN-US_DV9`,
/// `CPBA_X64FRE_...`, `CENA_X64FREV_...`, `J_CCSA_X64FRE_...`, `ESD-ISO`, `SSS_X64FREE_...`,
/// `Win10_22H2_English_x64`, `WIN11...`.
fn is_windows_volume_id(v: &str) -> bool {
    let u = v.to_ascii_uppercase();
    u.contains("X64FRE")
        || u.contains("X86FRE")
        || u.contains("A64FRE")
        || u.contains("ARM64FRE")
        || u.starts_with("CCCOMA")
        || u.starts_with("CCSA")
        || u.starts_with("J_CCSA")
        || u.starts_with("ESD-ISO")
        || u.starts_with("WIN10")
        || u.starts_with("WIN11")
        || u.starts_with("WINDOWS")
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// A synthetic ISO head: primary volume descriptor (+ El Torito) and optionally an MBR.
    pub fn iso_head(volume: &str, mbr: bool, udf: bool) -> Vec<u8> {
        let mut h = vec![0u8; HEAD_LEN];
        if mbr {
            h[510] = 0x55;
            h[511] = 0xAA;
            // One partition entry: type 0x17 (hidden NTFS / ISO hybrid style), 1000 sectors.
            h[446 + 4] = 0x17;
            h[446 + 12..446 + 16].copy_from_slice(&1000u32.to_le_bytes());
        }
        let pvd = 16 * 2048;
        h[pvd] = 1;
        h[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
        h[pvd + 6] = 1;
        let mut vid = [b' '; 32];
        vid[..volume.len()].copy_from_slice(volume.as_bytes());
        h[pvd + 40..pvd + 72].copy_from_slice(&vid);
        let br = 17 * 2048;
        h[br] = 0;
        h[br + 1..br + 6].copy_from_slice(b"CD001");
        h[br + 7..br + 30].copy_from_slice(b"EL TORITO SPECIFICATION");
        let term = 18 * 2048;
        h[term] = 255;
        h[term + 1..term + 6].copy_from_slice(b"CD001");
        if udf {
            let b = 19 * 2048;
            h[b + 1..b + 6].copy_from_slice(b"BEA01");
            let n = 20 * 2048;
            h[n + 1..n + 6].copy_from_slice(b"NSR02");
        }
        h
    }

    pub fn disk_head(gpt: bool) -> Vec<u8> {
        let mut h = vec![0u8; HEAD_LEN];
        h[510] = 0x55;
        h[511] = 0xAA;
        if gpt {
            // Protective MBR entry.
            h[446 + 4] = 0xEE;
            h[446 + 12..446 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
            h[512..520].copy_from_slice(b"EFI PART");
        } else {
            h[446 + 4] = 0x0C;
            h[446 + 12..446 + 16].copy_from_slice(&524_288u32.to_le_bytes());
        }
        h
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn hybrid_linux_iso() {
        let i = inspect(&iso_head("Ubuntu 24.04.1 LTS amd64", true, false));
        assert_eq!(i.kind, BootKind::HybridIso);
        assert!(i.iso9660 && i.mbr && i.el_torito);
        assert_eq!(i.volume_id.as_deref(), Some("Ubuntu 24.04.1 LTS amd64"));
        assert!(i.warning().is_none());
    }

    #[test]
    fn windows_iso_is_flagged() {
        let i = inspect(&iso_head("CCCOMA_X64FRE_EN-US_DV9", false, true));
        assert_eq!(i.kind, BootKind::WindowsIso);
        assert!(i.warning().unwrap().contains("Windows"));
    }

    #[test]
    fn plain_iso_is_flagged() {
        let i = inspect(&iso_head("FREEDOS_LEGACY", false, false));
        assert_eq!(i.kind, BootKind::PlainIso);
        assert!(i.warning().is_some());
    }

    #[test]
    fn empty_mbr_signature_is_not_hybrid() {
        // 55AA without partition entries (seen on some non-hybrid ISOs).
        let mut h = iso_head("SOMEISO", false, false);
        h[510] = 0x55;
        h[511] = 0xAA;
        assert_eq!(inspect(&h).kind, BootKind::PlainIso);
    }

    #[test]
    fn disk_images() {
        assert_eq!(inspect(&disk_head(false)).kind, BootKind::DiskImage);
        let g = inspect(&disk_head(true));
        assert_eq!(g.kind, BootKind::DiskImage);
        assert!(g.gpt);
    }

    #[test]
    fn unknown_and_short() {
        assert_eq!(inspect(&[0u8; 100]).kind, BootKind::Unknown);
        assert_eq!(inspect(&[]).kind, BootKind::Unknown);
        assert_eq!(inspect(&vec![0u8; HEAD_LEN]).kind, BootKind::Unknown);
    }

    #[test]
    fn windows_labels() {
        for v in [
            "CCCOMA_X64FRE_EN-US_DV9",
            "CPBA_X64FRE_DE-DE_DV5",
            "J_CCSA_X64FRE_TR-TR_DV5",
            "ESD-ISO",
            "Win10_22H2_English_x64",
        ] {
            assert!(is_windows_volume_id(v), "{v}");
        }
        assert!(!is_windows_volume_id("Ubuntu-Server 24.04"));
        assert!(!is_windows_volume_id("ARCH_202411"));
    }
}
