//! The window: pick an image, pick a drive, flash. Immediate-mode egui; every slow thing
//! (drive listing, image probing, hashing, writing, eject) runs on a background thread and
//! reports through a channel, so the UI never blocks.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Align, Color32, CornerRadius, Layout, Margin, RichText, Sense, Stroke, vec2};

use crate::bootcheck::{self, BootInfo};
use crate::drive::{Blocked, Drive};
use crate::engine::{FlashError, Phase, Progress, Report};
use crate::job::{Job, JobEvent, Launch, Request};
use crate::source::{self, SourceInfo};
use crate::util::{format_bytes, format_duration, format_rate, parse_sha256};

pub mod theme {
    use egui::Color32;
    pub const BG: Color32 = Color32::from_rgb(18, 17, 16);
    pub const BAR: Color32 = Color32::from_rgb(23, 22, 21);
    pub const CARD: Color32 = Color32::from_rgb(30, 29, 27);
    pub const ROW: Color32 = Color32::from_rgb(38, 36, 34);
    pub const ROW_HOVER: Color32 = Color32::from_rgb(46, 44, 41);
    pub const BORDER: Color32 = Color32::from_rgb(52, 49, 46);
    pub const TEXT: Color32 = Color32::from_rgb(234, 230, 225);
    pub const MUTED: Color32 = Color32::from_rgb(146, 140, 133);
    pub const ACCENT: Color32 = Color32::from_rgb(255, 122, 51);
    pub const OK: Color32 = Color32::from_rgb(76, 195, 138);
    pub const WARN: Color32 = Color32::from_rgb(242, 179, 61);
    pub const DANGER: Color32 = Color32::from_rgb(229, 72, 77);
    pub const VERIFY: Color32 = Color32::from_rgb(63, 184, 201);

