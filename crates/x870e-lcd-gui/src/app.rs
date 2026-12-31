//! The window: its state, the header and the preview. The tabs are in `tabs.rs`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText, Vec2};
use image::RgbImage;

use x870e_lcd_assets::{pack, packs_dir, roles, PackInfo, Skin};
use x870e_lcd_core::animation::{FileKind, Slot};
use x870e_lcd_core::{
    process_image, DisplayMode, FitMode, HwLayout, LcdModel, SensorMetric, SlotCatalog,
    TelemetrySnapshot,
};
use x870e_lcd_preview::{backlight_factor, Own, Screen};

use crate::animations::OwnState;
use crate::crop::CropWindow;
use crate::style;
use crate::worker::{self, AnimationJob, Command, Event, Events, Place, PreviewRequest, PreviewResult, Shown, WindowEvent};

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Tab {
    Display,
    Monitor,
    Images,
    Animations,
    Assets,
}

impl Tab {
    const ALL: [(Tab, &'static str); 5] = [
        (Tab::Display, "Display"),
        (Tab::Monitor, "Hardware Monitor"),
        (Tab::Images, "Images"),
        (Tab::Animations, "Your Animations"),
        (Tab::Assets, "Assets"),
    ];
}

/// Something the panel can show.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum View {
    Monitor(HwLayout, u8),
    Wallpaper(u8),
    Animation(u8),
    Slot(u8),
    /// The user's own file with this number, full screen
    Own(u32),
    /// The panel's own warning screen, with a made-up text. Preview only.
    Warning,
    Off,
}

impl View {
    pub fn name(self) -> String {
        match self {
            View::Monitor(layout, theme) => {
                format!("Hardware monitor: {}, theme {theme}", layout_name(layout))
            }
            View::Wallpaper(n) => format!("Factory wallpaper {n}"),
            View::Animation(n) => format!("Built-in animation {n}"),
            View::Slot(n) => format!("Custom image in slot {n}"),
            View::Own(_) => "Your animation".to_string(),
            View::Warning => "Warning screen (sample text)".to_string(),
            View::Off => "Screen off".to_string(),
        }
    }
}

pub fn layout_name(layout: HwLayout) -> &'static str {
    match layout {
        HwLayout::Single => "1 sensor",
        HwLayout::Dual => "2 sensors",
        HwLayout::Triple => "3 sensors",
        HwLayout::Multi => "5 sensors",
    }
}

/// Labels and values for the panel. If a temperature reaches `limit`, the hottest one
/// replaces the first slot.
pub fn slot_texts(
    metrics: &[SensorMetric],
    sensors: &TelemetrySnapshot,
    limit: Option<u32>,
) -> Vec<(String, String)> {
    let mut texts: Vec<_> = metrics
        .iter()
        .map(|m| m.format(sensors))
        .map(|(label, value)| (label.to_string(), value))
        .collect();
    if let (Some(first), Some(t)) = (texts.first_mut(), overheat(sensors, limit)) {
        *first = ("TEMP WARN".to_string(), format!("{t:.1}\u{2103} !"));
    }
    texts
}

/// The layouts of the preview and the assets that can be extracted are the Extreme's.
fn other_model_note(model: Option<LcdModel>) -> Option<&'static str> {
    match model? {
        LcdModel::Extreme => None,
        LcdModel::Glacial => Some(
            "The preview is made after the panel of the X870E Extreme, and so are extracted assets. The \
             wallpapers, animations, themes and fonts of your Glacial can look different.",
        ),
    }
}

/// The hottest temperature, if it has reached the limit.
pub fn overheat(sensors: &TelemetrySnapshot, limit: Option<u32>) -> Option<f32> {
    let hottest = [sensors.cpu_temp_c, sensors.gpu_temp_c].into_iter().flatten().reduce(f32::max)?;
    (hottest >= limit? as f32).then_some(hottest)
}

#[derive(PartialEq, Clone)]
pub enum Connection {
    Connecting,
    Connected(LcdModel),
    Disconnected(String),
}

/// An image of the selected pack, for the Assets tab.
pub struct GalleryImage {
    pub name: String,
    /// Small picture and the size of the original, or why it cannot be read.
    pub picture: Result<(egui::TextureHandle, [u32; 2]), String>,
}

impl GalleryImage {
    fn new(ctx: &egui::Context, item: worker::GalleryItem) -> Self {
        let picture = item.picture.map(|(small, size)| {
            (ctx.load_texture(format!("gallery_{}", item.name), small, Default::default()), size)
        });
        Self { name: item.name, picture }
    }
}

pub struct Message {
    pub text: String,
    pub color: Color32,
}

/// What the preview was last drawn from.
#[derive(PartialEq, Clone)]
struct PreviewKey {
    view: View,
    texts: Vec<(String, String)>,
    size: [u32; 2],
    skin: *const Skin,
    frame: usize,
    pictures: u64,
    own: (u32, bool),
}

pub struct App {
    pub demo: bool,
    pub connection: Connection,
    /// The last panel that was connected
    model: Option<LcdModel>,
    commands: Sender<Command>,
    pub events: Events,
    event_rx: Receiver<Event>,

    tab: Tab,
    pub message: Option<Message>,

    pub brightness: u8,
    pub standby: bool,
    pub warning_enabled: bool,
    pub warning_limit: u32,

    pub layout: HwLayout,
    /// Theme of the layouts that have a choice; five sensors always use theme 3.
    pub free_theme: u8,
    pub metrics: [SensorMetric; 5],
    pub sensors: TelemetrySnapshot,
    pub live: bool,
    /// What the panel's monitor got last
    sent_texts: Vec<(String, String)>,
    live_flag: Arc<AtomicBool>,

    pub wallpaper: u8,
    pub animation: u8,
    pub slot: u8,

    /// What the user looks at, and what the tool last sent to the panel.
    pub view: View,
    pub on_panel: Option<View>,
    before_off: Option<View>,
    /// The slot of the user's animation that the panel showed last over the full screen
    own_slot: Option<Slot>,

