//! The tab for the user's own animations, which need the custom firmware.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, ComboBox, DragValue, Ui, Vec2};

use x870e_lcd_assets::Animation;
use x870e_lcd_core::animation::{FileKind, LoadState, Slot};
use x870e_lcd_core::animation_catalog::AnimationCatalog;
use x870e_lcd_core::animation_convert::{convert_picture, convert_video, ConvertError, Options};
use x870e_lcd_core::animation_file::{build_avi, check, megabytes, read_and_check, FileInfo, Limits};
use x870e_lcd_core::{config_dir, encode_to_jpeg, FitMode, CUSTOM_SLOT_COUNT};
use x870e_lcd_preview::Own;

use crate::app::{App, View};
use crate::crop::scaling;
use crate::style::{self, button, hint, note, primary_button, row, section};
use crate::tabs::{choice, shorten};
use crate::worker::{AnimationInfo, AnimationJob, Command, Event, Place, WindowEvent, UNKNOWN_FILE};

const PICTURES: [&str; 6] = ["png", "jpg", "jpeg", "webp", "bmp", "gif"];
const VIDEOS: [&str; 9] = ["avi", "mp4", "mkv", "webm", "mov", "m4v", "gif", "mpg", "ts"];

/// A file that has passed the panel's checks, ready for the preview and the upload
pub struct OwnFile {
    pub title: String,
    pub info: FileInfo,
    pub data: Arc<Vec<u8>>,
    pub shown: Own,
}

impl OwnFile {
    pub fn new(title: String, data: Vec<u8>, limits: &Limits) -> Result<Self, String> {
        let info = check(&data, limits).map_err(|e| e.to_string())?;
        let shown = match info.kind {
            FileKind::Jpeg => {
                let picture = image::load_from_memory(&data).map_err(|e| e.to_string())?;
                Own::Picture(Arc::new(picture.into_rgb8()))
            }
            FileKind::Avi => {
                let mut movie = Animation::from_avi(data.clone()).map_err(|e| e.to_string())?;
                // The panel rounds to whole frames per second.
                movie.frame_time = info.frame_time();
                Own::Movie(Arc::new(movie))
            }
        };
        Ok(Self { title, info, data: Arc::new(data), shown })
    }

    fn open(path: &Path, limits: &Limits) -> Result<Self, String> {
        let unreadable = |e: std::io::Error| format!("it cannot be read: {e}");
        // The source of a conversion can be huge.
        let (data, _) = read_and_check(path, limits).map_err(unreadable)?.map_err(|e| e.to_string())?;
        Self::new(file_name(path), data, limits)
    }

    /// Opens this computer's copy of the file in a slot. That of a picture is only for looking at
    /// it: the panel cannot decode the way it is stored.
    fn open_copy(path: &Path, kind: FileKind, limits: &Limits) -> Result<Self, String> {
        match kind {
            FileKind::Avi => Self::open(path, limits),
            FileKind::Jpeg => {
                let picture = image::open(path).map_err(|e| e.to_string())?.into_rgb8();
                let data = encode_to_jpeg(&picture, 92).map_err(|e| e.to_string())?;
                Self::new(file_name(path), data, limits)
            }
        }
    }