    pub fn apply(ctx: &egui::Context) {
        ctx.set_theme(egui::Theme::Dark);
        ctx.all_styles_mut(|style| {
            let v = &mut style.visuals;
            v.panel_fill = BG;
            v.window_fill = BAR;
            v.window_stroke = egui::Stroke::new(1.0, BORDER);
            v.extreme_bg_color = Color32::from_rgb(12, 12, 11);
            v.override_text_color = Some(TEXT);
            v.hyperlink_color = ACCENT;
            v.selection.bg_fill = ACCENT.linear_multiply(0.35);
            v.widgets.hovered.bg_stroke.color = ACCENT.linear_multiply(0.6);
            v.widgets.inactive.corner_radius = egui::CornerRadius::same(6);
            v.widgets.hovered.corner_radius = egui::CornerRadius::same(6);
            v.widgets.active.corner_radius = egui::CornerRadius::same(6);
            style.text_styles.insert(
                egui::TextStyle::Body,
                egui::FontId::new(14.0, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Small,
                egui::FontId::new(12.0, egui::FontFamily::Proportional),
            );
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
            style.spacing.button_padding = egui::vec2(12.0, 6.0);
        });
    }
}

use theme::*;

/// Where the drive list comes from.
enum DriveSource {
    /// Background thread polling the OS.
    Live {
        shared: Arc<Mutex<DriveSnapshot>>,
        stop: Arc<AtomicBool>,
    },
    /// Fixed list (tests, screenshots).
    Fixed(Vec<Drive>),
}

#[derive(Default, Clone)]
struct DriveSnapshot {
    drives: Vec<Drive>,
    error: Option<String>,
    loaded: bool,
}

impl Drop for DriveSource {
    fn drop(&mut self) {
        if let DriveSource::Live { stop, .. } = self {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

fn start_drive_watcher(ctx: egui::Context) -> DriveSource {
    let shared = Arc::new(Mutex::new(DriveSnapshot::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let (s, st) = (shared.clone(), stop.clone());
    std::thread::Builder::new()
        .name("kiln-drives".into())
        .spawn(move || {
            while !st.load(Ordering::Relaxed) {
                let result = crate::platform::list_drives();
                let changed = {
                    let mut snap = s.lock().unwrap_or_else(|e| e.into_inner());
                    let new = match result {
                        Ok(d) => DriveSnapshot {
                            drives: d,
                            error: None,
                            loaded: true,
                        },
                        Err(e) => DriveSnapshot {
                            drives: snap.drives.clone(),
                            error: Some(e),
                            loaded: true,
                        },
                    };
                    let changed =
                        !snap.loaded || snap.drives != new.drives || snap.error != new.error;
                    *snap = new;
                    changed
                };
                if changed {
                    ctx.request_repaint();
                }
                // Poll every 1.5 s: drives appear and disappear within that time.
                for _ in 0..15 {
                    if st.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        })
        .expect("spawn drive thread");
    DriveSource::Live { shared, stop }
}

enum HashState {
    Idle,
    Running {
        done: Arc<AtomicU64>,
        total: u64,
        cancel: Arc<AtomicBool>,
        rx: Receiver<Result<Option<String>, String>>,
    },
    Done(String),
    Failed(String),
}

pub struct ImageState {
    pub info: SourceInfo,
    pub boot: BootInfo,
    hash: HashState,
    expected: String,
    boot_ack: bool,
}

struct FlashState {
    job: Option<Job>,
    image_name: String,
    drive: Drive,
    progress: Option<Progress>,
    status: String,
    started: Instant,
    cancel_requested: bool,
    confirm_cancel: bool,
}

enum EjectState {
    Idle,
    Running(Receiver<Result<(), String>>),
    Done,
    Failed(String),
}

struct Outcome {
    image_name: String,
    drive: Drive,
    result: Result<Report, FlashError>,
    eject: EjectState,
}

enum Screen {
    Select,
    Flashing(Box<FlashState>),
    Done(Box<Outcome>),
}

enum Dialog {
    None,
    ConfirmFlash,
    ConfirmShowAll,
}

type ProbeResult = Result<(SourceInfo, BootInfo), String>;

pub struct App {
    drives: DriveSource,
    pub image: Option<ImageState>,
    probing: Option<(String, Receiver<ProbeResult>)>,
    image_error: Option<String>,
    picker: Option<Receiver<Option<PathBuf>>>,
    url: String,
    url_open: bool,
    selected: Option<String>,
    show_all: bool,
    verify: bool,
    dialog: Dialog,
    screen: Screen,
    icon: Option<egui::TextureHandle>,
}

impl App {
    /// The real app: watches the system's drives.
    pub fn new(ctx: &egui::Context) -> Self {
        theme::apply(ctx);
        Self::build(start_drive_watcher(ctx.clone()))
    }

    /// With a fixed drive list (tests and screenshots); nothing touches the system.
    pub fn with_drives(ctx: &egui::Context, drives: Vec<Drive>) -> Self {
        theme::apply(ctx);
        Self::build(DriveSource::Fixed(drives))
    }

    fn build(drives: DriveSource) -> Self {
        Self {
            drives,
            image: None,
            probing: None,
            image_error: None,
            picker: None,
            url: String::new(),
            url_open: false,
            selected: None,
            show_all: false,
            verify: true,
            dialog: Dialog::None,
            screen: Screen::Select,
            icon: None,
        }
    }

    // ---- test / screenshot seams -------------------------------------------------------

    pub fn set_image(&mut self, info: SourceInfo, boot: BootInfo) {
        self.image = Some(ImageState {
            info,
            boot,
            hash: HashState::Idle,
            expected: String::new(),
            boot_ack: false,
        });
        self.image_error = None;
    }

    pub fn set_image_hash(&mut self, sha256: &str, expected: &str) {
        if let Some(img) = &mut self.image {
            img.hash = HashState::Done(sha256.to_string());
            img.expected = expected.to_string();
        }
    }

    pub fn select_drive(&mut self, id: &str) {
        self.selected = Some(id.to_string());
    }

    pub fn set_show_all(&mut self, on: bool) {
        self.show_all = on;
    }

    pub fn open_confirm(&mut self) {
        self.dialog = Dialog::ConfirmFlash;
    }

    pub fn open_show_all_confirm(&mut self) {
        self.dialog = Dialog::ConfirmShowAll;
    }

    /// Shows the write screen in a given state without a running job (tests, screenshots).
    /// `elapsed` is how long the write is pretended to have been running.
    pub fn show_progress(
        &mut self,
        image_name: &str,
        drive: Drive,
        progress: Progress,
        elapsed: Duration,
    ) {
        let started = Instant::now()
            .checked_sub(elapsed)
            .unwrap_or_else(Instant::now);
        self.screen = Screen::Flashing(Box::new(FlashState {
            job: None,
            image_name: image_name.to_string(),
            drive,
            progress: Some(progress),
            status: String::new(),
            started,
            cancel_requested: false,
            confirm_cancel: false,
        }));
    }

    pub fn show_result(
        &mut self,
        image_name: &str,
        drive: Drive,
        result: Result<Report, FlashError>,
    ) {
        self.screen = Screen::Done(Box::new(Outcome {
            image_name: image_name.to_string(),
            drive,
            result,
            eject: EjectState::Idle,
        }));
    }

    /// Which screen is up: "select", "flashing" or "done".
    pub fn screen_name(&self) -> &'static str {
        match self.screen {
            Screen::Select => "select",
            Screen::Flashing(_) => "flashing",
            Screen::Done(_) => "done",
        }
    }

    // ---- state ----------------------------------------------------------------------

    fn drive_list(&self) -> (Vec<Drive>, Option<String>, bool) {
        match &self.drives {
            DriveSource::Fixed(d) => (d.clone(), None, true),
            DriveSource::Live { shared, .. } => {
                let s = shared.lock().unwrap_or_else(|e| e.into_inner());
                (s.drives.clone(), s.error.clone(), s.loaded)
            }
        }
    }

    fn image_size(&self) -> Option<u64> {
        self.image.as_ref().and_then(|i| i.info.image_size)
    }

    fn selected_drive(&self, drives: &[Drive]) -> Option<Drive> {
        let id = self.selected.as_ref()?;
        drives
            .iter()
            .find(|d| &d.id == id)
            .filter(|d| d.blocked(self.show_all, self.image_size()).is_none())
            .cloned()
    }

    fn load_image(&mut self, location: String, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let loc = location.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let r = source::probe(&loc)
                .map_err(|e| e.to_string())
                .and_then(|info| {
                    let head =
                        source::read_head(&loc, bootcheck::HEAD_LEN).map_err(|e| e.to_string())?;
                    Ok((info, bootcheck::inspect(&head)))
                });
            let _ = tx.send(r);
            ctx.request_repaint();
        });
        self.probing = Some((location, rx));
        self.image_error = None;
    }

    fn pump(&mut self, ctx: &egui::Context) {
        if let Some((_, rx)) = &self.probing
            && let Ok(r) = rx.try_recv()
        {
            self.probing = None;
            match r {
                Ok((info, boot)) => self.set_image(info, boot),
                Err(e) => self.image_error = Some(e),
            }
        }
        if let Some(rx) = &self.picker
            && let Ok(r) = rx.try_recv()
        {
            self.picker = None;
            if let Some(p) = r {
                self.load_image(p.to_string_lossy().into_owned(), ctx);
            }
        }
        if let Some(img) = &mut self.image
            && let HashState::Running { rx, .. } = &img.hash
            && let Ok(r) = rx.try_recv()
        {
            img.hash = match r {
                Ok(Some(h)) => HashState::Done(h),
                Ok(None) => HashState::Idle,
                Err(e) => HashState::Failed(e),
            };
        }
        // Dropped files.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if let Some(p) = dropped.into_iter().next()
            && matches!(self.screen, Screen::Select)
        {
            self.load_image(p.to_string_lossy().into_owned(), ctx);
        }

        let mut finished = None;
        if let Screen::Flashing(f) = &mut self.screen
            && let Some(job) = &f.job
        {
            while let Some(ev) = job.try_recv() {
                match ev {
                    JobEvent::Status(s) => f.status = s,
                    JobEvent::Progress(p) => {
                        f.status.clear();
                        f.progress = Some(p);
                    }
                    JobEvent::Finished(r) => {
                        finished = Some(r);
                        break;
                    }
                }
            }
        }
        if let Some(result) = finished
            && let Screen::Flashing(f) = std::mem::replace(&mut self.screen, Screen::Select)
        {
            self.screen = Screen::Done(Box::new(Outcome {
                image_name: f.image_name,
                drive: f.drive,
                result,
                eject: EjectState::Idle,
            }));
        }
        if let Screen::Done(o) = &mut self.screen
            && let EjectState::Running(rx) = &o.eject
            && let Ok(r) = rx.try_recv()
        {
            o.eject = match r {
                Ok(()) => EjectState::Done,
                Err(e) => EjectState::Failed(e),
            };
        }
    }

    fn busy(&self) -> bool {
        self.probing.is_some()
            || self.picker.is_some()
            || matches!(self.screen, Screen::Flashing(_))
            || self
                .image
                .as_ref()
                .is_some_and(|i| matches!(i.hash, HashState::Running { .. }))
            || matches!(&self.screen, Screen::Done(o) if matches!(o.eject, EjectState::Running(_)))
    }

    fn start_flash(&mut self, drive: Drive) {
        let Some(img) = &self.image else { return };
        let req = Request {
            image: img.info.location.clone(),
            drive: drive.id.clone(),
            expect_size: drive.size,
            verify: self.verify,
            allow_hidden: self.show_all,
            target_file: None,
        };
        let job = Job::start(req, Launch::Auto);
        self.screen = Screen::Flashing(Box::new(FlashState {
            job: Some(job),
            image_name: img.info.name.clone(),
            drive,
            progress: None,
            status: "Starting...".into(),
            started: Instant::now(),
            cancel_requested: false,
            confirm_cancel: false,
        }));
    }

    // ---- frame ----------------------------------------------------------------------

    pub fn frame(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.pump(&ctx);
        if self.icon.is_none() {
            let img = egui::ColorImage::from_rgba_unmultiplied([64, 64], &crate::icon::rgba(64));
            self.icon = Some(ctx.load_texture("kiln-icon", img, egui::TextureOptions::LINEAR));
        }
        self.top_bar(ui);
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(Margin::same(18)))
            .show(ui, |ui| match self.screen_name() {
                "flashing" => self.flashing_screen(ui),
                "done" => self.done_screen(ui),
                _ => self.select_screen(ui),
            });
        self.dialogs(ui);
        if self.busy() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("kiln_top")
            .frame(
                egui::Frame::new()
                    .fill(BAR)
                    .inner_margin(Margin::symmetric(16, 10)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some(t) = &self.icon {
                        ui.add(egui::Image::new((t.id(), vec2(26.0, 26.0))));
                    }
                    ui.label(RichText::new("kiln").size(20.0).strong());
                    ui.label(
                        RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                            .small()
                            .color(MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("Write disk images to USB drives and SD cards")
                                .color(MUTED),
                        );
                    });
                });
            });
    }

