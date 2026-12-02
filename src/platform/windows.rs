//! Windows: drive listing through SetupAPI + storage IOCTLs (no administrator rights needed),
//! and the raw `\\.\PhysicalDriveN` target used by the elevated helper.

#![allow(clippy::upper_case_acronyms)]

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::FromRawHandle;
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Parent, CM_Request_Device_EjectW, CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
    SPDRP_FRIENDLYNAME, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW, SetupDiGetDeviceRegistryPropertyW,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_MORE_DATA, ERROR_WRITE_PROTECT, GENERIC_READ,
    GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetFileAttributesW,
    GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    GetVolumePathNamesForVolumeNameW, INVALID_FILE_ATTRIBUTES,
    IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetThreadErrorMode,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, FSCTL_UNLOCK_VOLUME, GUID_DEVINTERFACE_DISK,
    IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_DISK_IS_WRITABLE, IOCTL_DISK_UPDATE_PROPERTIES,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
    STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
};
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::{
    IsUserAnAdmin, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
    SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::drive::{Bus, Drive, Partition};
use crate::target::{BlockTarget, read_exact_at, write_all_at};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Splits a REG_MULTI_SZ style buffer into strings.
fn multi_sz(buf: &[u16]) -> Vec<String> {
    buf.split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

struct Handle(HANDLE);

// A kernel handle may be used and closed from any thread.
unsafe impl Send for Handle {}

impl Handle {
    /// Open a device for IOCTL queries only (no read/write access, no admin rights needed).
    fn query(path: &str) -> Option<Handle> {
        Self::open(path, 0, 0)
    }

    fn open(path: &str, access: u32, flags: u32) -> Option<Handle> {
        let w = wide(path);
        // SAFETY: valid null-terminated path, null security attributes and template.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                flags,
                null_mut(),
            )
        };
        (h != INVALID_HANDLE_VALUE && !h.is_null()).then_some(Handle(h))
    }

    /// DeviceIoControl with byte buffers. Returns bytes written to `out`.
    fn ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
        let mut returned = 0u32;
        // SAFETY: buffers are valid for the given lengths; synchronous call.
        let ok = unsafe {
            DeviceIoControl(
                self.0,
                code,
                if input.is_empty() {
                    null()
                } else {
                    input.as_ptr() as *const c_void
                },
                input.len() as u32,
                if out.is_empty() {
                    null_mut()
                } else {
                    out.as_mut_ptr() as *mut c_void
                },
                out.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(returned as usize)
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe { CloseHandle(self.0) };
    }
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().expect("4 bytes"))
}

fn i64_at(b: &[u8], off: usize) -> i64 {
    i64::from_le_bytes(b[off..off + 8].try_into().expect("8 bytes"))
}

fn ascii_at(b: &[u8], off: usize) -> String {
    if off == 0 || off >= b.len() {
        return String::new();
    }
    let end = b[off..]
        .iter()
        .position(|&c| c == 0)
        .map_or(b.len(), |p| off + p);
    String::from_utf8_lossy(&b[off..end]).trim().to_string()
}

/// `STORAGE_BUS_TYPE` values from ntddstor.h.
fn bus_from(bus_type: u32) -> Bus {
    match bus_type {
        7 => Bus::Usb,
        12 => Bus::Sd,
        13 => Bus::Mmc,
        3 | 11 => Bus::Sata,
        17 => Bus::Nvme,
        1 | 8 | 9 | 10 => Bus::Scsi,
        14 | 15 => Bus::Virtual,
        _ => Bus::Other,
    }
}

struct DiskQuery {
    number: u32,
    removable: bool,
    bus: Bus,
    vendor_product: String,
    size: u64,
    sector: u32,
    read_only: bool,
}

