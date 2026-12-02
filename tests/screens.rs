//! Headless UI tests with egui_kittest (wgpu, no window). They drive the real `App` with a
//! fixed drive list, so nothing here lists or touches the machine's drives.
//!
//! `KILN_WRITE_SCREENS=1 cargo test --test screens` also writes `docs/screens/*.png`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use kiln::app::App;
use kiln::bootcheck::{BootInfo, BootKind};
use kiln::drive::{Bus, Drive, Partition};
use kiln::engine::{FlashError, Phase, Progress, Report};
use kiln::source::{Format, SourceInfo};

const SIZE: [f32; 2] = [1000.0, 620.0];

/// GPU-backed harnesses run one at a time (parallel wgpu devices are flaky on Windows).
static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn gpu_lock() -> std::sync::MutexGuard<'static, ()> {
    GPU.lock().unwrap_or_else(|e| e.into_inner())
}

fn drives() -> Vec<Drive> {
    vec![
        Drive {
            id: r"\\.\PhysicalDrive0".into(),
            name: "Samsung SSD 980 PRO".into(),
            size: 1_000_204_886_016,
            bus: Bus::Nvme,
            removable: false,
            system: Some("contains the running Windows (C:)".into()),
            read_only: false,
            sector_size: 512,
            partitions: vec![],
        },
        Drive {
            id: r"\\.\PhysicalDrive2".into(),
            name: "SanDisk Ultra".into(),
            size: 32_015_679_488,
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
        },
        Drive {
            id: r"\\.\PhysicalDrive3".into(),
            name: "Generic SD/MMC".into(),
            size: 63_864_569_856,
            bus: Bus::Sd,
            removable: true,
            system: None,
            read_only: false,
            sector_size: 512,
            partitions: vec![
                Partition {
                    label: Some("bootfs".into()),
                    mounts: vec![r"F:\".into()],
                    fs: Some("FAT32".into()),
                    size: 536_870_912,
                },
                Partition {
                    label: None,
                    mounts: vec![],
                    fs: None,
                    size: 63_000_000_000,
                },
            ],
        },
        Drive {
            id: r"\\.\PhysicalDrive4".into(),
            name: "Kingston DataTraveler".into(),
            size: 4_009_754_624,
            bus: Bus::Usb,
            removable: true,
            system: None,
            read_only: false,
            sector_size: 512,
            partitions: vec![Partition {
                label: Some("KINGSTON".into()),
                mounts: vec![r"G:\".into()],
                fs: Some("FAT32".into()),
                size: 4_000_000_000,
            }],
        },
    ]
}

fn ubuntu() -> (SourceInfo, BootInfo) {
    (
        SourceInfo {
            location: r"C:\Users\me\Downloads\ubuntu-24.04.1-desktop-amd64.iso".into(),
            name: "ubuntu-24.04.1-desktop-amd64.iso".into(),
            format: Format::Raw,
            raw_size: Some(6_203_355_136),
            image_size: Some(6_203_355_136),
            inner_name: None,
        },
        BootInfo {
            kind: BootKind::HybridIso,
            mbr: true,
            gpt: true,
            iso9660: true,
            udf: false,
            el_torito: true,
            volume_id: Some("Ubuntu 24.04.1 LTS amd64".into()),
        },
    )
}

fn harness<'a>() -> Harness<'a, Option<App>> {
    Harness::builder()
        .with_size(SIZE)
        .with_accessibility_check(false)
        .build_ui_state(
            |ui, app: &mut Option<App>| {
                if let Some(a) = app {
                    a.frame(ui);
                }
            },
            None,
        )
}

/// Any accessibility node whose label contains `text`.
fn has(h: &Harness<'_, Option<App>>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

fn out_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs")
        .join("screens")
}

fn render(h: &mut Harness<'_, Option<App>>, name: &str) -> image::RgbaImage {
    let mut img = None;
    for attempt in 0..6 {
        match h.render() {
            Ok(i) => {
                img = Some(i);
                break;
            }
            Err(e) => {
                eprintln!("render attempt {attempt} failed: {e}");
                std::thread::sleep(Duration::from_millis(500));
                h.step();
            }
        }
    }
    let mut img = img.expect("render failed repeatedly");
    let (w, hh) = img.dimensions();
    if w > 16 && hh > 16 {
        img = image::imageops::crop_imm(&img, 8, 8, w - 16, hh - 16).to_image();
    }
    let mut seen = std::collections::HashSet::new();
    for p in img.pixels().step_by(97) {
        seen.insert(p.0);
    }
    assert!(
        seen.len() > 20,
        "{name}: frame looks blank ({} colors)",
        seen.len()
    );
    if std::env::var_os("KILN_WRITE_SCREENS").is_some() {
        std::fs::create_dir_all(out_dir()).ok();
        let p = out_dir().join(name);
        img.save(&p).expect("save png");
        println!("wrote {}", p.display());
    }
    img
}

#[test]
fn select_screen() {
    let _g = gpu_lock();
    let mut h = harness();
    let mut app = App::with_drives(&h.ctx, drives());
    let (info, boot) = ubuntu();
    app.set_image(info, boot);
    app.set_image_hash(
        "c2e6f4dc37ac944e2ed507f87c6188dd4d0eb6c4e1a2e0f8a7ad9e1e7d5b9b0f",
        "c2e6f4dc37ac944e2ed507f87c6188dd4d0eb6c4e1a2e0f8a7ad9e1e7d5b9b0f",
    );
    app.select_drive(r"\\.\PhysicalDrive2");
    *h.state_mut() = Some(app);
    h.run_steps(4);
    // The system disk is not listed by default; the USB stick and SD card are.
    assert!(has(&h, "SanDisk Ultra"));
    assert!(!has(&h, "Samsung SSD"));
    // The 4 GB stick is too small for the 6.2 GB image.
    assert!(has(&h, "Too small"));
    assert!(has(&h, "Checksum matches"));
    render(&mut h, "select.png");
}

#[test]
fn show_all_lists_the_system_drive_locked() {
    let _g = gpu_lock();
    let mut h = harness();
    let mut app = App::with_drives(&h.ctx, drives());
    app.set_show_all(true);
    *h.state_mut() = Some(app);
    h.run_steps(3);
    assert!(has(&h, "Samsung SSD"));
    assert!(has(&h, "System drive"));
}

#[test]
fn show_all_asks_first() {
    let _g = gpu_lock();
    let mut h = harness();
    let mut app = App::with_drives(&h.ctx, drives());
    app.open_show_all_confirm();
    *h.state_mut() = Some(app);
    h.run_steps(3);
    assert!(has(&h, "Show all drives?"));
    render(&mut h, "show-all.png");
}

#[test]
fn windows_iso_warning() {
    let _g = gpu_lock();
    let mut h = harness();
    let mut app = App::with_drives(&h.ctx, drives());
    let (mut info, mut boot) = ubuntu();
    info.name = "Win11_24H2_English_x64.iso".into();
    boot.kind = BootKind::WindowsIso;
    boot.mbr = false;
    boot.gpt = false;
    app.set_image(info, boot);
    app.select_drive(r"\\.\PhysicalDrive3");
    *h.state_mut() = Some(app);
    h.run_steps(3);
    assert!(has(&h, "Windows installation ISO"));
    assert!(has(&h, "Confirm the boot warning"));
}

#[test]
fn confirm_dialog() {
    let _g = gpu_lock();
    let mut h = harness();
    let mut app = App::with_drives(&h.ctx, drives());
    let (info, boot) = ubuntu();
    app.set_image(info, boot);
    app.select_drive(r"\\.\PhysicalDrive2");
    app.open_confirm();
    *h.state_mut() = Some(app);
    h.run_steps(3);
    assert!(has(&h, "Erase SanDisk Ultra"));
    render(&mut h, "confirm.png");
}

#[test]
fn writing_screen() {
    let _g = gpu_lock();
    let mut h = harness();
    let mut app = App::with_drives(&h.ctx, drives());
    app.show_progress(
        "ubuntu-24.04.1-desktop-amd64.iso",
        drives()[1].clone(),
        Progress {
            phase: Phase::Writing,
            done: 3_871_000_000,
            total: Some(6_203_355_136),
            fraction: Some(0.624),
            bytes_per_sec: 38_400_000.0,
            eta_secs: Some(61.0),
        },
        // 3.87 GB at 38.4 MB/s: the write has been running for about 1 min 41 s.
        Duration::from_secs(101),
    );
    *h.state_mut() = Some(app);
    h.run_steps(3);
    assert_eq!(h.state().as_ref().unwrap().screen_name(), "flashing");
    assert!(has(&h, "62.4 %"));
    assert!(has(&h, "1 min 41 s"));
    render(&mut h, "writing.png");
}

#[test]
fn done_screen() {
    let _g = gpu_lock();
    let mut h = harness();
    let mut app = App::with_drives(&h.ctx, drives());
    app.show_result(
        "ubuntu-24.04.1-desktop-amd64.iso",
        drives()[1].clone(),
        Ok(Report {
            image_bytes: 6_203_355_136,
            sha256: "4bb3e6d5c3e1a6e7c1f4e3b2a9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e1d0".into(),
            verified: Some(true),
            write_ms: 161_000,
            verify_ms: 52_000,
        }),
    );
    *h.state_mut() = Some(app);
    h.run_steps(3);
    assert!(has(&h, "Flash complete"));
    render(&mut h, "done.png");
}

#[test]
fn failure_screen_explains_drive_state() {
    let _g = gpu_lock();
    let mut h = harness();
    let mut app = App::with_drives(&h.ctx, drives());
    app.show_result(
        "raspios.img.xz",
        drives()[2].clone(),
        Err(FlashError::Cancelled {
            phase: Phase::Writing,
            written: 1_000_000_000,
        }),
    );
    *h.state_mut() = Some(app);
    h.run_steps(3);
    assert!(has(&h, "Cancelled"));
    assert!(has(&h, "partly written"));
}