    // ---- select screen ----------------------------------------------------------------

    fn select_screen(&mut self, ui: &mut egui::Ui) {
        let (drives, drive_error, loaded) = self.drive_list();
        // Forget a selection whose drive was unplugged.
        if let Some(id) = &self.selected
            && loaded
            && !drives.iter().any(|d| &d.id == id)
        {
            self.selected = None;
        }
        let avail = ui.available_size();
        let gap = 14.0;
        let w = ((avail.x - 2.0 * gap) / 3.0).max(200.0);
        let h = avail.y.max(300.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            card(ui, w, h, 1, "Image", |ui| self.image_card(ui));
            card(ui, w, h, 2, "Drive", |ui| {
                self.drive_card(ui, &drives, drive_error.as_deref(), loaded)
            });
            card(ui, w, h, 3, "Flash", |ui| self.flash_card(ui, &drives));
        });
    }

    fn image_card(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if let Some((loc, _)) = &self.probing {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Reading {}...", short_name(loc)));
            });
            return;
        }
        if let Some(err) = &self.image_error {
            notice(ui, DANGER, "Cannot use this image", err);
            ui.add_space(8.0);
        }
        if self.image.is_none() {
            ui.add_space(8.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No image selected").color(MUTED));
                ui.add_space(10.0);
                if big_button(ui, "Select image...", ACCENT, true).clicked() {
                    self.open_picker(&ctx);
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new("or drop a file on this window")
                        .small()
                        .color(MUTED),
                );
            });
            ui.add_space(16.0);
            self.url_row(ui, &ctx);
            ui.add_space(16.0);
            ui.label(
                RichText::new(
                    ".iso .img .raw .bin, compressed .xz .gz .zst .bz2, or a .zip with one image",
                )
                .small()
                .color(MUTED),
            );
            return;
        }
        let mut change = false;
        let mut start_hash = false;
        let mut cancel_hash = false;
        if let Some(img) = &mut self.image {
            ui.label(RichText::new(&img.info.name).size(16.0).strong());
            if let Some(inner) = &img.info.inner_name {
                ui.label(
                    RichText::new(format!("contains {inner}"))
                        .small()
                        .color(MUTED),
                );
            }
            ui.add_space(4.0);
            let mut facts = vec![img.info.format.label().to_string()];
            match (
                img.info.format.is_compressed(),
                img.info.raw_size,
                img.info.image_size,
            ) {
                (true, Some(r), Some(s)) => {
                    facts.push(format!("{} -> {} image", format_bytes(r), format_bytes(s)))
                }
                (true, Some(r), None) => facts.push(format!(
                    "{}, image size known after decompressing",
                    format_bytes(r)
                )),
                (_, _, Some(s)) => facts.push(format_bytes(s)),
                _ => {}
            }
            if img.info.is_url() {
                facts.push("downloaded while writing".into());
            }
            ui.label(RichText::new(facts.join("  ·  ")).color(MUTED));
            ui.add_space(8.0);
            let (color, text) = match img.boot.warning() {
                Some(_) => (WARN, img.boot.summary()),
                None if img.boot.kind == bootcheck::BootKind::Unknown => {
                    (MUTED, img.boot.summary())
                }
                None => (OK, img.boot.summary()),
            };
            chip(ui, text, color);
            if let Some(w) = img.boot.warning() {
                ui.add_space(8.0);
                notice(ui, WARN, "May not boot", w);
                ui.checkbox(&mut img.boot_ack, "I understand, write it anyway");
            }
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(RichText::new("SHA-256 of the file").small().color(MUTED));
            match &img.hash {
                HashState::Idle => {
                    if img.info.is_url() {
                        ui.label(
                            RichText::new("not available for downloads")
                                .small()
                                .color(MUTED),
                        );
                    } else if ui.button("Compute checksum").clicked() {
                        start_hash = true;
                    }
                }
                HashState::Running { done, total, .. } => {
                    let f = if *total > 0 {
                        done.load(Ordering::Relaxed) as f32 / *total as f32
                    } else {
                        0.0
                    };
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::ProgressBar::new(f)
                                .desired_width(ui.available_width() - 70.0)
                                .show_percentage(),
                        );
                        if ui.small_button("Stop").clicked() {
                            cancel_hash = true;
                        }
                    });
                }
                HashState::Done(h) => {
                    ui.add(
                        egui::Label::new(RichText::new(h).monospace().size(11.0))
                            .wrap()
                            .selectable(true),
                    );
                }
                HashState::Failed(e) => {
                    ui.label(RichText::new(e).color(DANGER));
                }
            }
            ui.add_space(4.0);
            ui.add(
                egui::TextEdit::singleline(&mut img.expected)
                    .hint_text("paste the published SHA-256 to compare")
                    .desired_width(f32::INFINITY),
            );
            if !img.expected.trim().is_empty() {
                match (parse_sha256(&img.expected), &img.hash) {
                    (None, _) => {
                        ui.label(
                            RichText::new("not a SHA-256 (64 hex digits)")
                                .small()
                                .color(WARN),
                        );
                    }
                    (Some(want), HashState::Done(have)) => {
                        if &want == have {
                            ui.label(RichText::new("Checksum matches").color(OK));
                        } else {
                            ui.label(RichText::new("Checksum does NOT match: the file is damaged or not the one you expect").color(DANGER));
                        }
                    }
                    (Some(_), HashState::Idle) if !img.info.is_url() => start_hash = true,
                    _ => {}
                }
            }
            ui.add_space(12.0);
            if ui.button("Change image").clicked() {
                change = true;
            }
        }
        if cancel_hash
            && let Some(img) = &mut self.image
            && let HashState::Running { cancel, .. } = &img.hash
        {
            cancel.store(true, Ordering::Relaxed);
        }
        if start_hash {
            self.start_hash(&ctx);
        }
        if change {
            self.image = None;
            self.open_picker(&ctx);
        }
    }

    fn url_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !self.url_open {
            if ui.link("Write from a URL instead").clicked() {
                self.url_open = true;
            }
            return;
        }
        ui.label(RichText::new("Image URL (https)").small().color(MUTED));
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.url)
                    .hint_text("https://.../image.img.xz")
                    .desired_width(ui.available_width() - 60.0),
            );
            let ok = source::is_url(&self.url);
            let go = ui.add_enabled(ok, egui::Button::new("Use")).clicked()
                || (ok && edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            if go {
                let u = self.url.trim().to_string();
                self.load_image(u, ctx);
            }
        });
    }

    fn open_picker(&mut self, ctx: &egui::Context) {
        if self.picker.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let pick = rfd::FileDialog::new()
                .set_title("Select a disk image")
                .add_filter(
                    "Disk images",
                    &["iso", "img", "raw", "bin", "xz", "gz", "zst", "bz2", "zip"],
                )
                .add_filter("All files", &["*"])
                .pick_file();
            let _ = tx.send(pick);
            ctx.request_repaint();
        });
        self.picker = Some(rx);
    }

    fn start_hash(&mut self, ctx: &egui::Context) {
        let Some(img) = &mut self.image else { return };
        if img.info.is_url() || matches!(img.hash, HashState::Running { .. }) {
            return;
        }
        let path = PathBuf::from(&img.info.location);
        let total = img.info.raw_size.unwrap_or(0);
        let done = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (d, c, ctx) = (done.clone(), cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = crate::hash::sha256_file(&path, &c, &mut |n, _| d.store(n, Ordering::Relaxed))
                .map_err(|e| e.to_string());
            let _ = tx.send(r);
            ctx.request_repaint();
        });
        img.hash = HashState::Running {
            done,
            total,
            cancel,
            rx,
        };
    }

    fn drive_card(
        &mut self,
        ui: &mut egui::Ui,
        drives: &[Drive],
        error: Option<&str>,
        loaded: bool,
    ) {
        if let Some(e) = error {
            notice(ui, DANGER, "Cannot list drives", e);
        }
        let image_size = self.image_size();
        let listed: Vec<&Drive> = drives
            .iter()
            .filter(|d| d.is_listed(self.show_all))
            .collect();
        let hidden = drives.len() - listed.len();
        let footer_h = 56.0;
        egui::ScrollArea::vertical()
            .max_height((ui.available_height() - footer_h).max(80.0))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if !loaded {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Looking for drives...");
                    });
                } else if listed.is_empty() {
                    ui.add_space(20.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("Insert a USB drive or SD card").color(MUTED));
                        ui.label(
                            RichText::new("It appears here automatically.")
                                .small()
                                .color(MUTED),
                        );
                    });
                }
                for d in listed {
                    let blocked = d.blocked(self.show_all, image_size);
                    let selected = self.selected.as_deref() == Some(d.id.as_str());
                    if drive_row(ui, d, selected, blocked.as_ref()).clicked() && blocked.is_none() {
                        self.selected = Some(d.id.clone());
                    }
                }
            });
        ui.add_space(6.0);
        let mut show_all = self.show_all;
        let label =
            RichText::new("Show all drives").color(if self.show_all { DANGER } else { MUTED });
        if ui.checkbox(&mut show_all, label).changed() {
            if show_all {
                self.dialog = Dialog::ConfirmShowAll;
            } else {
                self.show_all = false;
                if let Some(id) = &self.selected
                    && let Some(d) = drives.iter().find(|d| &d.id == id)
                    && !d.is_default_visible()
                {
                    self.selected = None;
                }
            }
        }
        if !self.show_all && hidden > 0 {
            ui.label(
                RichText::new(format!("{hidden} system or internal drive(s) hidden"))
                    .small()
                    .color(MUTED),
            );
        }
    }

    fn flash_card(&mut self, ui: &mut egui::Ui, drives: &[Drive]) {
        let drive = self.selected_drive(drives);
        let reason: Option<&str> = match (&self.image, &drive) {
            (None, _) => Some("Select an image first."),
            (_, None) => Some("Select a drive."),
            (Some(i), _) if i.boot.warning().is_some() && !i.boot_ack => {
                Some("Confirm the boot warning in the image card.")
            }
            _ => None,
        };
        if let (Some(img), Some(d)) = (&self.image, &drive) {
            ui.label(RichText::new("Ready to write").color(MUTED));
            ui.add_space(4.0);
            ui.label(RichText::new(&img.info.name).strong());
            ui.label(RichText::new("to").color(MUTED));
            ui.label(RichText::new(d.display_name()).strong());
            ui.label(
                RichText::new(format!(
                    "{}  ·  {}  ·  {}",
                    format_bytes(d.size),
                    d.bus.label(),
                    d.id
                ))
                .small()
                .color(MUTED),
            );
            ui.add_space(10.0);
            notice(
                ui,
                DANGER,
                "Everything on this drive will be erased",
                "All partitions and files on it are replaced by the image.",
            );
        }
        ui.add_space(10.0);
        ui.checkbox(&mut self.verify, "Verify after writing (recommended)");
        ui.add_space(14.0);
        ui.vertical_centered(|ui| {
            if big_button(ui, "Flash!", ACCENT, reason.is_none()).clicked() {
                self.dialog = Dialog::ConfirmFlash;
            }
            if let Some(r) = reason {
                ui.add_space(6.0);
                ui.label(RichText::new(r).small().color(MUTED));
            }
        });
    }

    // ---- flashing screen ------------------------------------------------------------

    fn flashing_screen(&mut self, ui: &mut egui::Ui) {
        let Screen::Flashing(f) = &mut self.screen else {
            return;
        };
        let width = ui.available_width().min(720.0);
        ui.vertical_centered(|ui| {
            ui.set_max_width(width);
            ui.add_space(40.0);
            ui.label(
                RichText::new(format!("Writing {}", f.image_name))
                    .size(22.0)
                    .strong(),
            );
            ui.label(
                RichText::new(format!("to {}  ({})", f.drive.display_name(), f.drive.id))
                    .color(MUTED),
            );
            ui.add_space(28.0);
            let (phase, frac, color) = match &f.progress {
                Some(p) => (
                    p.phase,
                    p.fraction,
                    if p.phase == Phase::Verifying {
                        VERIFY
                    } else {
                        ACCENT
                    },
                ),
                None => (Phase::Preparing, None, ACCENT),
            };
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(phase.label())
                        .size(16.0)
                        .strong()
                        .color(color),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(fr) = frac {
                        ui.label(
                            RichText::new(format!("{:.1} %", fr * 100.0))
                                .size(16.0)
                                .strong(),
                        );
                    }
                });
            });
            progress_bar(ui, frac, color);
            ui.add_space(14.0);
            if let Some(p) = &f.progress {
                ui.horizontal(|ui| {
                    stat(ui, "Speed", &format_rate(p.bytes_per_sec));
                    stat(
                        ui,
                        "Time left",
                        &p.eta_secs
                            .map(|s| format_duration(Duration::from_secs_f64(s)))
                            .unwrap_or_else(|| "-".into()),
                    );
                    let done = match p.total {
                        Some(t) => format!("{} of {}", format_bytes(p.done), format_bytes(t)),
                        None => format_bytes(p.done),
                    };
                    stat(
                        ui,
                        if p.phase == Phase::Verifying {
                            "Verified"
                        } else {
                            "Written"
                        },
                        &done,
                    );
                    stat(ui, "Elapsed", &format_duration(f.started.elapsed()));
                });
            }
            if !f.status.is_empty() {
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(&f.status);
                });
            }
            ui.add_space(28.0);
            if f.cancel_requested {
                ui.label(RichText::new("Cancelling at the next block...").color(MUTED));
            } else if ui.button("Cancel").clicked() {
                f.confirm_cancel = true;
            }
            ui.add_space(10.0);
            ui.label(
                RichText::new("Do not unplug the drive while kiln is working.")
                    .small()
                    .color(MUTED),
            );
        });
    }

    // ---- done screen ------------------------------------------------------------------

    fn done_screen(&mut self, ui: &mut egui::Ui) {
        let mut back = false;
        let mut again = false;
        let mut eject = false;
        let Screen::Done(o) = &mut self.screen else {
            return;
        };
        let width = ui.available_width().min(720.0);
        ui.vertical_centered(|ui| {
            ui.set_max_width(width);
            ui.add_space(36.0);
            let (color, glyph, title) = match &o.result {
                Ok(r) if r.verified == Some(true) => (OK, Mark::Check, "Flash complete"),
                Ok(_) => (OK, Mark::Check, "Written (not verified)"),
                Err(FlashError::Cancelled { .. }) => (WARN, Mark::Stop, "Cancelled"),
                Err(FlashError::VerifyMismatch { .. }) => {
                    (DANGER, Mark::Cross, "Verification failed")
                }
                Err(_) => (DANGER, Mark::Cross, "Flash failed"),
            };
            status_badge(ui, glyph, color);
            ui.add_space(12.0);
            ui.label(RichText::new(title).size(24.0).strong());
            ui.label(
                RichText::new(format!("{}  ->  {}", o.image_name, o.drive.display_name()))
                    .color(MUTED),
            );
            ui.add_space(20.0);
            match &o.result {
                Ok(r) => {
                    egui::Frame::new()
                        .fill(CARD)
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(16))
                        .show(ui, |ui| {
                            ui.set_width(width - 40.0);
                            egui::Grid::new("result")
                                .num_columns(2)
                                .spacing([18.0, 8.0])
                                .show(ui, |ui| {
                                    let secs = r.write_ms as f64 / 1000.0;
                                    kv(
                                        ui,
                                        "Written",
                                        &format!(
                                            "{} in {}",
                                            format_bytes(r.image_bytes),
                                            format_duration(Duration::from_secs_f64(secs))
                                        ),
                                    );
                                    if secs > 0.0 {
                                        kv(
                                            ui,
                                            "Average speed",
                                            &format_rate(r.image_bytes as f64 / secs),
                                        );
                                    }
                                    match r.verified {
                                        Some(true) => kv(
                                            ui,
                                            "Verified",
                                            &format!(
                                                "read back and matched in {}",
                                                format_duration(Duration::from_millis(r.verify_ms))
                                            ),
                                        ),
                                        _ => kv(ui, "Verified", "skipped"),
                                    }
                                    ui.label(RichText::new("Image SHA-256").color(MUTED));
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&r.sha256).monospace().size(11.0),
                                        )
                                        .selectable(true),
                                    );
                                    ui.end_row();
                                });
                        });
                }
                Err(e) => {
                    notice(
                        ui,
                        if matches!(e, FlashError::Cancelled { .. }) {
                            WARN
                        } else {
                            DANGER
                        },
                        &capitalize(&e.to_string()),
                        e.drive_state(),
                    );
                }
            }
            ui.add_space(20.0);
            ui.horizontal(|ui| {
                let total = 3.0 * 150.0 + 2.0 * 8.0;
                ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                match &o.eject {
                    EjectState::Idle => {
                        if ui
                            .add_sized([150.0, 34.0], egui::Button::new("Eject drive"))
                            .clicked()
                        {
                            eject = true;
                        }
                    }
                    EjectState::Running(_) => {
                        ui.add_sized([150.0, 34.0], egui::Spinner::new());
                    }
                    EjectState::Done => {
                        ui.add_sized(
                            [150.0, 34.0],
                            egui::Label::new(RichText::new("Safe to remove").color(OK)),
                        );
                    }
                    EjectState::Failed(_) => {
                        ui.add_sized(
                            [150.0, 34.0],
                            egui::Label::new(RichText::new("Eject failed").color(DANGER)),
                        );
                    }
                }
                if o.result.is_err()
                    && ui
                        .add_sized([150.0, 34.0], egui::Button::new("Try again"))
                        .clicked()
                {
                    again = true;
                }
                if ui
                    .add_sized(
                        [150.0, 34.0],
                        egui::Button::new(RichText::new("Flash another").strong())
                            .fill(ACCENT.linear_multiply(0.85)),
                    )
                    .clicked()
                {
                    back = true;
                }
            });
            if let EjectState::Failed(e) = &o.eject {
                ui.add_space(6.0);
                ui.label(RichText::new(e).small().color(DANGER));
            }
        });
        if eject {
            let (tx, rx) = mpsc::channel();
            let id = o.drive.id.clone();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::platform::eject(&id));
                ctx.request_repaint();
            });
            o.eject = EjectState::Running(rx);
        }
        if again {
            let drive = o.drive.clone();
            self.start_flash(drive);
        } else if back {
            self.screen = Screen::Select;
        }
    }

    // ---- dialogs ----------------------------------------------------------------------

    fn dialogs(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        match self.dialog {
            Dialog::None => {}
            Dialog::ConfirmShowAll => {
                let mut close = None;
                egui::Modal::new(egui::Id::unique("kiln_show_all")).show(&ctx, |ui| {
                    ui.set_width(440.0);
                    ui.label(RichText::new("Show all drives?").size(18.0).strong().color(DANGER));
                    ui.add_space(8.0);
                    ui.label("This also lists internal and external hard disks and SSDs. Writing an image to the wrong one destroys everything on it.");
                    ui.add_space(4.0);
                    ui.label(RichText::new("The drive your system runs from stays locked either way.").color(MUTED));
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        if ui.button("Keep hidden").clicked() {
                            close = Some(false);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(egui::Button::new(RichText::new("Show all drives").strong()).fill(DANGER.linear_multiply(0.8)))
                                .clicked()
                            {
                                close = Some(true);
                            }
                        });
                    });
                });
                if let Some(on) = close {
                    self.show_all = on;
                    self.dialog = Dialog::None;
                }
            }
            Dialog::ConfirmFlash => {
                let (drives, _, _) = self.drive_list();
                let Some(drive) = self.selected_drive(&drives) else {
                    self.dialog = Dialog::None;
                    return;
                };
                let name = self
                    .image
                    .as_ref()
                    .map(|i| i.info.name.clone())
                    .unwrap_or_default();
                let mut decision = None;
                egui::Modal::new(egui::Id::unique("kiln_confirm")).show(&ctx, |ui| {
                    ui.set_width(460.0);
                    ui.label(
                        RichText::new(format!("Erase {}?", drive.display_name()))
                            .size(18.0)
                            .strong(),
                    );
                    ui.add_space(8.0);
                    ui.label(format!(
                        "All data on this {} {} drive ({}) will be destroyed and replaced with {}.",
                        format_bytes(drive.size),
                        drive.bus.label(),
                        drive.id,
                        name
                    ));
                    let labels = drive.labels();
                    if !labels.is_empty() {
                        ui.label(
                            RichText::new(format!("Volumes on it now: {labels}")).color(MUTED),
                        );
                    }
                    if !drive.is_default_visible() {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("This is not a removable drive.")
                                .strong()
                                .color(DANGER),
                        );
                    }
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            decision = Some(false);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Erase and flash").strong())
                                        .fill(DANGER.linear_multiply(0.85)),
                                )
                                .clicked()
                            {
                                decision = Some(true);
                            }
                        });
                    });
                });
                match decision {
                    Some(true) => {
                        self.dialog = Dialog::None;
                        self.start_flash(drive);
                    }
                    Some(false) => self.dialog = Dialog::None,
                    None => {}
                }
            }
        }
        if let Screen::Flashing(f) = &mut self.screen
            && f.confirm_cancel
        {
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("kiln_cancel")).show(&ctx, |ui| {
                ui.set_width(420.0);
                ui.label(RichText::new("Stop writing?").size(18.0).strong());
                ui.add_space(8.0);
                ui.label("The drive will be left incomplete and appear empty until it is written again or formatted.");
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui.button("Keep writing").clicked() {
                        decision = Some(false);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(egui::Button::new("Stop").fill(DANGER.linear_multiply(0.8))).clicked() {
                            decision = Some(true);
                        }
                    });
                });
            });
            match decision {
                Some(true) => {
                    f.confirm_cancel = false;
                    f.cancel_requested = true;
                    if let Some(j) = &f.job {
                        j.cancel();
                    }
                }
                Some(false) => f.confirm_cancel = false,
                None => {}
            }
        }
    }
}