fn query_disk(h: &Handle) -> Option<DiskQuery> {
    // STORAGE_DEVICE_NUMBER { DeviceType: u32, DeviceNumber: u32, PartitionNumber: u32 }
    let mut num = [0u8; 12];
    h.ioctl(IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], &mut num)
        .ok()?;
    let number = u32_at(&num, 4);

    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    // SAFETY: plain-old-data struct viewed as bytes.
    let qbytes = unsafe {
        std::slice::from_raw_parts(
            &query as *const _ as *const u8,
            size_of::<STORAGE_PROPERTY_QUERY>(),
        )
    };
    let mut desc = vec![0u8; 1024];
    let (removable, bus, vendor_product) =
        match h.ioctl(IOCTL_STORAGE_QUERY_PROPERTY, qbytes, &mut desc) {
            // STORAGE_DEVICE_DESCRIPTOR: Version u32, Size u32, DeviceType u8, DeviceTypeModifier u8,
            // RemovableMedia u8, CommandQueueing u8, VendorIdOffset u32 @12, ProductIdOffset u32 @16,
            // ProductRevisionOffset @20, SerialNumberOffset @24, BusType u32 @28.
            Ok(n) if n >= 32 => {
                let removable = desc[10] != 0;
                let bus = bus_from(u32_at(&desc, 28));
                let vendor = ascii_at(&desc, u32_at(&desc, 12) as usize);
                let product = ascii_at(&desc, u32_at(&desc, 16) as usize);
                let vp = format!("{vendor} {product}").trim().to_string();
                (removable, bus, vp)
            }
            _ => (false, Bus::Other, String::new()),
        };

    // DISK_GEOMETRY_EX: DISK_GEOMETRY (24 bytes; BytesPerSector u32 @20) then DiskSize i64 @24.
    let mut geo = [0u8; 256];
    let (size, sector) = match h.ioctl(IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut geo) {
        Ok(n) if n >= 32 => (i64_at(&geo, 24).max(0) as u64, u32_at(&geo, 20).max(512)),
        // No medium in a card reader.
        _ => (0, 512),
    };
    let read_only = match h.ioctl(IOCTL_DISK_IS_WRITABLE, &[], &mut []) {
        Ok(_) => false,
        Err(e) => e.raw_os_error() == Some(ERROR_WRITE_PROTECT as i32),
    };
    Some(DiskQuery {
        number,
        removable,
        bus,
        vendor_product,
        size,
        sector,
        read_only,
    })
}

struct Volume {
    /// `\\?\Volume{GUID}\`
    guid_path: String,
    /// (disk number, offset, length)
    extents: Vec<(u32, u64, u64)>,
    mounts: Vec<String>,
    label: Option<String>,
    fs: Option<String>,
}

fn volume_extents(guid_path: &str) -> Vec<(u32, u64, u64)> {
    let Some(h) = Handle::query(guid_path.trim_end_matches('\\')) else {
        return vec![];
    };
    let mut size = 1024;
    loop {
        let mut buf = vec![0u8; size];
        match h.ioctl(IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut buf) {
            // VOLUME_DISK_EXTENTS: NumberOfDiskExtents u32, (pad), DISK_EXTENT[] @8, 24 bytes each.
            Ok(n) if n >= 8 => {
                let count = u32_at(&buf, 0) as usize;
                return (0..count)
                    .filter(|i| 8 + (i + 1) * 24 <= n)
                    .map(|i| {
                        let o = 8 + i * 24;
                        (
                            u32_at(&buf, o),
                            i64_at(&buf, o + 8).max(0) as u64,
                            i64_at(&buf, o + 16).max(0) as u64,
                        )
                    })
                    .collect();
            }
            Err(e) if e.raw_os_error() == Some(ERROR_MORE_DATA as i32) && size < 65536 => {
                size *= 4;
            }
            _ => return vec![],
        }
    }
}

fn volume_mounts(guid_path: &str) -> Vec<String> {
    let w = wide(guid_path);
    let mut buf = vec![0u16; 1024];
    let mut len = 0u32;
    // SAFETY: valid buffers.
    let ok = unsafe {
        GetVolumePathNamesForVolumeNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut len)
    };
    if ok == 0 {
        return vec![];
    }
    multi_sz(&buf[..(len as usize).min(buf.len())])
}