    pub catalog: SlotCatalog,
    pub thumbnails: HashMap<u8, Option<egui::TextureHandle>>,
    pub pictures: HashMap<u8, Option<Arc<RgbImage>>>,
    pictures_changed: u64,
    pub advanced: bool,
    pub delete_confirm: Option<u8>,
    pub fit: FitMode,
    pub quality: u8,
    pub image_path: Option<PathBuf>,
    pub crop: Option<CropWindow>,
    /// Counts the pictures for the crop window: only the last one that was asked for is used.
    image_request: u64,
    /// An upload or erase is running.
    pub busy: bool,
    /// That job is one of the animations, which can be cancelled.
    pub animation_running: bool,
    pub progress: Option<String>,

    pub own: OwnState,

    pub packs: Vec<PackInfo>,
    pub pack: Option<String>,
    pub skin: Arc<Skin>,
    pub skin_loading: bool,
    /// Counts the requests for a pack: only the answer to the last one is used.
    skin_request: u64,
    /// All images of the selected pack
    pub gallery: Vec<GalleryImage>,
    pub firmware_path: Option<PathBuf>,
    pub preload_path: Option<PathBuf>,
    pub mb_manager_path: Option<PathBuf>,
    pub pack_name: String,
    pub pack_overwrite: bool,
    pub extracting: bool,
    pub packs_dir: PathBuf,
    /// The pack that is being loaded was chosen by the user: remember it once it is loaded.
    remember_pack: bool,

    preview_tx: Sender<PreviewRequest>,
    preview_rx: Receiver<PreviewResult>,
    preview_running: bool,
    preview_key: Option<PreviewKey>,
    preview_texture: Option<egui::TextureHandle>,
    preview_notes: Vec<String>,
    view_since: Instant,

    screenshots: Option<Screenshots>,
}