// ---- widgets -------------------------------------------------------------------------------

fn short_name(loc: &str) -> String {
    loc.rsplit(['/', '\\']).next().unwrap_or(loc).to_string()
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn card(
    ui: &mut egui::Ui,
    w: f32,
    h: f32,
    step: u32,
    title: &str,
    body: impl FnOnce(&mut egui::Ui),
) {
    // The cards sit in a horizontal row; their contents must still flow top to bottom.
    ui.allocate_ui_with_layout(vec2(w, h), Layout::top_down(Align::Min), |ui| {
        egui::Frame::new()
            .fill(CARD)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(w - 34.0);
                ui.set_min_height(h - 34.0);
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
                    ui.painter()
                        .circle_filled(rect.center(), 12.0, ACCENT.linear_multiply(0.18));
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        step.to_string(),
                        egui::FontId::proportional(13.0),
                        ACCENT,
                    );
                    ui.label(RichText::new(title).size(17.0).strong());
                });
                ui.add_space(10.0);
                body(ui);
            });
    });
}

fn big_button(ui: &mut egui::Ui, text: &str, color: Color32, enabled: bool) -> egui::Response {
    let fill = if enabled { color } else { ROW };
    let txt = RichText::new(text).size(16.0).strong().color(if enabled {
        Color32::from_rgb(25, 18, 12)
    } else {
        MUTED
    });
    ui.add_enabled(
        enabled,
        egui::Button::new(txt)
            .fill(fill)
            .corner_radius(CornerRadius::same(8))
            .min_size(vec2(200.0, 42.0)),
    )
}