    /// A moving pattern with a clock hand, for the demo mode
    pub fn made_up() -> Result<Self, String> {
        const FRAMES: u32 = 24;
        let frames: Result<Vec<_>, _> = (0..FRAMES)
            .map(|n| {
                let turn = n as f32 / FRAMES as f32 * std::f32::consts::TAU;
                let picture = image::RgbImage::from_fn(720, 1280, |x, y| {
                    let (x, y) = (x as f32 - 360.0, y as f32 - 640.0);
                    let wave = ((x * 0.012 + turn).sin() + (y * 0.008 - turn).cos()) * 0.25 + 0.5;
                    let angle = (x.atan2(-y) - turn).rem_euclid(std::f32::consts::TAU);
                    let hand = if x.hypot(y) < 330.0 && angle < 0.08 { 120.0 } else { 0.0 };
                    let light = |most: f32| (wave * most + hand).min(255.0) as u8;
                    image::Rgb([light(110.0), light(30.0), light(150.0)])
                });
                encode_to_jpeg(&picture, 80)
            })
            .collect();
        let frames = frames.map_err(|e| e.to_string())?;
        Self::new("made-up.avi".into(), build_avi(&frames, 83_333), &Limits::default())
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// Everything the tab remembers
pub struct OwnState {
    /// The chosen file, and why the panel cannot take it as it is
    pub source: Option<PathBuf>,
    pub problem: Option<String>,
    /// The file in the preview
    pub file: Option<OwnFile>,
    /// It is this computer's copy of a slot's file, only for looking at it.
    is_copy: bool,
    /// The file that the user chose, while the preview has such a copy
    chosen: Option<OwnFile>,
    /// The slot of the panel that has this file, as far as this window knows
    pub file_slot: Option<Slot>,
    /// Counts the files, so that an old one is not taken for a new one
    pub number: u32,
    pub loading: bool,
    /// Behind the monitor, not full screen
    pub behind: bool,
    fit: FitMode,
    fps: Option<u32>,
    start: f64,
    length: f64,
    pub converting: bool,
    /// How far the conversion is. The panel can have a job of its own in the meantime.
    pub conversion: String,
    /// Ends the conversion
    pub cancel_conversion: Arc<AtomicBool>,
    /// Ends the job that the panel does
    pub cancel_job: Arc<AtomicBool>,

    /// Number of the file that the panel has behind its monitor, or `UNKNOWN_FILE`. `None`: its
    /// own background
    pub on_panel: Option<u32>,
    asked: bool,
    pub info: Option<Result<AnimationInfo, String>>,
    slot: Slot,
    running: bool,
    standby: bool,
    save: bool,
    erase: Option<Slot>,
    names: AnimationCatalog,
}

impl OwnState {
    pub fn new(demo: bool) -> Self {
        Self {
            source: None,
            problem: None,
            file: None,
            is_copy: false,
            chosen: None,
            file_slot: None,
            number: 0,
            loading: false,
            behind: false,
            fit: FitMode::Cover,
            fps: None,
            start: 0.0,
            length: 0.0,
            converting: false,
            conversion: String::new(),
            cancel_conversion: Arc::default(),
            cancel_job: Arc::default(),
            on_panel: None,
            asked: false,
            info: None,
            slot: Slot::avi(0),
            running: false,
            standby: false,
            save: false,
            erase: None,
            names: if demo { AnimationCatalog::default() } else { AnimationCatalog::load() },
        }
    }

    fn limits(&self) -> Limits {
        match &self.info {
            Some(Ok(info)) => info.capabilities.limits(),
            _ => Limits::default(),
        }
    }

    /// Another panel or another firmware may be there.
    pub fn forget_panel(&mut self) {
        self.info = None;
        self.asked = false;
        self.file_slot = None;
        self.on_panel = None;
    }

    /// What the panel has stored was changed elsewhere: the tab asks again.
    pub fn ask_again(&mut self) {
        self.asked = false;
    }

    pub fn set_info(&mut self, info: Result<AnimationInfo, String>) {
        if let (Ok(new), None) = (&info, &self.info) {
            self.running = new.state.choice.running.is_some();
            self.standby = new.state.choice.standby.is_some();
        }
        if let Ok(new) = &info {
            self.on_panel = new.state.choice.background.map(|_| self.on_panel.unwrap_or(UNKNOWN_FILE));
        }
        self.info = Some(info);
    }

    /// Another file is in the slot now, or none.
    pub fn slot_changed(&mut self, slot: Slot) {
        self.file_slot = self.file_slot.filter(|s| *s != slot);
    }

    /// The file for an upload: the user's own one, also while the preview shows another
    fn to_upload(&self) -> Option<&OwnFile> {
        self.chosen.as_ref().or(self.file.as_ref())
    }

    /// The number of the preview's file if it is the one in this slot
    fn number_in(&self, slot: Slot) -> u32 {
        if self.file.is_some() && self.file_slot == Some(slot) { self.number } else { UNKNOWN_FILE }
    }

    pub fn reload_names(&mut self) {
        self.names = AnimationCatalog::load();
    }

    /// Whether the preview has another background than the panel's monitor
    pub fn background_differs(&self) -> bool {
        self.background().map(|_| self.number) != self.on_panel
    }

    /// The file for the preview behind the monitor
    pub fn background(&self) -> Option<&Own> {
        self.file.as_ref().filter(|_| self.behind).map(|f| &f.shown)
    }
}

impl App {
    /// The preview that belongs to the file and the chosen place
    fn own_view(&self) -> View {
        if self.own.behind { self.monitor_view() } else { View::Own(self.own.number) }
    }

    fn place(&self) -> Place {
        if self.own.behind { Place::Behind(self.layout, self.theme()) } else { Place::FullScreen }
    }

    pub fn open_own(&mut self, path: PathBuf) {
        let limits = self.own.limits();
        self.own.loading = true;
        self.events.run(move || {
            let file = OwnFile::open(&path, &limits);
            WindowEvent::OwnLoaded { path, file }
        });
    }

    pub fn make_up_own(&mut self) {
        self.own.loading = true;
        self.events.run(|| WindowEvent::Converted(OwnFile::made_up().map_err(Some)));
    }

    /// The answer to [`Self::open_own`]
    pub fn own_loaded(&mut self, path: PathBuf, file: Result<OwnFile, String>) {
        self.own.source = Some(path);
        self.own.loading = false;
        match file {
            Ok(file) => self.use_own(file),
            Err(problem) => {
                self.own.problem = Some(problem);
                (self.own.file, self.own.chosen, self.own.is_copy) = (None, None, false);
            }
        }
    }

    pub fn use_own(&mut self, file: OwnFile) {
        self.own.loading = false;
        self.own.problem = None;
        (self.own.chosen, self.own.is_copy) = (None, false);
        self.preview_own(file);
    }

    /// The answer to [`Self::preview_slot`]. The user's own file stays the one for the upload.
    pub fn slot_loaded(&mut self, slot: Slot, copy: OwnFile) {
        if slot != self.own.slot {
            return; // another one was selected meanwhile
        }
        if !std::mem::replace(&mut self.own.is_copy, true) {
            self.own.chosen = self.own.file.take();
        }
        self.preview_own(copy);
        self.own.file_slot = Some(slot);
    }

    /// Puts the user's own file back into the preview.
    fn preview_chosen(&mut self) {
        if let Some(file) = self.own.chosen.take() {
            self.own.is_copy = false;
            self.preview_own(file);
        }
    }

    fn preview_own(&mut self, file: OwnFile) {
        if file.info.kind == FileKind::Jpeg {
            self.own.behind = true;
        }
        if file.info.kind != self.own.slot.kind {
            self.own.slot.kind = file.info.kind;
        }
        self.own.number += 1;
        self.own.file_slot = None;
        self.own.file = Some(file);
        self.look_again(self.own_view());
    }

    /// Converts on a thread of its own, so that the panel can be used in the meantime.
    fn convert_own(&mut self) {
        let Some(input) = self.own.source.clone() else { return };
        self.own.converting = true;
        self.own.conversion = "Converting...".into();
        self.message = None;
        self.own.cancel_conversion = Arc::default();
        let (events, cancel) = (self.events.clone(), self.own.cancel_conversion.clone());
        let seconds = |s: f64| Duration::try_from_secs_f64(s).unwrap_or_default();
        let options = Options {
            fit: self.own.fit,
            fps: self.own.fps,
            quality: None,
            start: seconds(self.own.start),
            length: (self.own.length > 0.0).then(|| seconds(self.own.length)),
            limits: self.own.limits(),
            // Only this program uses the name of the result.
            overwrite: true,
        };
        let dir = if self.demo { std::env::temp_dir() } else { config_dir().join("animations") };
        self.events.run(move || {
            let result = convert(&input, &dir, &options, &mut |text| {
                events.send(Event::Window(WindowEvent::Converting(text)));
                !cancel.load(Ordering::Relaxed)
            });
            WindowEvent::Converted(result)
        });
    }

    pub fn animation_job(&mut self, text: &str, job: AnimationJob) {
        self.start_job(text.to_string());
        self.animation_running = true;
        self.own.cancel_job = Arc::default();
        self.set_live(false);
        self.send(Command::Animation(job, self.own.cancel_job.clone()));
    }

    pub fn upload_own(&mut self) {
        self.preview_chosen();
        let Some(file) = &self.own.file else { return };
        let (title, data) = (file.title.clone(), file.data.clone());
        let (slot, place, file) = (self.own.slot, self.place(), self.own.number);
        let save = self.own.save && self.own.behind;
        self.animation_job("Uploading...", AnimationJob::Upload { slot, title, data, place, save, file });
    }

    pub fn animations_tab(&mut self, ui: &mut Ui) {
        let blocked = self.blocked();
        if blocked.is_none() && !self.own.asked {
            self.own.asked = true;
            self.send(Command::Animation(AnimationJob::Look, Arc::default()));
        }
        self.own_file_section(ui);
        self.own_preview_section(ui);
        self.own_panel_section(ui, blocked);
        self.erase_animation_window(ui.ctx());
    }

    fn own_file_section(&mut self, ui: &mut Ui) {
        section(ui, "Your animation or picture", |ui| {
            row(ui, "File", |ui| {
                let busy = (self.own.converting || self.own.loading).then_some("Wait until the file is ready");
                if button(ui, "Choose...", busy) {
                    self.events.run(|| {
                        let all: Vec<_> = VIDEOS.into_iter().chain(PICTURES).collect();
                        match rfd::FileDialog::new().add_filter("Videos and pictures", &all).pick_file() {
                            Some(path) => WindowEvent::OwnPicked(path),
                            None => WindowEvent::Nothing(None),
                        }
                    });
                }
                if self.demo && button(ui, "Made-up animation", busy) {
                    self.make_up_own();
                }
                if self.own.loading {
                    ui.spinner();
                }
                if let Some(path) = &self.own.source {
                    ui.label(shorten(&file_name(path), 40));
                }
            });
            if let Some(problem) = &self.own.problem {
                note(ui, format!("The panel cannot take this file as it is: {problem}. Convert it."), style::AMBER);
            }
            if self.own.source.is_some() {
                row(ui, "Scaling", |ui| scaling(ui, &mut self.own.fit));
                row(ui, "Part of a video", |ui| {
                    let seconds = |value| DragValue::new(value).range(0.0..=36_000.0).speed(0.1).suffix(" s");
                    ui.label("from");
                    ui.add(seconds(&mut self.own.start));
                    ui.label("length");
                    ui.add(seconds(&mut self.own.length).custom_formatter(|n, _| {
                        if n > 0.0 { format!("{n:.1}") } else { "to the end, 0".into() }
                    }));
                });
                row(ui, "Frame rate", |ui| {
                    let name = |fps: Option<u32>| fps.map_or("Automatic".into(), |n| format!("{n} per second"));
                    ComboBox::from_id_salt("own_fps").selected_text(name(self.own.fps)).show_ui(ui, |ui| {
                        for fps in [None, Some(10), Some(15), Some(20), Some(24), Some(30)] {
                            ui.selectable_value(&mut self.own.fps, fps, name(fps));
                        }
                    });
                    let busy = self.own.converting.then_some("It is being converted");
                    let busy = busy.or(self.own.loading.then_some("Wait until the file is ready"));
                    if primary_button(ui, "Convert", busy) {
                        self.convert_own();
                    }
                });
            }
            let most = megabytes(self.own.limits().max_file);
            hint(ui, format!(
                "Videos are converted with ffmpeg, which must be installed, to at most {most}: about 10 seconds \
                 at 24 frames per second or 20 at 15. The quality is chosen so that the file fits. Sound is left out."
            ));
        });
    }

    fn own_preview_section(&mut self, ui: &mut Ui) {
        section(ui, "How it is shown", |ui| {
            let picture = self.own.slot.kind == FileKind::Jpeg;
            let before = (self.own.behind, self.monitor_view());
            row(ui, "Place", |ui| {
                ui.add_enabled_ui(!picture, |ui| ui.radio_value(&mut self.own.behind, false, "Full screen"));
                ui.radio_value(&mut self.own.behind, true, "Behind the hardware monitor");
            });
            if self.own.behind {
                row(ui, "Hardware monitor", |ui| self.layout_controls(ui, "own"));
            }
            if before != (self.own.behind, self.monitor_view()) && (self.own.file.is_some() || self.own.behind) {
                self.look_at(self.own_view());
            }
            match &self.own.file {
                Some(file) => {
                    let text = format!("{}: {}", shorten(&file.title, 40), file.info);
                    note(ui, text, style::GREEN);
                    if self.view != self.own_view() && button(ui, "Show in the preview", None) {
                        self.look_at(self.own_view());
                    }
                }
                None => hint(ui, "Choose a file to see it in the preview, or a slot whose file this computer knows."),
            }
        });
    }

    fn own_panel_section(&mut self, ui: &mut Ui, blocked: Option<&'static str>) {
        section(ui, "On the panel", |ui| {
            let info = match &self.own.info {
                Some(Ok(info)) => *info,
                Some(Err(error)) => {
                    note(ui, error, style::AMBER);
                    hint(ui, "The preview above works without it.");
                    if button(ui, "Ask again", blocked) {
                        self.own.forget_panel();
                    }
                    return;
                }
                None => {
                    note(ui, blocked.unwrap_or("Asking the panel..."), style::AMBER);
                    return;
                }
            };
            let slot = self.own.slot;
            row(ui, "Slot", |ui| {
                let names = &self.own.names;
                let images = &self.catalog;
                let mut number = slot.number;
                choice(ui, "own_slot", &mut number, 0..=CUSTOM_SLOT_COUNT - 1, |n| {
                    let title = match slot.kind {
                        FileKind::Avi => names.slots.get(&n).map(|e| &e.title),
                        FileKind::Jpeg => images.slots.get(&n).map(|e| &e.title),
                    };
                    match (info.storage.is_filled(Slot { number: n, ..slot }), title) {
                        (true, Some(title)) => format!("Slot {n}: {}", shorten(title, 20)),
                        (true, None) => format!("Slot {n}: filled"),
                        (false, _) => format!("Slot {n}: empty"),
                    }
                });
                let mut kind = slot.kind;
                ComboBox::from_id_salt("own_kind")
                    .selected_text(if kind == FileKind::Avi { "Animations" } else { "Custom images" })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut kind, FileKind::Avi, "Animations");
                        ui.selectable_value(&mut kind, FileKind::Jpeg, "Custom images");
                    });
                let chosen = Slot { kind, number };
                if chosen != slot {
                    self.own.slot = chosen;
                    self.own.behind |= kind == FileKind::Jpeg;
                    self.preview_slot(chosen);
                }
                if button(ui, "Erase", blocked.or((!info.storage.is_filled(chosen)).then_some("The slot is empty"))) {
                    self.own.erase = Some(chosen);
                }
            });
            let filled = info.storage.is_filled(slot);
            let file = self.own.to_upload();
            let no_file = match file {
                None => Some("Choose a file first"),
                Some(f) if f.info.kind != slot.kind => Some("The file is of another kind than the slot"),
                _ if self.own.converting => Some("Wait for the conversion"),
                _ if self.own.chosen.is_none() && self.own.is_copy && self.own.file_slot == Some(slot) => {
                    Some("This file is in the slot already")
                }
                _ => None,
            };
            row(ui, "Upload", |ui| {
                if primary_button(ui, &format!("Upload to slot {} and show", slot.number), blocked.or(no_file)) {
                    self.upload_own();
                }
                if let (Some(file), None) = (self.own.to_upload(), no_file) {
                    let minutes = file.info.size as f64 * 25.0 / 1e6 / 60.0;
                    hint(ui, format!("{}, takes about {} min", shorten(&file.title, 30), minutes.ceil()));
                }
            });
            if filled && no_file.is_none() {
                note(ui, "This replaces the file in the slot.", style::AMBER);
            }
            if slot.kind == FileKind::Jpeg {
                hint(ui, "Images uploaded in the Images tab can be shown behind the monitor too. Only the first builds \
                          of the custom firmware refuse them.");
            }
            row(ui, "Show slot", |ui| {
                let empty = blocked.or((!filled).then_some("The slot is empty"));
                let text = if self.own.behind { "Show behind the monitor" } else { "Show full screen" };
                if button(ui, text, empty) {
                    let (place, save) = (self.place(), self.own.save && self.own.behind);
                    self.look_at(self.own_view());
                    let file = self.own.number_in(slot);
                    self.animation_job("Showing it...", AnimationJob::Show { slot, place, save, file });
                }
                let none = info.state.choice.background.is_none().then_some("The monitor uses its built-in background");
                if button(ui, "Built-in background", blocked.or(none)) {
                    let save = self.own.save;
                    self.animation_job("Changing the background...", AnimationJob::BuiltInBackground { save });
                }
            });
            row(ui, "Use this slot", |ui| {
                let kind = slot.kind == FileKind::Avi;
                ui.add_enabled_ui(kind, |ui| {
                    ui.checkbox(&mut self.own.running, "at the start and while the PC runs");
                    ui.checkbox(&mut self.own.standby, "while the PC is off");
                });
                let reason = (!kind).then_some("Only animations can be used here");
                let needed = self.own.running || self.own.standby;
                let reason = reason.or((needed && !filled).then_some("The slot is empty"));
                if button(ui, "Apply", blocked.or(reason)) {
                    let number = slot.number;
                    let slot = |on: bool| on.then_some(number);
                    let (running, standby) = (slot(self.own.running), slot(self.own.standby));
                    let (save, file) = (self.own.save, self.own.number_in(Slot::avi(number)));
                    self.animation_job("Setting it...", AnimationJob::Power { running, standby, save, file });
                }
            });
            ui.checkbox(&mut self.own.save, "Also save these choices to the panel's flash, once it has shown the files");
            hint(ui, "Without it they last until the panel's next start. The panel has one record: saving stores the \
                      background and the start and standby animations together, and so does a change of the brightness. \
                      Standby needs \"Keep the screen on\" in the Display tab.");
            let color = if info.state.load == LoadState::Failed { style::ERROR } else { style::DIM };
            note(ui, format!("Panel: {}", info.state), color);
            hint(ui, format!("Chosen: {}", info.state.choice));
            if info.state.blocked {
                note(ui, "The saved choice is not used, because the panel's last start ended while it was new. \
                          Choose again to use it.", style::AMBER);
            }
            hint(ui, format!(
                "Free: {:.1} of {:.1} MB",
                f64::from(info.storage.free_kb) / 1e3,
                f64::from(info.storage.total_kb) / 1e3
            ));
        });
    }

    /// Shows the file of a slot in the preview, if this computer has a copy.
    fn preview_slot(&mut self, slot: Slot) {
        let path = match slot.kind {
            FileKind::Avi if self.own.names.slots.contains_key(&slot.number) => self.own.names.path(slot.number),
            // The demo has entries, but the files belong to the real panel.
            FileKind::Jpeg if !self.demo && self.catalog.is_occupied(slot.number) => self.catalog.picture_path(slot.number),
            // Nothing to see there: back to the user's own file, if it can go into this slot.
            _ => {
                if self.own.chosen.as_ref().is_some_and(|f| f.info.kind == slot.kind) {
                    self.preview_chosen();
                }
                return;
            }
        };
        let limits = self.own.limits();
        self.events.run(move || match OwnFile::open_copy(&path, slot.kind, &limits) {
            Ok(file) => WindowEvent::SlotLoaded(slot, file),
            Err(_) => WindowEvent::Nothing(None),
        });
    }

    fn erase_animation_window(&mut self, ctx: &egui::Context) {
        let Some(slot) = self.own.erase else { return };
        egui::Window::new("Erase")
            .id(egui::Id::new("erase_animation"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width(380.0);
                ui.label(format!("The file in {slot} will be erased from the panel. This cannot be undone."));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if primary_button(ui, "Erase", self.blocked()) {
                        self.own.erase = None;
                        self.own.slot_changed(slot);
                        match slot.kind {
                            FileKind::Avi => self.animation_job("Erasing...", AnimationJob::Erase(slot)),
                            // Also keeps the list of the images right
                            FileKind::Jpeg => {
                                self.own.forget_panel();
                                self.erase(slot.number);
                            }
                        }
                    }
                    if button(ui, "Cancel", None) {
                        self.own.erase = None;
                    }
                });
            });
    }
}