fn volume_info(guid_path: &str) -> (Option<String>, Option<String>) {
    let w = wide(guid_path);
    let mut label = vec![0u16; 261];
    let mut fs = vec![0u16; 261];
    // SAFETY: valid buffers; optional out-params are null.
    let ok = unsafe {
        GetVolumeInformationW(
            w.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            null_mut(),
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    if ok == 0 {
        return (None, None);
    }
    let l = from_wide(&label);
    let f = from_wide(&fs);
    ((!l.is_empty()).then_some(l), (!f.is_empty()).then_some(f))
}

fn volumes() -> Vec<Volume> {
    let mut out = Vec::new();
    let mut buf = vec![0u16; 300];
    // SAFETY: buffer valid.
    let find = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        let guid_path = from_wide(&buf);
        let extents = volume_extents(&guid_path);
        let mounts = volume_mounts(&guid_path);
        let (label, fs) = volume_info(&guid_path);
        out.push(Volume {
            guid_path,
            extents,
            mounts,
            label,
            fs,
        });
        buf.fill(0);
        // SAFETY: valid find handle and buffer.
        if unsafe { FindNextVolumeW(find, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: handle from FindFirstVolumeW.
    unsafe { FindVolumeClose(find) };
    out
}

/// `\\?\Volume{...}\` holding `path`.
fn volume_of_path(path: &str) -> Option<String> {
    let w = wide(path);
    let mut root = vec![0u16; 1024];
    // SAFETY: valid buffers.
    if unsafe { GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return None;
    }
    let mut guid = vec![0u16; 100];
    // SAFETY: root is a null-terminated mount point.
    if unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), guid.as_mut_ptr(), guid.len() as u32)
    } == 0
    {
        return None;
    }
    Some(from_wide(&guid))
}

fn windows_dir() -> Option<String> {
    let mut buf = vec![0u16; 300];
    // SAFETY: valid buffer.
    let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
    (n > 0).then(|| from_wide(&buf))
}

fn file_exists(path: &str) -> bool {
    let w = wide(path);
    // SAFETY: valid path.
    unsafe { GetFileAttributesW(w.as_ptr()) != INVALID_FILE_ATTRIBUTES }
}

/// Suppress "There is no disk in the drive" system dialogs while we probe card readers.
struct QuietErrors(u32);

impl QuietErrors {
    fn new() -> Self {
        let mut old = 0u32;
        // SAFETY: valid out pointer.
        unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX, &mut old) };
        Self(old)
    }
}

impl Drop for QuietErrors {
    fn drop(&mut self) {
        // SAFETY: restoring the previous mode.
        unsafe { SetThreadErrorMode(self.0, null_mut()) };
    }
}

struct DiskDevice {
    path: String,
    devinst: u32,
    friendly: Option<String>,
}