fn chip(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.linear_multiply(0.14))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().color(color));
        });
}

fn notice(ui: &mut egui::Ui, color: Color32, title: &str, body: &str) {
    egui::Frame::new()
        .fill(color.linear_multiply(0.10))
        .stroke(Stroke::new(1.0, color.linear_multiply(0.5)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().color(color));
            ui.add(egui::Label::new(RichText::new(body).small()).wrap());
        });
}

fn drive_row(
    ui: &mut egui::Ui,
    d: &Drive,
    selected: bool,
    blocked: Option<&Blocked>,
) -> egui::Response {
    let id = ui.make_persistent_id(("drive", &d.id));
    let fill = if selected {
        ACCENT.linear_multiply(0.16)
    } else {
        ROW
    };
    let stroke = if selected {
        Stroke::new(1.5, ACCENT)
    } else {
        Stroke::new(1.0, BORDER)
    };
    let inner = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let dim = blocked.is_some();
            let text = if dim { MUTED } else { TEXT };
            ui.horizontal(|ui| {
                ui.label(RichText::new(d.display_name()).strong().color(text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(format_bytes(d.size)).strong().color(text));
                });
            });
            let mut facts = vec![d.bus.label().to_string(), d.id.clone()];
            let labels = d.labels();
            if !labels.is_empty() {
                facts.push(labels);
            }
            let parts = d.partitions.len();
            if parts > 0 {
                facts.push(format!(
                    "{parts} partition{}",
                    if parts == 1 { "" } else { "s" }
                ));
            }
            ui.label(RichText::new(facts.join("  ·  ")).small().color(MUTED));
            if let Some(b) = blocked {
                let c = match b {
                    Blocked::System(_) => DANGER,
                    Blocked::TooSmall { .. } | Blocked::ReadOnly => WARN,
                    _ => MUTED,
                };
                ui.label(RichText::new(capitalize(&b.to_string())).small().color(c));
            } else if !d.is_default_visible() {
                ui.label(RichText::new("Not a removable drive").small().color(DANGER));
            }
        });
    let resp = ui.interact(inner.response.rect, id, Sense::click());
    if resp.hovered() && blocked.is_none() && !selected {
        ui.painter().rect_stroke(
            inner.response.rect,
            CornerRadius::same(8),
            Stroke::new(1.0, ACCENT.linear_multiply(0.6)),
            egui::StrokeKind::Inside,
        );
    }
    ui.add_space(4.0);
    if blocked.is_some() {
        resp.on_hover_cursor(egui::CursorIcon::NotAllowed)
    } else {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }
}