/// Converts into `dir` and reads the result. `Err(None)`: cancelled
fn convert(
    input: &Path,
    dir: &Path,
    options: &Options,
    progress: &mut dyn FnMut(String) -> bool,
) -> Result<OwnFile, Option<String>> {
    let extension = input.extension().unwrap_or_default().to_ascii_lowercase();
    // A GIF is taken for an animation.
    let picture = extension != "gif" && PICTURES.iter().any(|p| extension == *p);
    let name = format!("converted-{}.{}", std::process::id(), if picture { "jpg" } else { "avi" });
    std::fs::create_dir_all(dir).map_err(|e| Some(format!("{}: {e}", dir.display())))?;
    let output = dir.join(name);
    let result = if picture {
        convert_picture(input, &output, options)
    } else {
        convert_video(input, &output, options, &mut |attempt| progress(attempt.to_string()))
    };
    let file = match result {
        Ok(_) => OwnFile::open(&output, &options.limits).map_err(Some),
        Err(ConvertError::Cancelled) => Err(None),
        Err(e) => Err(Some(e.to_string())),
    };
    // It is in memory now, and an upload keeps a copy.
    let _ = std::fs::remove_file(&output);
    file.map(|file| OwnFile { title: file_name(input), ..file })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::{start_device, Events};
    use std::sync::mpsc::Receiver;
    use x870e_lcd_core::LcdModel;

    /// A new directory that is deleted at the end, also when the test fails
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("x870e-gui-{name}-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn until<T>(rx: &Receiver<Event>, mut wanted: impl FnMut(Event) -> Option<T>) -> T {
        loop {
            let event = rx.recv_timeout(Duration::from_secs(20)).expect("an event");
            if let Some(found) = wanted(event) {
                return found;
            }
        }
    }

    #[test]
    fn the_demo_takes_an_upload_and_a_cancel() {
        let file = OwnFile::made_up().unwrap();
        assert_eq!((file.info.fps, file.info.frames), (12, 24));
        let Own::Movie(movie) = &file.shown else { panic!("not a movie") };
        assert_eq!(movie.index_at(Duration::from_secs(1)), 12);

        let (events, rx) = Events::new(&egui::Context::default());
        let commands = start_device(events, Some(LcdModel::Extreme));
        let send = |job, cancel| commands.send(Command::Animation(job, Arc::new(AtomicBool::new(cancel)))).unwrap();
        let upload = |slot| AnimationJob::Upload {
            slot: Slot::avi(slot),
            title: "a".into(),
            data: file.data.clone(),
            place: Place::Behind(x870e_lcd_core::HwLayout::Triple, 2),
            save: false,
            file: 7,
        };
        send(upload(1), true);
        let error = until(&rx, |e| if let Event::JobFailed(e) = e { Some(e) } else { None });
        assert_eq!(error, "Cancelled");
        send(upload(2), false);
        let mut progress = 0;
        let info = until(&rx, |e| match e {
            Event::Progress(_) => { progress += 1; None }
            Event::AnimationInfo(info) => info.ok(),
            _ => None,
        });
        assert!(progress > 10);
        assert!(info.storage.is_filled(Slot::avi(2)) && !info.storage.is_filled(Slot::avi(1)));
        assert_eq!((info.state.load, info.state.choice.background), (LoadState::Ready, Some(Slot::avi(2))));
        let shown = until(&rx, |e| if let Event::AnimationDone { shown, .. } = e { shown } else { None });
        assert_eq!((shown.slot, shown.file), (Slot::avi(2), 7));
    }

    #[test]
    fn a_look_at_a_slot_does_not_change_the_file_for_the_upload() {
        let ctx = egui::Context::default();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx), Some(LcdModel::Extreme), None);
        let file = |title: &str| {
            static MOVIE: std::sync::OnceLock<Arc<Vec<u8>>> = std::sync::OnceLock::new();
            let data = MOVIE.get_or_init(|| OwnFile::made_up().unwrap().data);
            OwnFile::new(title.into(), data.to_vec(), &Limits::default()).unwrap()
        };
        let titles = |app: &App| {
            let title = |f: Option<&OwnFile>| f.map(|f| f.title.clone()).unwrap_or_default();
            (title(app.own.file.as_ref()), title(app.own.to_upload()))
        };
        let expect = |shown: &str, upload: &str| (shown.to_string(), upload.to_string());
        app.use_own(file("mine"));
        for (n, title) in [(4, "old 4"), (5, "old 5")] {
            app.own.slot = Slot::avi(n);
            app.slot_loaded(Slot::avi(n), file(title));
            assert_eq!(titles(&app), expect(title, "mine"));
            assert_eq!(app.own.file_slot, Some(Slot::avi(n)));
        }
        app.slot_loaded(Slot::avi(4), file("late"));
        assert_eq!(titles(&app), expect("old 5", "mine"));
        // A slot without a copy
        app.own.slot = Slot::avi(6);
        app.preview_slot(Slot::avi(6));
        assert_eq!((titles(&app), app.own.file_slot), (expect("mine", "mine"), None));

        // The upload brings it back into the preview.
        app.slot_loaded(Slot::avi(6), file("old 6"));
        app.upload_own();
        assert_eq!(titles(&app), expect("mine", "mine"));
        // Also after an upload it is still the user's file.
        app.own.file_slot = Some(Slot::avi(6));
        app.own.slot = Slot::avi(4);
        app.slot_loaded(Slot::avi(4), file("old 4"));
        assert_eq!(titles(&app), expect("old 4", "mine"));

        app.use_own(file("new"));
        assert_eq!(titles(&app), expect("new", "new"));
        app.slot_loaded(Slot::avi(4), file("old 4"));
        app.own_loaded("bad".into(), Err("bad".into()));
        assert_eq!(titles(&app), expect("", ""));
    }

    #[test]
    fn only_the_file_of_the_slot_is_known() {
        let mut own = OwnState::new(true);
        (own.file, own.number) = (Some(OwnFile::made_up().unwrap()), 3);
        assert_eq!(own.number_in(Slot::avi(2)), UNKNOWN_FILE, "a file of this computer");
        own.file_slot = Some(Slot::avi(2));
        assert_eq!((own.number_in(Slot::avi(2)), own.number_in(Slot::avi(4))), (3, UNKNOWN_FILE));
        own.behind = true;
        own.on_panel = Some(own.number_in(Slot::avi(2)));
        assert!(!own.background_differs());
        own.on_panel = Some(own.number_in(Slot::avi(4)));
        assert!(own.background_differs());
        own.slot_changed(Slot::avi(2));
        assert_eq!(own.number_in(Slot::avi(2)), UNKNOWN_FILE);
    }

    #[test]
    fn a_new_connection_does_not_keep_the_old_background() {
        use x870e_lcd_core::animation::Animations;
        use x870e_lcd_core::animation_model::PanelModel;
        let info = |background| {
            let mut model = PanelModel::new(|_| {});
            let mut panel = Animations::connect(&mut model).unwrap();
            let mut state = panel.state().unwrap();
            state.choice.background = background;
            Ok(AnimationInfo { capabilities: panel.capabilities, state, storage: panel.storage().unwrap() })
        };
        let mut own = OwnState::new(true);
        (own.file, own.number, own.behind) = (Some(OwnFile::made_up().unwrap()), 3, true);
        for (background, on_panel) in [(None, None), (Some(Slot::avi(2)), Some(UNKNOWN_FILE))] {
            (own.on_panel, own.file_slot) = (Some(3), Some(Slot::avi(2)));
            own.set_info(info(Some(Slot::avi(2))));
            assert!(!own.background_differs(), "the same connection");
            own.forget_panel();
            own.set_info(info(background));
            assert_eq!((own.on_panel, own.file_slot), (on_panel, None));
            assert!(own.background_differs());
        }
    }

    #[test]
    fn the_copy_of_a_picture_can_be_sent_again() {
        let dir = TempDir::new("copy");
        let path = dir.0.join("a.jpg");
        image::RgbImage::from_pixel(720, 1280, image::Rgb([200, 40, 90])).save(&path).unwrap();
        assert!(OwnFile::open(&path, &Limits::default()).is_err(), "not in the panel's form");
        let file = OwnFile::open_copy(&path, FileKind::Jpeg, &Limits::default());
        assert_eq!(file.unwrap().info.kind, FileKind::Jpeg);
    }

    #[test]
    fn a_glacial_is_refused() {
        let (events, rx) = Events::new(&egui::Context::default());
        let commands = start_device(events, Some(LcdModel::Glacial));
        commands.send(Command::Animation(AnimationJob::Look, Arc::default())).unwrap();
        let error = until(&rx, |e| if let Event::AnimationInfo(i) = e { i.err() } else { None });
        assert!(error.contains("Glacial"), "{error}");
        commands.send(Command::Animation(AnimationJob::Power { running: Some(1), standby: None, save: true, file: 1 }, Arc::default())).unwrap();
        until(&rx, |e| if let Event::JobFailed(e) = e { Some(e) } else { None });
    }

    #[test]
    fn a_file_that_is_too_big_is_not_read_to_its_end() {
        let dir = TempDir::new("big");
        let path = dir.0.join("a");
        let limits = Limits::default();
        for (start, problem) in [(&b"RIFF"[..], "takes at most"), (b"\0\0\0\x20ftyp", "neither")] {
            std::fs::write(&path, start).unwrap();
            // Without contents on the disk
            std::fs::File::options().write(true).open(&path).unwrap().set_len(1 << 40).unwrap();
            let error = OwnFile::open(&path, &limits).err().unwrap();
            assert!(error.contains(problem), "{error}");
        }
    }
}