/// All present disk interfaces from SetupAPI.
fn disk_devices() -> Vec<DiskDevice> {
    let mut out = Vec::new();
    // SAFETY: SetupAPI calls with properly sized structures; the info set is destroyed below.
    unsafe {
        let set = SetupDiGetClassDevsW(
            &GUID_DEVINTERFACE_DISK,
            null(),
            null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set == -1 || set == 0 {
            return out;
        }
        for index in 0..256u32 {
            let mut ifd: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
            ifd.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
            if SetupDiEnumDeviceInterfaces(set, null(), &GUID_DEVINTERFACE_DISK, index, &mut ifd)
                == 0
            {
                break;
            }
            let mut need = 0u32;
            SetupDiGetDeviceInterfaceDetailW(set, &ifd, null_mut(), 0, &mut need, null_mut());
            if need == 0 {
                continue;
            }
            // u64 storage keeps the detail struct aligned.
            let mut store = vec![0u64; (need as usize).div_ceil(8) + 1];
            let detail = store.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            let mut devinfo: SP_DEVINFO_DATA = std::mem::zeroed();
            devinfo.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set, &ifd, detail, need, null_mut(), &mut devinfo)
                == 0
            {
                continue;
            }
            let path_ptr = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let max = (need as usize - 4) / 2;
            let slice = std::slice::from_raw_parts(path_ptr, max);
            let path = from_wide(slice);

            let mut name = vec![0u8; 512];
            let mut regtype = 0u32;
            let friendly = if SetupDiGetDeviceRegistryPropertyW(
                set,
                &devinfo,
                SPDRP_FRIENDLYNAME,
                &mut regtype,
                name.as_mut_ptr(),
                name.len() as u32,
                null_mut(),
            ) != 0
            {
                let w: Vec<u16> = name
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                let s = from_wide(&w);
                (!s.is_empty()).then_some(s)
            } else {
                None
            };
            out.push(DiskDevice {
                path,
                devinst: devinfo.DevInst,
                friendly,
            });
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    out
}

/// "SanDisk Ultra USB Device" -> "SanDisk Ultra".
fn clean_name(s: &str) -> String {
    let t = s.trim();
    let t = t
        .strip_suffix(" USB Device")
        .or_else(|| t.strip_suffix(" SCSI Disk Device"))
        .or_else(|| t.strip_suffix(" SD Memory Card"))
        .unwrap_or(t);
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn list_drives() -> Result<Vec<Drive>, String> {
    let _quiet = QuietErrors::new();
    let vols = volumes();

    // Disks that must never be written, with the reason.
    let mut system: Vec<(u32, String)> = Vec::new();
    let mut mark = |path: Option<String>, why: &dyn Fn(&str) -> String| {
        if let Some(g) = path
            && let Some(v) = vols.iter().find(|v| v.guid_path.eq_ignore_ascii_case(&g))
        {
            let letter = v.mounts.first().cloned().unwrap_or_default();
            for (disk, _, _) in &v.extents {
                system.push((*disk, why(letter.trim_end_matches('\\'))));
            }
        }
    };
    if let Some(win) = windows_dir() {
        mark(volume_of_path(&win), &|l| {
            format!("contains the running Windows ({l})")
        });
    }
    if let Ok(exe) = std::env::current_exe() {
        mark(volume_of_path(&exe.to_string_lossy()), &|l| {
            format!("kiln is running from this drive ({l})")
        });
    }
    for v in &vols {
        for m in &v.mounts {
            let has_swap = ["pagefile.sys", "swapfile.sys", "hiberfil.sys"]
                .iter()
                .any(|f| file_exists(&format!("{m}{f}")));
            if has_swap {
                for (disk, _, _) in &v.extents {
                    system.push((
                        *disk,
                        format!("holds the Windows page file ({})", m.trim_end_matches('\\')),
                    ));
                }
            }
        }
    }

    let mut drives = Vec::new();
    for dev in disk_devices() {
        let Some(h) = Handle::query(&dev.path) else {
            continue;
        };
        let Some(q) = query_disk(&h) else {
            continue;
        };
        let partitions = vols
            .iter()
            .filter_map(|v| {
                let ext = v.extents.iter().find(|e| e.0 == q.number)?;
                Some(Partition {
                    label: v.label.clone(),
                    mounts: v.mounts.clone(),
                    fs: v.fs.clone(),
                    size: ext.2,
                })
            })
            .collect();
        let name = dev
            .friendly
            .as_deref()
            .map(clean_name)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| q.vendor_product.clone());
        drives.push(Drive {
            id: format!(r"\\.\PhysicalDrive{}", q.number),
            name,
            size: q.size,
            bus: q.bus,
            removable: q.removable,
            system: system
                .iter()
                .find(|(d, _)| *d == q.number)
                .map(|(_, w)| w.clone()),
            read_only: q.read_only,
            sector_size: q.sector,
            partitions,
        });
    }
    drives.sort_by_key(|d| disk_number(&d.id).unwrap_or(u32::MAX));
    Ok(drives)
}

/// `\\.\PhysicalDrive7` -> 7. Strict: nothing else is accepted as a write target.
pub fn disk_number(id: &str) -> Option<u32> {
    let rest = id.strip_prefix(r"\\.\PhysicalDrive")?;
    if rest.is_empty() || rest.len() > 3 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// An open physical disk with its volumes locked and dismounted.
pub struct DiskTarget {
    id: String,
    file: File,
    capacity: u64,
    sector: u32,
    locked: Vec<Handle>,
}

pub fn open_target(id: &str, expected_size: u64) -> Result<Box<dyn BlockTarget>, String> {
    let number = disk_number(id).ok_or_else(|| format!("not a physical drive path: {id}"))?;
    let _quiet = QuietErrors::new();

    // 1. Lock and dismount every volume on the disk, so Windows releases it and does not
    //    write to it behind our back. Locks are held until `finish`.
    let mut locked = Vec::new();
    for v in volumes() {
        if !v.extents.iter().any(|e| e.0 == number) {
            continue;
        }
        let name = v
            .mounts
            .first()
            .map(|m| m.trim_end_matches('\\').to_string())
            .unwrap_or_else(|| "a volume".into());
        let h = Handle::open(
            v.guid_path.trim_end_matches('\\'),
            GENERIC_READ | GENERIC_WRITE,
            0,
        )
        .ok_or_else(|| {
            format!(
                "cannot open {name} on the drive: {}",
                io::Error::last_os_error()
            )
        })?;
        let mut ok = false;
        for _ in 0..20 {
            if h.ioctl(FSCTL_LOCK_VOLUME, &[], &mut []).is_ok() {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        if !ok {
            return Err(format!(
                "{name} is in use by another program (Explorer window, antivirus, an open file). Close it and try again."
            ));
        }
        h.ioctl(FSCTL_DISMOUNT_VOLUME, &[], &mut [])
            .map_err(|e| format!("cannot dismount {name}: {e}"))?;
        locked.push(h);
    }

    // 2. Open the disk for unbuffered, write-through I/O.
    let h = Handle::open(
        id,
        GENERIC_READ | GENERIC_WRITE,
        FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH,
    )
    .ok_or_else(|| {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(5) {
            "access denied: writing a drive needs administrator rights".to_string()
        } else {
            format!("cannot open {id}: {e}")
        }
    })?;
    let q = query_disk(&h).ok_or_else(|| format!("cannot query {id}"))?;
    if q.number != number {
        return Err("the drive number changed while opening it".into());
    }
    if q.size != expected_size {
        return Err(format!(
            "the drive changed since it was selected (size {} instead of {expected_size}); select it again",
            q.size
        ));
    }
    if q.read_only {
        return Err("the drive is write-protected".into());
    }
    let capacity = q.size / q.sector as u64 * q.sector as u64;
    let raw = h.0;
    std::mem::forget(h);
    // SAFETY: we transfer ownership of the handle to File.
    let file = unsafe { File::from_raw_handle(raw as _) };
    Ok(Box::new(DiskTarget {
        id: id.to_string(),
        file,
        capacity,
        sector: q.sector,
        locked,
    }))
}

impl BlockTarget for DiskTarget {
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
        self.file.sync_all()
    }
    fn finish(&mut self) -> io::Result<()> {
        let r = self.file.sync_all();
        // Make Windows re-read the new partition table, then release the old volumes.
        let raw = std::os::windows::io::AsRawHandle::as_raw_handle(&self.file) as HANDLE;
        let tmp = Handle(raw);
        let _ = tmp.ioctl(IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []);
        std::mem::forget(tmp);
        for h in self.locked.drain(..) {
            let _ = h.ioctl(FSCTL_UNLOCK_VOLUME, &[], &mut []);
        }
        r
    }
}

pub fn is_elevated() -> bool {
    // SAFETY: no arguments.
    unsafe { IsUserAnAdmin() != 0 }
}

/// Safely remove the USB device holding the disk (like "Eject" in Explorer).
pub fn eject(id: &str) -> Result<(), String> {
    let number = disk_number(id).ok_or_else(|| format!("not a physical drive path: {id}"))?;
    let _quiet = QuietErrors::new();
    let dev = disk_devices()
        .into_iter()
        .find(|d| {
            Handle::query(&d.path)
                .and_then(|h| query_disk(&h))
                .is_some_and(|q| q.number == number)
        })
        .ok_or_else(|| "the drive is no longer connected".to_string())?;
    let mut parent = 0u32;
    // SAFETY: valid out pointer.
    let target = if unsafe { CM_Get_Parent(&mut parent, dev.devinst, 0) } == CR_SUCCESS {
        parent
    } else {
        dev.devinst
    };
    let mut veto_type = 0i32;
    let mut veto = vec![0u16; 260];
    // SAFETY: valid buffers. Passing a veto buffer suppresses Windows' own dialog.
    let r = unsafe {
        CM_Request_Device_EjectW(
            target,
            &mut veto_type,
            veto.as_mut_ptr(),
            veto.len() as u32,
            0,
        )
    };
    if r == CR_SUCCESS && veto_type == 0 {
        Ok(())
    } else {
        let who = from_wide(&veto);
        Err(if who.is_empty() {
            "Windows refused to eject the drive; it is still in use".to_string()
        } else {
            format!("Windows refused to eject the drive: in use by {who}")
        })
    }
}

/// Quote one argument for `CommandLineToArgvW` (the rules the Rust runtime parses with).
pub fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// A helper process started through `ShellExecuteEx`.
pub struct ElevatedChild(HANDLE);

// The process handle can be waited on from any thread.
unsafe impl Send for ElevatedChild {}

impl ElevatedChild {
    pub fn try_wait(&self) -> Option<i32> {
        // SAFETY: valid process handle.
        unsafe {
            if WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 {
                let mut code = 0u32;
                GetExitCodeProcess(self.0, &mut code);
                Some(code as i32)
            } else {
                None
            }
        }
    }
}

impl Drop for ElevatedChild {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe { CloseHandle(self.0) };
    }
}

/// Start `exe args` with the "runas" verb (UAC prompt), hidden.
pub fn spawn_elevated(exe: &str, args: &[String]) -> Result<ElevatedChild, String> {
    let params = args
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let verb = wide("runas");
    let file = wide(exe);
    let params = wide(&params);
    // SAFETY: zeroed struct is the documented initial state; strings outlive the call.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_HIDE;
        if ShellExecuteExW(&mut info) == 0 {
            let err = GetLastError();
            return Err(if err == ERROR_CANCELLED {
                "administrator permission was declined".to_string()
            } else {
                format!(
                    "could not start the elevated writer: {}",
                    io::Error::from_raw_os_error(err as i32)
                )
            });
        }
        if info.hProcess.is_null() {
            return Err("the elevated writer did not start".into());
        }
        Ok(ElevatedChild(info.hProcess))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_numbers() {
        assert_eq!(disk_number(r"\\.\PhysicalDrive0"), Some(0));
        assert_eq!(disk_number(r"\\.\PhysicalDrive12"), Some(12));
        assert_eq!(disk_number(r"\\.\PhysicalDrive"), None);
        assert_eq!(disk_number(r"\\.\PhysicalDrive1 "), None);
        assert_eq!(disk_number(r"\\.\C:"), None);
        assert_eq!(disk_number(r"C:\file.img"), None);
    }

    #[test]
    fn names() {
        assert_eq!(clean_name("SanDisk Ultra USB Device"), "SanDisk Ultra");
        assert_eq!(
            clean_name("  Generic  STORAGE DEVICE "),
            "Generic STORAGE DEVICE"
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_arg("simple"), "simple");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg(r"C:\My Images\a.iso"), r#""C:\My Images\a.iso""#);
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote_arg(r"\\.\PhysicalDrive2"), r"\\.\PhysicalDrive2");
    }

    #[test]
    fn multi_strings() {
        let w: Vec<u16> = "E:\\\0F:\\mnt\\\0\0".encode_utf16().collect();
        assert_eq!(multi_sz(&w), vec!["E:\\", "F:\\mnt\\"]);
    }

    /// Read-only: lists the real drives of this machine (no admin rights, nothing written).
    #[test]
    fn lists_real_drives_without_admin() {
        let drives = list_drives().expect("list");
        assert!(!drives.is_empty(), "at least the system disk");
        let sys: Vec<_> = drives.iter().filter(|d| d.system.is_some()).collect();
        assert!(!sys.is_empty(), "the Windows disk is marked as system");
        for d in &sys {
            assert!(!d.is_default_visible());
            assert!(d.blocked(true, None).is_some());
        }
    }
}