fn progress_bar(ui: &mut egui::Ui, fraction: Option<f32>, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 14.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(7), ROW);
    match fraction {
        Some(f) => {
            let mut fill = rect;
            fill.set_width(rect.width() * f.clamp(0.0, 1.0));
            if fill.width() > 0.5 {
                p.rect_filled(fill, CornerRadius::same(7), color);
            }
        }
        None => {
            // Indeterminate: a block sliding back and forth.
            let t = ui.input(|i| i.time) as f32;
            let w = rect.width() * 0.25;
            let x = rect.left() + (rect.width() - w) * (0.5 + 0.5 * (t * 2.0).sin());
            let block =
                egui::Rect::from_min_size(egui::pos2(x, rect.top()), vec2(w, rect.height()));
            p.rect_filled(block, CornerRadius::same(7), color);
            ui.ctx().request_repaint();
        }
    }
}

fn stat(ui: &mut egui::Ui, label: &str, value: &str) {
    egui::Frame::new()
        .fill(CARD)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.set_min_width(130.0);
            ui.vertical(|ui| {
                ui.label(RichText::new(label).small().color(MUTED));
                ui.label(RichText::new(value).size(15.0).strong());
            });
        });
}

fn kv(ui: &mut egui::Ui, k: &str, v: &str) {
    ui.label(RichText::new(k).color(MUTED));
    ui.label(v);
    ui.end_row();
}