/// Demo mode only: saves pictures of the tabs and the crop window, then closes the program.
struct Screenshots {
    dir: PathBuf,
    tab: usize,
    since: Instant,
    asked: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, demo: Option<LcdModel>, screenshots: Option<PathBuf>) -> Self {
        let ctx = &cc.egui_ctx;
        style::apply(ctx);
        let (events, event_rx) = Events::new(ctx);
        let commands = worker::start_device(events.clone(), demo);
        let demo = demo.is_some();
        let live_flag = Arc::new(AtomicBool::new(false));
        worker::start_sensors(events.clone(), live_flag.clone(), demo);
        let (preview_tx, preview_rx) = worker::start_preview(ctx.clone());

        let mut app = Self {
            demo,
            connection: Connection::Connecting,
            model: None,
            commands,
            events,
            event_rx,
            tab: Tab::Display,
            message: None,
            brightness: 100,
            standby: false,
            warning_enabled: false,
            warning_limit: 75,
            layout: HwLayout::Triple,
            free_theme: 2,
            metrics: [
                SensorMetric::CpuTemp,
                SensorMetric::GpuTemp,
                SensorMetric::RamUsage,
                SensorMetric::CpuUsage,
                SensorMetric::CpuFreq,
            ],
            sensors: TelemetrySnapshot::default(),
            live: false,
            sent_texts: Vec::new(),
            live_flag,
            wallpaper: 0,
            animation: 0,
            slot: 0,
            view: View::Monitor(HwLayout::Triple, 2),
            on_panel: None,
            before_off: None,
            own_slot: None,
            catalog: if demo { SlotCatalog::default() } else { SlotCatalog::load() },
            thumbnails: HashMap::new(),
            pictures: HashMap::new(),
            pictures_changed: 0,
            advanced: false,
            delete_confirm: None,
            fit: FitMode::Cover,
            quality: 92,
            image_path: None,
            crop: None,
            image_request: 0,
            busy: false,
            animation_running: false,
            progress: None,
            own: OwnState::new(demo),
            packs: Vec::new(),
            pack: None,
            skin: Arc::new(Skin::built_in()),
            skin_loading: false,
            skin_request: 0,
            gallery: Vec::new(),
            firmware_path: None,
            preload_path: None,
            mb_manager_path: None,
            pack_name: "firmware".to_string(),
            pack_overwrite: false,
            extracting: false,
            packs_dir: packs_dir(),
            remember_pack: false,
            preview_tx,
            preview_rx,
            preview_running: false,
            preview_key: None,
            preview_texture: None,
            preview_notes: Vec::new(),
            view_since: Instant::now(),
            screenshots: screenshots.filter(|_| demo).map(|dir| Screenshots {
                dir,
                tab: 0,
                since: Instant::now(),
                asked: false,
            }),
        };
        app.send(Command::Connect);
        app.packs = x870e_lcd_assets::list_packs(&packs_dir());
        if let Some(id) = pack::selected_pack(&packs_dir()) {
            app.load_pack(Some(id));
        }
        app
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn reconnect(&mut self) {
        self.connection = Connection::Connecting;
        self.send(Command::Connect);
    }

    /// Why something that needs the panel cannot be done now.
    pub fn blocked(&self) -> Option<&'static str> {
        match self.connection {
            Connection::Connected(_) if self.busy => Some("Wait until the panel has finished the last job"),
            Connection::Connected(_) => None,
            Connection::Connecting => Some("Connecting to the panel..."),
            Connection::Disconnected(_) => Some("The panel is not connected: press Reconnect at the top"),
        }
    }

    /// Says that the factory pictures of the preview are not those of this panel.
    pub fn other_model_note(&self, ui: &mut egui::Ui) {
        if let Some(text) = other_model_note(self.model) {
            style::note(ui, text, style::AMBER);
        }
    }

    pub fn theme(&self) -> u8 {
        if self.layout == HwLayout::Multi { 3 } else { self.free_theme }
    }

    pub fn monitor_view(&self) -> View {
        View::Monitor(self.layout, self.theme())
    }

    fn warning_limit(&self) -> Option<u32> {
        self.warning_enabled.then_some(self.warning_limit)
    }

    fn texts(&self, layout: HwLayout) -> Vec<(String, String)> {
        slot_texts(&self.metrics[..layout.slot_count()], &self.sensors, self.warning_limit())
    }

    fn send_texts(&mut self, layout: HwLayout) {
        self.sent_texts = self.texts(layout);
        self.send(Command::Telemetry(self.sent_texts.clone()));
    }

    pub fn is_overheated(&self) -> bool {
        overheat(&self.sensors, self.warning_limit()).is_some()
    }

    /// Shows a view in the preview only.
    pub fn look_at(&mut self, view: View) {
        if self.view != view {
            self.view = view;
            self.view_since = Instant::now();
        }
    }

    /// Shows a view in the preview from its beginning.
    pub fn look_again(&mut self, view: View) {
        self.view = view;
        self.view_since = Instant::now();
    }

    /// Sends a view to the panel.
    pub fn show(&mut self, view: View) {
        self.look_at(view);
        match view {
            View::Monitor(layout, theme) => {
                self.send(Command::Monitor { layout, theme });
                self.send_texts(layout);
            }
            View::Wallpaper(n) => self.send(Command::Mode(DisplayMode::DefaultWallpaper(n))),
            View::Animation(n) => self.send(Command::Mode(DisplayMode::Animation(n))),
            View::Slot(n) => self.send(Command::Mode(DisplayMode::CustomSlot(n))),
            // Only the tab of the animations can show it, because it knows the slot.
            View::Own(_) => return,
            // The tool has no command for it.
            View::Warning => return,
            View::Off => {
                // Off twice still comes back to the view before the first.
                if self.on_panel != Some(View::Off) {
                    self.before_off = self.on_panel;
                }
                self.send(Command::Mode(DisplayMode::Off));
            }
        }
        self.on_panel = Some(view);
        if !matches!(view, View::Monitor(..)) {
            self.set_live(false);
        }
    }

    pub fn turn_on(&mut self) {
        // Only once: if it cannot be shown any more, the next try shows the monitor.
        match (self.before_off.take(), self.own_slot) {
            (Some(view @ View::Own(file)), Some(slot)) => {
                self.look_at(view);
                let job = AnimationJob::Show { slot, place: Place::FullScreen, save: false, file };
                self.animation_job("Showing it...", job);
            }
            (Some(View::Own(_)) | None, _) => self.show(self.monitor_view()),
            (Some(view), _) => self.show(view),
        }
    }

    pub fn set_live(&mut self, live: bool) {
        self.live = live;
        self.live_flag.store(live, Ordering::Relaxed);
    }

    /// The panel stores the brightness in its flash each time, so call this once per change.
    pub fn send_brightness(&self) {
        self.send(Command::DisplayOptions { brightness: Some(self.brightness), standby: None });
    }

    /// Prepares a picture off the window's thread and uploads it.
    pub fn upload(
        &mut self,
        slot: u8,
        title: String,
        quality: u8,
        picture: impl FnOnce() -> Result<RgbImage, String> + Send + 'static,
    ) {
        self.start_job("Preparing the picture...".to_string());
        self.slot = slot;
        let (commands, events) = (self.commands.clone(), self.events.clone());
        std::thread::spawn(move || match picture() {
            Ok(picture) => {
                let upload = worker::Upload { slot, title, picture, quality };
                let _ = commands.send(Command::Upload(upload));
            }
            Err(e) => events.send(Event::JobFailed(e)),
        });
    }

    pub fn upload_file(&mut self, path: PathBuf) {
        let fit = self.fit;
        let title = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        self.upload(self.slot, title, self.quality, move || match image::open(&path) {
            Ok(image) => Ok(process_image(&image, fit)),
            Err(e) => Err(format!("{} cannot be read: {e}", path.display())),
        });
    }

    pub fn erase(&mut self, slot: u8) {
        self.start_job(format!("Erasing slot {slot}..."));
        self.send(Command::Erase(slot));
    }

    pub fn start_job(&mut self, text: String) {
        self.busy = true;
        self.animation_running = false;
        self.progress = Some(text);
        self.message = None;
    }

    pub fn open_image(&mut self, path: PathBuf, slot: u8) {
        self.image_path = Some(path.clone());
        self.image_request += 1;
        let number = self.image_request;
        self.events.run(move || worker::load_image(&path, slot, number));
    }

    pub fn pick_image(&self, slot: u8) {
        self.events.run(move || {
            let types = ["png", "jpg", "jpeg", "webp", "bmp", "gif"];
            match rfd::FileDialog::new().add_filter("Images", &types).pick_file() {
                Some(path) => WindowEvent::ImagePicked { path, slot },
                None => WindowEvent::Nothing(None),
            }
        });
    }

    /// Selects a pack, or the built-in assets, and remembers it if it can be used.
    pub fn select_pack(&mut self, id: Option<String>) {
        self.load_pack(id);
        self.remember_pack = !self.demo;
    }

    pub fn load_pack(&mut self, id: Option<String>) {
        self.remember_pack = false;
        let dir = self.packs_dir.clone();
        self.skin_loading = true;
        self.skin_request += 1;
        let number = self.skin_request;
        self.events.run(move || {
            let skin = match &id {
                Some(id) => worker::read_pack(&dir.join(id), |pack| (Arc::new(Skin::from_pack(pack)), worker::load_gallery(pack)))
                    .map_err(|e| format!("The pack \"{id}\" cannot be used: {e}")),
                None => Ok((Arc::new(Skin::built_in()), Vec::new())),
            };
            WindowEvent::SkinLoaded { number, id, skin }
        });
    }

    pub fn say(&mut self, text: impl Into<String>) {
        self.message = Some(Message { text: text.into(), color: style::GREEN });
    }

    pub fn fail(&mut self, text: impl Into<String>) {
        self.message = Some(Message { text: text.into(), color: style::ERROR });
    }

    fn reload_catalog(&mut self, slot: u8) {
        if !self.demo {
            self.catalog = SlotCatalog::load();
        }
        self.thumbnails.remove(&slot);
        self.pictures.remove(&slot);
        self.pictures_changed += 1;
    }

    /// The slot has another file now, or none. The real list is read again instead.
    fn forget_demo_entry(&mut self, slot: u8) {
        if self.demo {
            self.catalog.slots.remove(&slot);
        }
    }

    /// The image of a slot, as far as this computer knows it.
    fn slot_picture(&mut self, slot: u8) -> Option<Arc<RgbImage>> {
        let (catalog, demo) = (&self.catalog, self.demo);
        let load = || {
            if demo || !catalog.is_occupied(slot) {
                return None;
            }
            // Images uploaded with older versions have a small thumbnail only.
            let paths = [catalog.picture_path(slot), catalog.thumbnail_path(slot)];
            let image = paths.iter().find_map(|path| image::open(path).ok())?;
            Some(Arc::new(image.into_rgb8()))
        };
        self.pictures.entry(slot).or_insert_with(load).clone()
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                Event::Connected(model) => {
                    self.connection = Connection::Connected(model);
                    self.own.forget_panel();
                    self.model = Some(model);
                }
                Event::DisplayOptions(options) => {
                    (self.brightness, self.standby) = (options.brightness(), options.standby());
                }
                Event::Disconnected(error) => {
                    self.connection = Connection::Disconnected(error);
                    self.on_panel = None;
                    self.set_live(false);
                }
                Event::Failed(error) => self.fail(error),
                Event::Sensors(sensors) => {
                    self.sensors = sensors;
                    if let (true, None, Some(View::Monitor(layout, _))) =
                        (self.live, self.blocked(), self.on_panel)
                    {
                        self.send_texts(layout);
                    }
                }
                Event::Progress(text) => self.progress = Some(text),
                Event::JobFailed(error) => {
                    self.busy = false;
                    self.progress = None;
                    self.fail(error);
                }
                Event::PreloadCopied(path) => {
                    self.busy = false;
                    self.progress = None;
                    self.say(format!("The preload image is in {}, and its checksum is right.", path.display()));
                    self.preload_path = Some(path);
                }
                Event::Uploaded { entry, picture } => {
                    let slot = entry.slot;
                    self.busy = false;
                    self.progress = None;
                    self.own.slot_changed(Slot::jpeg(slot));
                    self.reload_catalog(slot);
                    if self.demo {
                        // Only in memory: the files belong to the real panel.
                        self.catalog.slots.insert(slot, entry);
                    }
                    self.pictures.insert(slot, Some(picture));
                    self.own.ask_again();
                    self.set_live(false);
                    self.look_at(View::Slot(slot));
                    self.on_panel = Some(View::Slot(slot));
                    self.say(format!("The image is in slot {slot} and on the panel."));
                }
                Event::Erased { slot } => {
                    self.busy = false;
                    self.progress = None;
                    self.own.slot_changed(Slot::jpeg(slot));
                    self.forget_demo_entry(slot);
                    self.reload_catalog(slot);
                    self.own.ask_again();
                    self.set_live(false);
                    self.look_at(View::Wallpaper(0));
                    self.on_panel = Some(View::Wallpaper(0));
                    self.say(format!("Slot {slot} is empty. The panel shows factory wallpaper 0."));
                }
                Event::SlotChanged(slot) => {
                    self.own.slot_changed(slot);
                    if slot.kind == FileKind::Jpeg {
                        self.forget_demo_entry(slot.number);
                        self.reload_catalog(slot.number);
                    }
                    if !self.demo {
                        self.own.reload_names();
                    }
                }
                Event::ScreenUnknown => {
                    self.on_panel = None;
                    self.own.on_panel = Some(worker::UNKNOWN_FILE);
                }
                Event::AnimationInfo(info) => self.own.set_info(info),
                Event::AnimationDone { text, warning, shown } => {
                    self.busy = false;
                    self.progress = None;
                    if !self.demo {
                        self.own.reload_names();
                        self.catalog = SlotCatalog::load();
                        if let Some(Shown { slot: Slot { kind: FileKind::Jpeg, number }, .. }) = shown {
                            self.reload_catalog(number);
                        }
                    }
                    if let Some(Shown { slot, .. }) = shown.filter(|s| s.file == self.own.number) {
                        self.own.file_slot = Some(slot);
                    }
                    match shown {
                        Some(Shown { place: Place::Behind(layout, _), file, .. }) => {
                            self.own.on_panel = Some(file);
                            // The monitor is shown anew and needs its values, as in `show`.
                            self.send_texts(layout);
                        }
                        // `AnimationInfo` came before and told about the background.
                        Some(Shown { place: Place::FullScreen, .. }) | None => {}
                    }
                    self.on_panel = match shown {
                        Some(Shown { place: Place::FullScreen, file, slot }) => {
                            self.own_slot = Some(slot);
                            Some(View::Own(file))
                        }
                        Some(Shown { place: Place::Behind(layout, theme), .. }) => Some(View::Monitor(layout, theme)),
                        None => self.on_panel,
                    };
                    match warning {
                        Some(warning) => self.fail(format!("{text} {warning}")),
                        None => self.say(text),
                    }
                }
                Event::Window(event) => self.handle_window_event(event, ctx),
            }
        }
    }

    fn handle_window_event(&mut self, event: WindowEvent, ctx: &egui::Context) {
        match event {
            WindowEvent::ImagePicked { path, slot } => self.open_image(path, slot),
            WindowEvent::ImageLoaded { number, .. } if number != self.image_request => {}
            WindowEvent::ImageLoaded { name, slot, image, shown, .. } => {
                self.crop = Some(CropWindow::new(ctx, name, slot, image, shown, self.quality));
            }
            WindowEvent::CropPreview { of, image, kilobytes } => {
                if let Some(crop) = &mut self.crop {
                    crop.set_preview(ctx, &of, image, kilobytes);
                }
            }
            WindowEvent::FirmwarePicked(path) => self.firmware_path = Some(path),
            WindowEvent::PreloadPicked(path) => self.preload_path = Some(path),
            WindowEvent::PreloadTargetPicked(path) => match self.blocked() {
                Some(reason) => self.fail(reason),
                None => {
                    self.start_job("Copying the preload image...".into());
                    self.send(Command::CopyPreload(path));
                }
            },
            WindowEvent::MbManagerPicked(path) => self.mb_manager_path = Some(path),
            WindowEvent::OwnPicked(path) => self.open_own(path),
            WindowEvent::OwnLoaded { path, file } => self.own_loaded(path, file),
            WindowEvent::SlotLoaded(slot, file) => {
                self.slot_loaded(slot, file);
            }
            WindowEvent::Converting(text) => self.own.conversion = text,
            WindowEvent::Converted(result) => {
                // Cancel can be pressed when the conversion is just done. A made-up file is none.
                let cancelled = self.own.converting && self.own.cancel_conversion.load(Ordering::Relaxed);
                (self.own.converting, self.own.loading) = (false, false);
                match result {
                    Ok(_) if cancelled => self.say("Cancelled."),
                    Ok(file) => self.use_own(file),
                    Err(Some(error)) => self.fail(error),
                    Err(None) => self.say("Cancelled."),
                }
            }
            WindowEvent::Extracted(result) => {
                self.extracting = false;
                self.packs = x870e_lcd_assets::list_packs(&self.packs_dir);
                match result {
                    Ok(done) => {
                        self.say(format!(
                            "Extracted {} images, {} fonts and {} animations from firmware {}.",
                            done.images, done.fonts, done.animations, done.firmware
                        ));
                        self.pack_overwrite = false;
                        let id = done.path.file_name().map(|n| n.to_string_lossy().into_owned());
                        self.select_pack(id);
                    }
                    Err(error) => self.fail(error),
                }
            }
            WindowEvent::SkinLoaded { number, .. } if number != self.skin_request => {}
            WindowEvent::SkinLoaded { id, skin, .. } => {
                self.skin_loading = false;
                match skin {
                    Ok((skin, gallery)) => {
                        self.skin = skin;
                        self.gallery = gallery.into_iter().map(|item| GalleryImage::new(ctx, item)).collect();
                        self.pack = id;
                        if self.remember_pack {
                            if let Err(e) = pack::select_pack(&self.packs_dir, self.pack.as_deref()) {
                                self.fail(format!("The selection cannot be saved: {e}"));
                            }
                        }
                    }
                    Err(error) => self.fail(error),
                }
            }
            WindowEvent::Nothing(Some(error)) => self.fail(error),
            WindowEvent::Nothing(None) => {}
        }
    }

    /// Opens the first image that was dropped on the window.
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let Some(file) = ctx.input(|i| i.raw.dropped_files.first().cloned()) else { return };
        let slot = self.catalog.next_free_slot().unwrap_or(self.slot);
        self.tab = Tab::Images;
        if let Some(path) = file.path {
            self.open_image(path, slot);
        }
    }

    fn header(&mut self, ctx: &egui::Context) {
        let frame = egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(12, 8))
            .fill(Color32::from_rgb(16, 16, 22));
        egui::TopBottomPanel::top("header").frame(frame).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let bar = egui::Rect::from_min_size(ui.cursor().min, Vec2::new(3.0, 26.0));
                ui.painter().rect_filled(bar, 1.0, style::RED);
                ui.add_space(10.0);
                let title = RichText::new("ROG X870E LCD TOOL").color(style::RED).strong().size(17.0);
                ui.heading(title);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (text, color) = match self.connection {
                        Connection::Connected(model) if self.demo => {
                            (format!("Demo, no panel ({})", model.display_name()), style::AMBER)
                        },
                        Connection::Connected(model) => {
                            (format!("Connected ({})", model.display_name()), style::GREEN)
                        },
                        Connection::Connecting => ("Connecting...".to_string(), style::AMBER),
                        Connection::Disconnected(_) => ("Not connected".to_string(), style::ERROR),
                    };
                    style::status(ui, &text, color);
                    if matches!(self.connection, Connection::Disconnected(_)) {
                        ui.add_space(6.0);
                        if style::button(ui, "Reconnect", None) {
                            self.reconnect();
                        }
                    }
                });
            });
            if let Connection::Disconnected(error) = &self.connection {
                ui.add_space(4.0);
                style::note(ui, error, style::AMBER);
            }
        });
    }

    fn status_bar(&mut self, ctx: &egui::Context) {
        if self.message.is_none() && self.progress.is_none() && !self.own.converting {
            return;
        }
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if let Some(progress) = &self.progress {
                    ui.spinner();
                    ui.label(progress);
                    if self.busy && self.animation_running && style::button(ui, "Cancel", None) {
                        self.own.cancel_job.store(true, Ordering::Relaxed);
                    }
                }
                if self.own.converting {
                    ui.spinner();
                    ui.label(&self.own.conversion);
                    let text = if self.progress.is_some() { "Cancel the conversion" } else { "Cancel" };
                    if style::button(ui, text, None) {
                        self.own.cancel_conversion.store(true, Ordering::Relaxed);
                    }
                }
                if self.progress.is_some() || self.own.converting {
                    return;
                }
                if let Some(message) = &self.message {
                    let text = RichText::new(&message.text).color(message.color);
                    let close = ui.small_button("✕").on_hover_text("Close this message").clicked();
                    ui.add(egui::Label::new(text).wrap());
                    if close {
                        self.message = None;
                    }
                }
            });
            ui.add_space(4.0);
        });
    }

    fn preview_panel(&mut self, ctx: &egui::Context) {
        let frame = egui::Frame::new()
            .fill(style::PANEL)
            .inner_margin(egui::Margin::symmetric(12, 10));
        egui::SidePanel::left("preview")
            .resizable(true)
            .default_width(300.0)
            .width_range(200.0..=520.0)
            .frame(frame)
            .show(ctx, |ui| {
                // Room for the text below the picture
                let space = Vec2::new(ui.available_width(), (ui.available_height() - 130.0).max(160.0));
                let width = space.x.min(space.y * 9.0 / 16.0).floor();
                let size = Vec2::new(width, (width * 16.0 / 9.0).floor());
                self.update_preview(ctx, size);
                ui.vertical_centered(|ui| {
                    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                    ui.painter().rect_filled(rect, 0.0, Color32::BLACK);
                    if let Some(texture) = &self.preview_texture {
                        let off = self.view == View::Off;
                        let light = if off { 0.0 } else { backlight_factor(self.brightness) };
                        let tint = Color32::from_gray((light * 255.0).round() as u8);
                        let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
                        ui.painter().image(texture.id(), rect, uv, tint);
                    }
                    let edge = egui::Stroke::new(1.0_f32, style::EDGE);
                    ui.painter().rect_stroke(rect, 0.0, edge, egui::StrokeKind::Outside);
                });
                ui.add_space(8.0);
                egui::ScrollArea::vertical().id_salt("preview_text").show(ui, |ui| self.preview_text(ui));
            });
    }

    /// Whether the preview has other values than the panel. Live updates soon make them equal.
    fn texts_are_old(&self) -> bool {
        matches!(self.view, View::Monitor(layout, _) if !self.live && self.texts(layout) != self.sent_texts)
    }

    fn preview_text(&self, ui: &mut egui::Ui) {
        ui.label(RichText::new(self.view.name()).strong());
        let other_background = matches!(self.view, View::Monitor(..)) && self.own.background_differs();
        if self.on_panel == Some(self.view) && other_background {
            style::note(ui, "On the panel, but with another background: see Your Animations", style::AMBER);
        } else if self.on_panel == Some(self.view) && self.texts_are_old() {
            style::note(ui, "On the panel, but with older values: the live updates are off", style::AMBER);
        } else if self.on_panel == Some(self.view) {
            let text = if self.live { "On the panel, updated live" } else { "On the panel" };
            style::note(ui, text, style::GREEN);
        } else if self.view == View::Warning {
            style::note(ui, "Preview only: this tool cannot show it on the panel", style::AMBER);
        } else {
            style::note(ui, "Preview only: press Show on panel to send it", style::AMBER);
        }
        if !matches!(self.view, View::Slot(_) | View::Own(_) | View::Off) {
            self.other_model_note(ui);
        }
        let source = match &self.skin.pack {
            Some(name) => format!("Assets: {name}"),
            None if other_model_note(self.model).is_some() => "Assets: built in (free)".to_string(),
            None => "Assets: built in (free). Extract the panel's own in the Assets tab.".to_string(),
        };
        style::hint(ui, source);
        for note in &self.preview_notes {
            style::hint(ui, note);
        }
    }

    /// Asks for a new picture if something visible has changed. The thread draws one
    /// picture at a time, so a slow one only lowers the frame rate.
    fn update_preview(&mut self, ctx: &egui::Context, size: Vec2) {
        while let Ok(result) = self.preview_rx.try_recv() {
            self.preview_running = false;
            self.preview_notes = result.notes;
            let options = egui::TextureOptions::LINEAR;
            match &mut self.preview_texture {
                Some(texture) => texture.set(result.image, options),
                None => {
                    self.preview_texture = Some(ctx.load_texture("preview", result.image, options));
                }
            }
        }
        let asset = match self.view {
            View::Monitor(_, theme) => Some(roles::theme(theme)),
            View::Wallpaper(n) => Some(roles::wallpaper(n)),
            View::Animation(n) => Some(roles::animation(n)),
            // As the renderer chooses it
            View::Warning if self.skin.is_from_pack(roles::WARNING_BACKGROUND) => {
                Some(roles::WARNING_BACKGROUND.to_string())
            }
            View::Warning => Some(roles::theme(4)),
            View::Slot(_) | View::Own(_) | View::Off => None,
        };
        let skin = self.skin.clone();
        let own = match self.view {
            View::Monitor(..) => self.own.background().cloned(),
            View::Own(_) => self.own.file.as_ref().map(|f| f.shown.clone()),
            _ => None,
        };
        let animation = match &own {
            Some(Own::Movie(movie)) => Some(movie.as_ref()),
            Some(Own::Picture(_)) => None,
            None => asset.and_then(|name| skin.animation(&name)),
        };
        let elapsed = self.view_since.elapsed();
        if let Some(animation) = animation {
            ctx.request_repaint_after(animation.until_next(elapsed).max(Duration::from_millis(16)));
        }
        let pixels = ctx.pixels_per_point();
        let texts = match self.view {
            View::Monitor(layout, _) => self.texts(layout),
            _ => Vec::new(),
        };
        let key = PreviewKey {
            view: self.view,
            texts: texts.clone(),
            size: [(size.x * pixels).round() as u32, (size.y * pixels).round() as u32],
            skin: Arc::as_ptr(&skin),
            frame: animation.map_or(0, |a| a.index_at(elapsed)),
            pictures: self.pictures_changed,
            own: (self.own.number, own.is_some()),
        };
        if self.preview_running || self.preview_key.as_ref() == Some(&key) {
            return;
        }
        let screen = match self.view {
            View::Monitor(layout, theme) => Screen::Monitor { layout, theme, slots: texts, background: own },
            View::Own(_) => own.map_or_else(|| Screen::Unknown("NO FILE".into()), Screen::Own),
            View::Wallpaper(n) => Screen::Wallpaper(n),
            View::Animation(n) => Screen::Animation(n),
            View::Warning => Screen::Warning {
                title: "CPU TEMP".to_string(),
                value: "95.5\u{2103}".to_string(),
            },
            View::Off => Screen::Off,
            View::Slot(n) => match self.slot_picture(n) {
                Some(picture) => Screen::Picture(picture),
                None => Screen::Unknown(format!("SLOT {n}\nno image known")),
            },
        };
        let request = PreviewRequest { screen, skin, elapsed, size: key.size };
        if self.preview_tx.send(request).is_ok() {
            self.preview_running = true;
            self.preview_key = Some(key);
        }
    }

    fn take_screenshots(&mut self, ctx: &egui::Context) {
        let Some(shots) = &mut self.screenshots else { return };
        let done = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = done {
            let [w, h] = image.size.map(|side| side as u32);
            let pixels = image.pixels.iter().flat_map(|p| p.to_array()).collect();
            let path = shots.dir.join(format!("tab-{}.png", shots.tab));
            let saved = image::RgbaImage::from_raw(w, h, pixels).map(|image| image.save(&path));
            if !matches!(saved, Some(Ok(()))) {
                tracing::error!("Cannot save {}", path.display());
            }
            shots.tab += 1;
            shots.since = Instant::now();
            shots.asked = false;
        }
        let mut wait = false;
        match shots.tab {
            step @ 0..=2 => self.tab = Tab::ALL[step].0,
            // an animation behind the monitor, then its upload, then full screen
            3 => {
                self.tab = Tab::Animations;
                if self.own.file.is_none() && !self.own.loading {
                    self.own.behind = true;
                    self.make_up_own();
                }
                wait = self.own.loading;
            }
            4 => {
                if self.on_panel.is_none() && !self.busy {
                    self.upload_own();
                }
            }
            5 => {
                self.own.behind = false;
                self.look_at(View::Own(self.own.number));
                wait = self.busy;
            }
            // the crop window with a made-up picture
            6 => {
                self.tab = Tab::Images;
                if self.crop.is_none() {
                    let gradient = RgbImage::from_fn(1600, 1000, |x, y| {
                        image::Rgb([(x / 7) as u8, (y / 4) as u8, ((x ^ y) & 128) as u8])
                    });
                    let shown = worker::color_image(&gradient);
                    let image = Arc::new(image::DynamicImage::ImageRgb8(gradient));
                    let name = "gradient.png".to_string();
                    self.crop = Some(CropWindow::new(ctx, name, 3, image, shown, self.quality));
                }
            }
            // the images of the selected pack and the warning screen
            7 => {
                self.crop = None;
                self.tab = Tab::Assets;
                self.look_at(View::Warning);
                wait = self.skin_loading;
            }
            // the smallest window
            8 => {
                self.tab = Tab::Assets;
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(740.0, 520.0)));
            }
            _ => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
        let Some(shots) = &mut self.screenshots else { return };
        if wait {
            shots.since = Instant::now();
        }
        if !shots.asked && shots.since.elapsed() > Duration::from_secs(2) {
            shots.asked = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        ctx.request_repaint_after(Duration::from_millis(100));
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events(ctx);
        self.handle_dropped_files(ctx);
        self.take_screenshots(ctx);

        self.header(ctx);
        self.status_bar(ctx);
        self.preview_panel(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (tab, name) in Tab::ALL {
                    let active = self.tab == tab;
                    let (fill, color) = if active {
                        (style::RED, Color32::WHITE)
                    } else {
                        (Color32::from_rgb(45, 45, 60), Color32::from_rgb(190, 190, 208))
                    };
                    let button = egui::Button::new(RichText::new(name).color(color))
                        .fill(fill)
                        .corner_radius(5.0)
                        .min_size(Vec2::new(0.0, 28.0));
                    if ui.add(button).clicked() {
                        self.tab = tab;
                    }
                }
            });
            ui.add_space(8.0);
            egui::ScrollArea::vertical().id_salt("tab").auto_shrink([false, false]).show(ui, |ui| {
                match self.tab {
                    Tab::Display => self.display_tab(ui),
                    Tab::Monitor => self.monitor_tab(ui),
                    Tab::Images => self.images_tab(ui),
                    Tab::Animations => self.animations_tab(ui),
                    Tab::Assets => self.assets_tab(ui),
                }
            });
        });
        self.crop_window(ctx);
        self.delete_window(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies that tab variants can be switched, compared, and formatted.
    #[test]
    fn test_active_tab_variants() {
        let tab = Tab::Display;
        assert_eq!(tab, Tab::Display);
        assert_ne!(tab, Tab::Monitor);
        assert_ne!(tab, Tab::Images);

        let copied = tab;
        assert_eq!(copied, Tab::Display);
        assert_eq!(format!("{tab:?}"), "Display");
    }

    #[test]
    fn only_a_glacial_gets_the_note_about_the_assets() {
        assert_eq!(other_model_note(None), None);
        assert_eq!(other_model_note(Some(LcdModel::Extreme)), None);
        assert!(other_model_note(Some(LcdModel::Glacial)).unwrap().contains("X870E Extreme"));
    }

    #[test]
    fn the_hottest_temperature_replaces_the_first_slot() {
        let mut sensors = TelemetrySnapshot::sample();
        sensors.cpu_temp_c = Some(60.0);
        sensors.gpu_temp_c = Some(80.0);
        let metrics = [SensorMetric::RamUsage, SensorMetric::GpuTemp];
        let texts = |limit| slot_texts(&metrics, &sensors, limit);
        assert_eq!(texts(None)[0], ("RAM".to_string(), "49%".to_string()));
        assert_eq!(texts(Some(81))[0].0, "RAM");
        // the panel shows at most 11 bytes of a value
        assert_eq!(texts(Some(80))[0], ("TEMP WARN".to_string(), "80.0\u{2103} !".to_string()));
        assert_eq!(texts(Some(80))[1].0, "GPU");
        assert_eq!(overheat(&TelemetrySnapshot::default(), Some(1)), None);
    }

    /// The window in demo mode, without a screen
    fn app() -> (App, egui::Context) {
        let ctx = egui::Context::default();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()), Some(LcdModel::Extreme), None);
        // Later it would forget what a test has set.
        let start = Instant::now();
        while !matches!(app.connection, Connection::Connected(_)) {
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(1));
            app.handle_events(&ctx);
        }
        (app, ctx)
    }

    #[test]
    fn a_job_of_the_panel_leaves_the_conversion_alone() {
        let (mut app, ctx) = app();
        let done = || Event::AnimationDone { text: "done".into(), warning: None, shown: None };
        for end in [done(), Event::JobFailed("no".into()), Event::Erased { slot: 1 }] {
            app.own.converting = true;
            app.events.send(Event::Window(WindowEvent::Converting("attempt 2".into())));
            app.start_job("Uploading...".into());
            app.events.send(end);
            app.handle_events(&ctx);
            assert_eq!((app.busy, &app.progress), (false, &None));
            assert_eq!((app.own.converting, app.own.conversion.as_str()), (true, "attempt 2"));
        }
        // And the other way round
        app.start_job("Uploading...".into());
        app.events.send(Event::Window(WindowEvent::Converted(Err(None))));
        app.handle_events(&ctx);
        assert_eq!((app.busy, app.progress.as_deref(), app.own.converting), (true, Some("Uploading..."), false));
    }

    #[test]
    fn the_demo_lists_its_images_in_memory() {
        let (mut app, ctx) = app();
        let entry = x870e_lcd_core::SlotEntry::new(3, "cat.png", 5000);
        app.events.send(Event::Uploaded { entry: entry.clone(), picture: Arc::new(RgbImage::new(720, 1280)) });
        app.handle_events(&ctx);
        assert_eq!(app.catalog.slots.values().collect::<Vec<_>>(), [&entry]);
        assert!(app.thumbnail(&ctx, 3).is_some(), "made from the picture, not from a file");
        app.events.send(Event::Erased { slot: 3 });
        app.handle_events(&ctx);
        assert!(app.catalog.slots.is_empty() && app.thumbnail(&ctx, 3).is_none());
    }

    #[test]
    fn a_conversion_that_was_cancelled_at_its_end_gives_no_file() {
        let (mut app, ctx) = app();
        let converted = || Event::Window(WindowEvent::Converted(crate::animations::OwnFile::made_up().map_err(Some)));
        app.own.cancel_conversion.store(true, Ordering::Relaxed);
        app.own.converting = true;
        app.events.send(converted());
        app.handle_events(&ctx);
        assert_eq!((app.own.file.is_none(), app.own.converting), (true, false));
        assert_eq!(app.message.as_ref().unwrap().text, "Cancelled.");
        // The made-up file is no conversion, so an old cancel does not count.
        app.events.send(converted());
        app.handle_events(&ctx);
        assert!(app.own.file.is_some());
    }

    #[test]
    fn only_the_last_picture_opens_the_crop_window() {
        let (mut app, ctx) = app();
        let loaded = |number, slot| {
            let image = Arc::new(image::DynamicImage::new_rgb8(8, 8));
            let shown = worker::color_image(&image.to_rgb8());
            Event::Window(WindowEvent::ImageLoaded { number, name: "a".into(), slot, image, shown })
        };
        app.image_request = 2;
        app.events.send(loaded(1, 1));
        app.handle_events(&ctx);
        assert!(app.crop.is_none());
        app.events.send(loaded(2, 2));
        app.events.send(loaded(1, 1));
        app.handle_events(&ctx);
        assert_eq!(app.crop.as_ref().unwrap().slot, 2);
    }

    #[test]
    fn off_twice_still_comes_back_to_the_view_before() {
        let (mut app, _) = app();
        app.show(View::Wallpaper(3));
        app.show(View::Off);
        app.show(View::Off);
        app.turn_on();
        assert_eq!(app.on_panel, Some(View::Wallpaper(3)));
        app.on_panel = None;
        app.show(View::Off);
        app.turn_on();
        assert_eq!(app.on_panel, Some(app.monitor_view()));
    }

    #[test]
    fn turn_on_shows_the_users_animation_again() {
        let (mut app, ctx) = app();
        let finish = |app: &mut App| {
            let start = Instant::now();
            while app.busy {
                assert!(start.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
                app.handle_events(&ctx);
            }
        };
        app.use_own(crate::animations::OwnFile::made_up().unwrap());
        app.upload_own();
        finish(&mut app);
        let own = Some(View::Own(app.own.number));
        assert_eq!(app.on_panel, own);
        app.show(View::Off);
        app.turn_on();
        finish(&mut app);
        assert_eq!((app.on_panel, Some(app.view)), (own, own));

        // Its file is gone: an error, and then the monitor
        app.show(View::Off);
        app.own_slot = Some(Slot::avi(9));
        app.turn_on();
        finish(&mut app);
        assert_eq!(app.on_panel, None);
        app.turn_on();
        assert_eq!(app.on_panel, Some(app.monitor_view()));
    }

    #[test]
    fn a_screen_that_a_failed_job_changed_is_unknown() {
        let (mut app, ctx) = app();
        app.on_panel = Some(View::Wallpaper(1));
        app.events.send(Event::ScreenUnknown);
        app.events.send(Event::JobFailed("not saved".into()));
        app.handle_events(&ctx);
        assert_eq!((app.on_panel, app.own.on_panel), (None, Some(worker::UNKNOWN_FILE)));
        assert_eq!(app.message.as_ref().unwrap().text, "not saved");
    }

    #[test]
    fn only_a_pack_that_can_be_used_is_remembered() {
        let base = std::env::temp_dir().join(format!("x870e-gui-select-{}", std::process::id()));
        let dir = base.join("packs");
        std::fs::create_dir_all(dir.join("good")).unwrap();
        let manifest = r#"{"format": "x870e-lcd-assets", "version": 1, "name": "good"}"#;
        std::fs::write(dir.join("good/pack.json"), manifest).unwrap();
        let (mut app, ctx) = app();
        app.packs_dir = dir.clone();
        app.demo = false; // which would not save anything
        let mut select = |id: Option<&str>| {
            app.select_pack(id.map(String::from));
            let start = Instant::now();
            while app.skin_loading {
                assert!(start.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
                app.handle_events(&ctx);
            }
            (app.pack.clone(), pack::selected_pack(&dir))
        };
        let good = Some("good".to_string());
        assert_eq!(select(Some("good")), (good.clone(), good.clone()));
        assert_eq!(select(Some("gone")), (good.clone(), good));
        assert_eq!(select(None), (None, None));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