/// Round badge with a drawn check, cross or stop mark (drawn, so no font glyph is needed).
fn status_badge(ui: &mut egui::Ui, mark: Mark, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(64.0, 64.0), Sense::hover());
    let p = ui.painter();
    let c = rect.center();
    p.circle_filled(c, 32.0, color.linear_multiply(0.18));
    p.circle_stroke(c, 31.0, Stroke::new(2.0, color));
    let s = Stroke::new(4.0, color);
    match mark {
        Mark::Check => {
            p.line_segment([c + vec2(-13.0, 1.0), c + vec2(-4.0, 10.0)], s);
            p.line_segment([c + vec2(-4.0, 10.0), c + vec2(14.0, -9.0)], s);
        }
        Mark::Cross => {
            p.line_segment([c + vec2(-11.0, -11.0), c + vec2(11.0, 11.0)], s);
            p.line_segment([c + vec2(-11.0, 11.0), c + vec2(11.0, -11.0)], s);
        }
        Mark::Stop => {
            p.rect_filled(
                egui::Rect::from_center_size(c, vec2(20.0, 20.0)),
                CornerRadius::same(3),
                color,
            );
        }
    }
}

#[derive(Clone, Copy)]
enum Mark {
    Check,
    Cross,
    Stop,
}

// ---- eframe glue ----------------------------------------------------------------------------

struct EframeApp(App);

impl eframe::App for EframeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.0.frame(ui);
    }
}

/// Open the window.
pub fn run() -> Result<(), String> {
    let viewport = egui::ViewportBuilder::default()
        .with_title("kiln")
        .with_app_id("kiln")
        .with_inner_size([1000.0, 620.0])
        .with_min_inner_size([820.0, 520.0])
        .with_icon(Arc::new(crate::icon::icon_data()))
        .with_drag_and_drop(true);
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "kiln",
        options,
        Box::new(|cc| Ok(Box::new(EframeApp(App::new(&cc.egui_ctx))))),
    )
    .map_err(|e| e.to_string())
}
