//! Threads for everything that takes time: the USB device, the sensors and the preview.
//! The window only sends commands and reads events, so it never waits for them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use image::{DynamicImage, RgbImage};

use x870e_lcd_assets::{AssetPack, Skin};
use x870e_lcd_core::animation::{AnimationError, Animations, Capabilities, FileKind, Slot, State, Step, Storage};
use x870e_lcd_core::animation_catalog::AnimationCatalog;
use x870e_lcd_core::animation_model::PanelModel;
use x870e_lcd_core::flash_backup::{backup_preload, Progress};
use x870e_lcd_core::jpeg_stream::PanelLink;
use x870e_lcd_core::{
    check_feature, encode_to_jpeg, DisplayMode, DisplayOptions, Feature, HardwareMonitor, HwLayout, LcdDevice,
    LcdError, LcdModel, SlotCatalog, SlotEntry, TelemetrySnapshot,
};
use x870e_lcd_preview::{render, Screen};

/// Time between two updates of the sensor values, while they are sent and otherwise.
const LIVE_INTERVAL: Duration = Duration::from_millis(800);
const IDLE_INTERVAL: Duration = Duration::from_secs(2);

pub enum Command {
    Connect,
    /// What is `None` stays as the panel has it.
    DisplayOptions { brightness: Option<u8>, standby: Option<bool> },
    Mode(DisplayMode),
    Monitor { layout: HwLayout, theme: u8 },
    Telemetry(Vec<(String, String)>),
    Upload(Upload),
    Erase(u8),
    /// Copy the preload image from the panel to this new file.
    CopyPreload(std::path::PathBuf),
    /// The flag cancels it.
    Animation(AnimationJob, Arc<AtomicBool>),
}

/// How an uploaded animation is shown
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    FullScreen,
    /// With the layout and theme of the monitor
    Behind(HwLayout, u8),
}

/// What the panel shows after a job
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shown {
    pub slot: Slot,
    pub place: Place,
    /// `OwnState::number` when the job was given: another file can be chosen since then.
    /// [`UNKNOWN_FILE`] if the preview did not have the file of the slot.
    pub file: u32,
}

/// Stands for a file on the panel that this window does not know. No file gets this number.
pub const UNKNOWN_FILE: u32 = u32::MAX;

/// The jobs of the tab for the user's own animations
pub enum AnimationJob {
    /// Only ask what the panel can do and has
    Look,
    Upload { slot: Slot, title: String, data: Arc<Vec<u8>>, place: Place, save: bool, file: u32 },
    Show { slot: Slot, place: Place, save: bool, file: u32 },
    BuiltInBackground { save: bool },
    /// To save them, the panel shows them: `file` is that of the slots.
    Power { running: Option<u8>, standby: Option<u8>, save: bool, file: u32 },
    Erase(Slot),
}

/// What the panel says about animations
#[derive(Debug, Clone, Copy)]
pub struct AnimationInfo {
    pub capabilities: Capabilities,
    pub state: State,
    pub storage: Storage,
}

pub struct Upload {
    pub slot: u8,
    pub title: String,
    pub picture: RgbImage,
    pub quality: u8,
}

pub enum Event {
    Connected(LcdModel),
    /// What the panel has saved
    DisplayOptions(DisplayOptions),
    Disconnected(String),
    /// A command failed, but the panel is still there.
    Failed(String),
    Sensors(TelemetrySnapshot),
    Progress(String),
    /// The job that `Progress` was about is over, with an error or not.
    Uploaded { entry: SlotEntry, picture: Arc<RgbImage> },
    Erased { slot: u8 },
    JobFailed(String),
    PreloadCopied(std::path::PathBuf),
    /// A job of the animations has put another file in this slot, or only removed the old one. It
    /// can still fail.
    SlotChanged(Slot),
    /// A job that will fail may have changed what the panel shows.
    ScreenUnknown,
    /// The panel's answer. An error: it has no animations.
    AnimationInfo(Result<AnimationInfo, String>),
    /// A job of the animations is over. `warning`: what went wrong on this computer.
    /// `shown`: what the panel shows now, if the job changed that
    AnimationDone { text: String, warning: Option<String>, shown: Option<Shown> },
    /// A file dialog or a decoder thread of the window is done.
    Window(WindowEvent),
}

pub enum WindowEvent {
    ImagePicked { path: std::path::PathBuf, slot: u8 },
    /// `shown` is a copy small enough for a texture. `number`: that of the request, so that a late
    /// answer to an old one can be told
    ImageLoaded { number: u64, name: String, slot: u8, image: Arc<DynamicImage>, shown: egui::ColorImage },
    /// `of`: the picture of the window that asked for it
    CropPreview { of: Arc<DynamicImage>, image: egui::ColorImage, kilobytes: usize },
    FirmwarePicked(std::path::PathBuf),
    PreloadPicked(std::path::PathBuf),
    /// The new file for the panel's preload image
    PreloadTargetPicked(std::path::PathBuf),
    MbManagerPicked(std::path::PathBuf),
    OwnPicked(std::path::PathBuf),
    OwnLoaded { path: std::path::PathBuf, file: Result<crate::animations::OwnFile, String> },
    /// How far the conversion is
    Converting(String),
    Converted(Result<crate::animations::OwnFile, Option<String>>),
    /// This computer's copy of the file in a slot
    SlotLoaded(Slot, crate::animations::OwnFile),
    Extracted(Result<x870e_lcd_assets::extract::Extracted, String>),
    /// `number`: that of the request, so that a late answer to an old one can be told
    SkinLoaded { number: u64, id: Option<String>, skin: Result<(Arc<Skin>, Vec<GalleryItem>), String> },
    /// A dialog was closed without a choice, or a file could not be read.
    Nothing(Option<String>),
}

/// Sends events and wakes the window up.
#[derive(Clone)]
pub struct Events {
    tx: Sender<Event>,
    ctx: egui::Context,
}

impl Events {
    pub fn new(ctx: &egui::Context) -> (Self, Receiver<Event>) {
        let (tx, rx) = channel();
        (Self { tx, ctx: ctx.clone() }, rx)
    }

    pub fn send(&self, event: Event) {
        let _ = self.tx.send(event);
        self.ctx.request_repaint();
    }

    /// Runs a job of the window on a thread of its own.
    pub fn run(&self, job: impl FnOnce() -> WindowEvent + Send + 'static) {
        let events = self.clone();
        std::thread::spawn(move || events.send(Event::Window(job())));
    }
}

/// Starts the thread that owns the panel. In demo mode it plays the given model, accepts all
/// commands and never opens a device.
pub fn start_device(events: Events, demo: Option<LcdModel>) -> Sender<Command> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        if let Some(model) = demo {
            run_demo(model, &rx, &events);
        } else {
            run_device(&rx, &events);
        }
    });
    tx
}

/// Stands in for the panel. This function must stay free of any use of `LcdDevice`.
fn run_demo(model: LcdModel, rx: &Receiver<Command>, events: &Events) {
    let mut panel = PanelModel::new(|m| {
        m.block_time = Duration::from_millis(5);
        m.longest_wait = Duration::from_millis(200);
        m.load_piece = 200_000;
    });
    for command in rx {
        match command {
            Command::Connect => events.send(Event::Connected(model)),
            Command::Upload(upload) => {
                events.send(Event::Progress(format!("Uploading to slot {} (demo)...", upload.slot)));
                std::thread::sleep(Duration::from_secs(1));
                let entry = match encode_to_jpeg(&upload.picture, upload.quality) {
                    Ok(jpeg) => {
                        let entry = SlotEntry::new(upload.slot, &upload.title, jpeg.len());
                        *panel.file(Slot::jpeg(upload.slot)) = Some(jpeg);
                        entry
                    }
                    Err(e) => {
                        events.send(Event::JobFailed(format!("The picture cannot be encoded: {e}")));
                        continue;
                    }
                };
                events.send(Event::Uploaded { entry, picture: Arc::new(upload.picture) });
            }
            Command::Erase(slot) => {
                *panel.file(Slot::jpeg(slot)) = None;
                events.send(Event::Erased { slot });
            }
            Command::CopyPreload(_) => events.send(Event::JobFailed("The demo has no preload image.".into())),
            Command::Animation(job, cancel) => {
                if let Err(e) = run_animation(model, &mut panel, job, &cancel, events, None) {
                    events.send(Event::JobFailed(e.to_string()));
                }
            }
            Command::DisplayOptions { .. }
            | Command::Mode(_)
            | Command::Monitor { .. }
            | Command::Telemetry(_) => {}
        }
    }
}

fn run_device(rx: &Receiver<Command>, events: &Events) {
    let mut device: Option<LcdDevice> = None;
    for command in rx {
        if matches!(command, Command::Connect) {
            device = None; // close it first: it cannot be opened twice
            match LcdDevice::open() {
                Ok(mut opened) => {
                    // Before `Connected`, which enables the controls: a late answer would undo a change.
                    match opened.display_options() {
                        Ok(options) => events.send(Event::DisplayOptions(options)),
                        Err(e) => events.send(Event::Failed(explain(&e))),
                    }
                    events.send(Event::Connected(opened.model()));
                    device = Some(opened);
                }
                Err(e) => events.send(Event::Disconnected(explain(&e))),
            }
            continue;
        }
        let is_job = matches!(
            command,
            Command::Upload(_) | Command::Erase(_) | Command::CopyPreload(_) | Command::Animation(..)
        );
        let Some(panel) = &mut device else {
            if is_job {
                events.send(Event::JobFailed("The panel is not connected.".to_string()));
            }
            continue;
        };
        if let Err(e) = run_command(panel, command, events) {
            if is_job {
                events.send(Event::JobFailed(explain(&e)));
            }
            match e {
                LcdError::Hid(_) | LcdError::Usb(_) | LcdError::NotFound(..) | LcdError::NoPanel => {
                    device = None;
                    events.send(Event::Disconnected(explain(&e)));
                }
                _ if !is_job => events.send(Event::Failed(explain(&e))),
                _ => {}
            }
        }
    }
}

fn run_command(panel: &mut LcdDevice, command: Command, events: &Events) -> Result<(), LcdError> {
    match command {
        Command::Animation(job, cancel) => {
            let model = panel.model();
            match run_animation(model, panel, job, &cancel, events, Some(remember)) {
                Err(AnimationError::Link(e)) => Err(e),
                Err(e) => {
                    events.send(Event::JobFailed(e.to_string()));
                    Ok(())
                }
                Ok(()) => Ok(()),
            }
        }
        Command::CopyPreload(target) => {
            check_feature(panel.model(), Feature::FlashBackup)?;
            match backup_preload(panel, &target, &mut |progress| {
                if let Some(text) = backup_progress(progress) {
                    events.send(Event::Progress(text));
                }
            }) {
                Ok(()) => events.send(Event::PreloadCopied(target)),
                Err(e @ (LcdError::Hid(_) | LcdError::Usb(_))) => return Err(e),
                Err(e) => events.send(Event::JobFailed(format!("The preload image was not copied: {e}"))),
            }
            Ok(())
        }
        Command::Connect => Ok(()),
        Command::DisplayOptions { brightness, standby } => panel.set_display_options(brightness, standby),
        Command::Mode(mode) => panel.set_mode(mode),
        Command::Monitor { layout, theme } => panel.init_hw_monitor(layout, theme),
        Command::Telemetry(slots) => {
            for (slot, (label, value)) in (0u8..).zip(&slots) {
                panel.update_telemetry_slot(slot, label, value)?;
            }
            Ok(())
        }
        Command::Upload(Upload { slot, title, picture, quality }) => {
            events.send(Event::Progress("Encoding the picture...".to_string()));
            let jpeg = match encode_to_jpeg(&picture, quality) {
                Ok(jpeg) => jpeg,
                Err(e) => {
                    events.send(Event::JobFailed(format!("The picture cannot be encoded: {e}")));
                    return Ok(());
                }
            };
            let size = jpeg.len().div_ceil(1024);
            events.send(Event::Progress(format!("Uploading {size} KB to slot {slot}...")));
            panel.upload_and_display_jpeg(&jpeg, slot)?;
            let picture = DynamicImage::ImageRgb8(picture);
            let entry = SlotEntry::new(slot, &title, jpeg.len());
            if let Err(e) = SlotCatalog::load().add_slot(entry.clone(), &picture) {
                events.send(Event::Failed(format!("The list of images cannot be saved: {e}")));
            }
            events.send(Event::Uploaded { entry, picture: Arc::new(picture.into_rgb8()) });
            Ok(())
        }
        Command::Erase(slot) => {
            events.send(Event::Progress(format!("Erasing slot {slot}...")));
            panel.delete_custom_image_slot(slot)?;
            if let Err(e) = SlotCatalog::load().remove_slot(slot) {
                events.send(Event::Failed(format!("The list of images cannot be saved: {e}")));
            }
            events.send(Event::Erased { slot });
            Ok(())
        }
    }
}

/// About one text per megabyte
fn backup_progress(progress: Progress) -> Option<String> {
    let (text, done, total) = match progress {
        Progress::Resumed(done) => return Some(format!("Continuing an earlier copy at {} MB...", done / 1_000_000)),
        Progress::Read { done, total } => ("Copying the preload image", done, total),
        Progress::Comparing { done, total } => ("Reading it again to compare", done, total),
    };
    (done % 0x10_0000 == 0 || done == total)
        .then(|| format!("{text}: {} %", u64::from(done) * 100 / u64::from(total)))
}

/// Does a job of the animations on the panel or on the model of the demo. `keep` remembers
/// uploads on this computer.
fn run_animation(
    model: LcdModel,
    link: &mut dyn PanelLink,
    job: AnimationJob,
    cancel: &AtomicBool,
    events: &Events,
    keep: Option<Keep>,
) -> Result<(), AnimationError> {
    let connected = check_feature(model, Feature::Animations)
        .map_err(AnimationError::from)
        .and_then(|()| Animations::connect(link));
    let mut panel = match (connected, &job) {
        (Ok(panel), _) => panel,
        (Err(AnimationError::Link(e @ (LcdError::Hid(_) | LcdError::Usb(_)))), _) => return Err(e.into()),
        // Not an error of a job: the tab shows it.
        (Err(e), AnimationJob::Look) => {
            events.send(Event::AnimationInfo(Err(e.to_string())));
            return Ok(());
        }
        (Err(e), _) => return Err(e),
    };
    let mut step = |step: Step| {
        events.send(Event::Progress(step.to_string()));
        !cancel.load(Ordering::Relaxed)
    };
    let look = matches!(job, AnimationJob::Look);
    let target = match &job {
        AnimationJob::Upload { slot, .. } | AnimationJob::Erase(slot) => Some(*slot),
        _ => None,
    };
    let result = animation_job(&mut panel, job, &mut step, keep, events);
    // Also after an error: a failed upload changes what is stored.
    let info = panel.state().and_then(|state| Ok((state, panel.storage()?)));
    match info {
        Ok((state, storage)) => {
            // An upload that failed can have removed the file that was there, and an erase can have
            // worked although its answer is missing.
            if let Some(slot) = target.filter(|slot| result.is_err() && !storage.is_filled(*slot)) {
                if let Some(Err(e)) = keep.map(|keep| keep(slot, Change::Erased)) {
                    tracing::warn!("The list on this computer cannot be saved: {e}");
                }
                events.send(Event::SlotChanged(slot));
            }
            let info = AnimationInfo { capabilities: panel.capabilities, state, storage };
            events.send(Event::AnimationInfo(Ok(info)));
        }
        // The tab waits for this answer and offers to ask again.
        Err(e) if look => {
            events.send(Event::AnimationInfo(Err(e.to_string())));
            if let AnimationError::Link(LcdError::Hid(_) | LcdError::Usb(_)) = e {
                return Err(e);
            }
        }
        Err(_) => {}
    }
    if let Some(Done { text, warning, shown }) = result? {
        events.send(Event::AnimationDone { text, warning, shown });
    }
    Ok(())
}

struct Done {
    text: String,
    warning: Option<String>,
    shown: Option<Shown>,
}

/// What changed in a slot
enum Change<'a> {
    Stored { title: &'a str, data: &'a [u8] },
    Erased,
}

/// Writes a change down on this computer.
type Keep = fn(Slot, Change) -> std::io::Result<()>;

fn animation_job(
    panel: &mut Animations,
    job: AnimationJob,
    step: &mut dyn FnMut(Step) -> bool,
    keep: Option<Keep>,
    events: &Events,
) -> Result<Option<Done>, AnimationError> {
    let saved = |save: bool| if save { ", and saved" } else { "" };
    let mut warning = None;
    let mut remember = |slot: Slot, change: Change| {
        if let Some(Err(e)) = keep.map(|keep| keep(slot, change)) {
            warning = Some(format!("But the list on this computer cannot be saved: {e}"));
        }
    };
    // The panel can show the file although a later step failed, such as saving the choice.
    let unknown = |_: &AnimationError| events.send(Event::ScreenUnknown);
    let (text, shown) = match job {
        AnimationJob::Look => return Ok(None),
        AnimationJob::Upload { slot, title, data, place, save, file } => {
            panel.upload(slot, &data, step)?;
            remember(slot, Change::Stored { title: &title, data: &data });
            events.send(Event::SlotChanged(slot));
            show_animation(panel, slot, place, save, step).inspect_err(unknown)?;
            (format!("Stored in {slot} and on the panel{}.", saved(save)), Some(Shown { slot, place, file }))
        }
        AnimationJob::Show { slot, place, save, file } => {
            show_animation(panel, slot, place, save, step).inspect_err(unknown)?;
            (format!("On the panel: {slot}{}.", saved(save)), Some(Shown { slot, place, file }))
        }
        AnimationJob::BuiltInBackground { save } => {
            panel.clear_background(save)?;
            (format!("The monitor has its built-in background again{}.", saved(save)), None)
        }
        AnimationJob::Power { running, standby, save, file } => {
            // The last one that was shown before saving is still there.
            let shown = standby.or(running).filter(|_| save);
            panel.set_power(running, standby, save, step).inspect_err(|e| if shown.is_some() { unknown(e) })?;
            let shown = shown.map(|n| Shown { slot: Slot::avi(n), place: Place::FullScreen, file });
            (format!("Used from the next start or change of the power state{}.", saved(save)), shown)
        }
        AnimationJob::Erase(slot) => {
            panel.erase(slot)?;
            remember(slot, Change::Erased);
            (format!("The {slot} is empty."), None)
        }
    };
    Ok(Some(Done { text, warning, shown }))
}

fn show_animation(
    panel: &mut Animations,
    slot: Slot,
    place: Place,
    save: bool,
    step: &mut dyn FnMut(Step) -> bool,
) -> Result<State, AnimationError> {
    match place {
        Place::FullScreen => panel.show(slot.number, step),
        Place::Behind(layout, theme) => panel.set_background(slot, (layout, theme), save, step),
    }
}

fn remember(slot: Slot, change: Change) -> std::io::Result<()> {
    match (slot.kind, change) {
        (FileKind::Avi, Change::Erased) => AnimationCatalog::load().remove(slot.number),
        (FileKind::Jpeg, Change::Erased) => SlotCatalog::load().remove_slot(slot.number).map(|_| ()),
        (FileKind::Avi, Change::Stored { title, data }) => AnimationCatalog::load().add(slot.number, title, data),
        (FileKind::Jpeg, Change::Stored { title, data }) => {
            let picture = image::load_from_memory(data).map_err(std::io::Error::other)?;
            SlotCatalog::load().add_slot(SlotEntry::new(slot.number, title, data.len()), &picture)
        }
    }
}

/// The error with what the user can do about it.
fn explain(error: &LcdError) -> String {
    let text = error.to_string();
    let lower = text.to_lowercase();
    let advice = if lower.contains("permission") || lower.contains("access") {
        "Install the udev rule (see README, Device Permissions), then press Reconnect."
    } else if matches!(error, LcdError::Usb(rusb_error) if rusb_error.to_string().contains("busy")) {
        "Another program uses the panel. Close it (or stop the x870e-lcd service), then press Reconnect."
    } else if matches!(error, LcdError::Hid(_) | LcdError::Usb(_) | LcdError::NotFound(..) | LcdError::NoPanel) {
        "Check that the panel shows up in lsusb as 0b05:1c83 (Extreme) or 0b05:1d93 (Glacial) \
         and that no other program uses it, then press Reconnect."
    } else {
        "Try again. If it keeps failing, press Reconnect."
    };
    format!("{text}. {advice}")
}

/// Starts the thread that reads the sensors. `live` selects the shorter interval.
pub fn start_sensors(events: Events, live: Arc<AtomicBool>, demo: bool) {
    std::thread::spawn(move || {
        let start = Instant::now();
        let mut monitor = (!demo).then(HardwareMonitor::new);
        loop {
            let snapshot = match &mut monitor {
                Some(monitor) => monitor.refresh(),
                None => demo_sensors(start.elapsed().as_secs_f32()),
            };
            events.send(Event::Sensors(snapshot));
            let read = Instant::now();
            // Look at `live` often, so that a start of the updates does not wait.
            while read.elapsed() < LIVE_INTERVAL
                || read.elapsed() < IDLE_INTERVAL && !live.load(Ordering::Relaxed)
            {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
}

fn demo_sensors(seconds: f32) -> TelemetrySnapshot {
    let mut snapshot = TelemetrySnapshot::sample();
    let wave = (seconds / 6.0).sin();
    snapshot.cpu_temp_c = snapshot.cpu_temp_c.map(|t| t + 9.0 * wave);
    snapshot.gpu_temp_c = snapshot.gpu_temp_c.map(|t| t - 5.0 * wave);
    snapshot.cpu_usage_pct += 30.0 * wave;
    snapshot.ram_usage_pct += 5.0 * wave;
    snapshot
}

pub struct PreviewRequest {
    pub screen: Screen,
    pub skin: Arc<Skin>,
    pub elapsed: Duration,
    /// Size in the window. The picture is reduced here, because the graphics card would
    /// drop thin lines.
    pub size: [u32; 2],
}

pub struct PreviewResult {
    pub image: egui::ColorImage,
    pub notes: Vec<String>,
}

/// Starts the thread that draws the preview: one result per request.
pub fn start_preview(ctx: egui::Context) -> (Sender<PreviewRequest>, Receiver<PreviewResult>) {
    let (tx, requests) = channel::<PreviewRequest>();
    let (results, rx) = channel();
    std::thread::spawn(move || {
        for request in requests {
            let preview = render(&request.screen, &request.skin, request.elapsed);
            let [w, h] = request.size.map(|side| side.clamp(1, 4096));
            let image = if preview.image.dimensions() == (w, h) {
                preview.image
            } else {
                image::imageops::thumbnail(&preview.image, w, h)
            };
            let image = color_image(&image);
            if results.send(PreviewResult { image, notes: preview.notes }).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    });
    (tx, rx)
}

/// Reads a picture for the crop window.
pub fn load_image(path: &std::path::Path, slot: u8, number: u64) -> WindowEvent {
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    match image::open(path) {
        Ok(image) => {
            let shown = image.thumbnail(image.width().min(1600), image.height().min(1600)).to_rgb8();
            WindowEvent::ImageLoaded { number, name, slot, image: Arc::new(image), shown: color_image(&shown) }
        }
        Err(e) => WindowEvent::Nothing(Some(format!("{name} cannot be read: {e}"))),
    }
}

/// An image of a pack, made small for the Assets tab.
pub struct GalleryItem {
    pub name: String,
    /// The small picture and the size of the original.
    pub picture: Result<(egui::ColorImage, [u32; 2]), String>,
}

/// Opens a pack and reads it with `read`. An error too if the pack is gone at the end: `read` leaves
/// out what it cannot find.
pub fn read_pack<T>(dir: &std::path::Path, read: impl FnOnce(&AssetPack) -> T) -> x870e_lcd_assets::Result<T> {
    let found = read(&AssetPack::open(dir)?);
    AssetPack::open(dir)?;
    Ok(found)
}

/// Reads all images of a pack, whatever they are called.
pub fn load_gallery(pack: &AssetPack) -> Vec<GalleryItem> {
    const SIDE: u32 = 208;
    let load = |name: &String| {
        let image = pack.image(name).map_err(|e| e.to_string())?.ok_or("not in the pack")?;
        let (w, h) = image.dimensions();
        let small = if w.max(h) > SIDE {
            let side = |n: u32| (u64::from(n) * u64::from(SIDE) / u64::from(w.max(h))).max(1) as u32;
            image::imageops::thumbnail(&image, side(w), side(h))
        } else {
            image
        };
        let size = [small.width() as usize, small.height() as usize];
        Ok((egui::ColorImage::from_rgba_unmultiplied(size, small.as_raw()), [w, h]))
    };
    pack.manifest.images.keys().map(|name| GalleryItem { name: name.clone(), picture: load(name) }).collect()
}

pub fn color_image(image: &RgbImage) -> egui::ColorImage {
    egui::ColorImage::from_rgb([image.width() as usize, image.height() as usize], image.as_raw())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gallery_has_every_image_whatever_its_name() {
        let dir = std::env::temp_dir().join(format!("x870e-gallery-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        image::RgbaImage::new(621, 10).save(dir.join("wide.png")).unwrap();
        image::RgbaImage::new(20, 30).save(dir.join("small.png")).unwrap();
        let manifest = r#"{"format": "x870e-lcd-assets", "version": 1, "name": "t",
            "images": {"divider": "wide.png", "image-07": "small.png", "lost": "lost.png"}}"#;
        std::fs::write(dir.join("pack.json"), manifest).unwrap();
        let gallery = load_gallery(&AssetPack::open(&dir).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();

        let names: Vec<_> = gallery.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["divider", "image-07", "lost"]);
        let sizes = |i: usize| gallery[i].picture.as_ref().map(|(small, size)| (small.size, *size)).unwrap();
        assert_eq!(sizes(0), ([208, 3], [621, 10]));
        assert_eq!(sizes(1), ([20, 30], [20, 30]));
        assert!(gallery[2].picture.is_err());
    }

    #[test]
    fn a_pack_that_disappears_while_it_is_read_is_an_error() {
        let dir = std::env::temp_dir().join(format!("x870e-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pack.json"), r#"{"format": "x870e-lcd-assets", "version": 1, "name": "t"}"#).unwrap();
        assert_eq!(read_pack(&dir, |pack| pack.manifest.name.clone()).unwrap(), "t");
        assert!(read_pack(&dir, |_| std::fs::remove_dir_all(&dir).unwrap()).is_err());
    }

    #[test]
    fn a_choice_that_is_not_saved_tells_that_the_screen_changed() {
        let (slot, place) = (Slot::avi(2), Place::Behind(HwLayout::Triple, 2));
        let show = |save| AnimationJob::Show { slot, place, save, file: 7 };
        let power = |save| AnimationJob::Power { running: Some(2), standby: None, save, file: 7 };
        for (job, refuse_save, fails, unknown) in [
            (show(true), true, true, true),
            (show(false), true, false, false),
            (power(true), true, true, true),
            (power(true), false, false, false),
            // Refused before anything is shown
            (AnimationJob::Power { running: None, standby: None, save: true, file: 7 }, true, true, false),
        ] {
            let mut model = PanelModel::new(|m| m.refuse_save = refuse_save);
            *model.file(slot) = Some(movie().to_vec());
            let (events, rx) = Events::new(&egui::Context::default());
            let result = run_animation(LcdModel::Extreme, &mut model, job, &AtomicBool::new(false), &events, None);
            assert_eq!(result.is_err(), fails);
            let events: Vec<_> = rx.try_iter().collect();
            let at = events.iter().position(|e| matches!(e, Event::ScreenUnknown));
            assert_eq!(at.is_some(), unknown);
            // The answer about the background comes later, and corrects it.
            assert!(at < events.iter().position(|e| matches!(e, Event::AnimationInfo(_))));
        }
    }

    /// Does a job on a model and returns its answer about the panel and the end of the job.
    fn job(
        model: &mut PanelModel,
        job: AnimationJob,
        keep: Option<Keep>,
    ) -> (Option<Result<AnimationInfo, String>>, Option<(Option<String>, Option<Shown>)>) {
        let (events, rx) = Events::new(&egui::Context::default());
        run_animation(LcdModel::Extreme, model, job, &AtomicBool::new(false), &events, keep).unwrap();
        let (mut info, mut done) = (None, None);
        for event in rx.try_iter() {
            match event {
                Event::AnimationInfo(answer) => info = Some(answer),
                Event::AnimationDone { warning, shown, .. } => done = Some((warning, shown)),
                _ => {}
            }
        }
        (info, done)
    }

    /// Made only once, because that takes a while
    fn movie() -> Arc<Vec<u8>> {
        static MOVIE: std::sync::OnceLock<Arc<Vec<u8>>> = std::sync::OnceLock::new();
        MOVIE.get_or_init(|| crate::animations::OwnFile::made_up().unwrap().data).clone()
    }

    #[test]
    fn an_upload_is_saved_only_as_background_and_warns_about_the_list() {
        let upload = |place, save| AnimationJob::Upload {
            slot: Slot::avi(2),
            title: "a".into(),
            data: movie(),
            place,
            save,
            file: 7,
        };
        let behind = Place::Behind(HwLayout::Triple, 2);
        for (place, save, saved) in [(behind, true, true), (behind, false, false), (Place::FullScreen, false, false)] {
            let mut model = PanelModel::new(|_| {});
            let (_, done) = job(&mut model, upload(place, save), Some(|_, _| Err(std::io::Error::other("disk full"))));
            let (warning, shown) = done.unwrap();
            assert!(warning.unwrap().contains("disk full"));
            assert_eq!(shown, Some(Shown { slot: Slot::avi(2), place, file: 7 }));
            assert_eq!(model.saved.is_some(), saved);
        }
        // Never before the panel has shown it
        let mut model = PanelModel::new(|m| m.undecodable = Some(Slot::avi(2)));
        let (events, rx) = Events::new(&egui::Context::default());
        let cancel = AtomicBool::new(false);
        assert!(run_animation(LcdModel::Extreme, &mut model, upload(behind, true), &cancel, &events, None).is_err());
        assert_eq!(model.saved, None);
        // The slot has the new file all the same
        let events: Vec<_> = rx.try_iter().collect();
        assert!(events.iter().any(|e| matches!(e, Event::SlotChanged(slot) if *slot == Slot::avi(2))));
        assert!(!events.iter().any(|e| matches!(e, Event::AnimationDone { .. })));
    }

    #[test]
    fn the_demo_panel_knows_its_pictures() {
        let (events, rx) = Events::new(&egui::Context::default());
        let commands = start_device(events, Some(LcdModel::Extreme));
        let filled = |command| {
            commands.send(command).unwrap();
            commands.send(Command::Animation(AnimationJob::Look, Arc::default())).unwrap();
            loop {
                let event = rx.recv_timeout(Duration::from_secs(20)).unwrap();
                if let Event::AnimationInfo(info) = event {
                    break info.unwrap().storage.is_filled(Slot::jpeg(4));
                }
            }
        };
        let picture = RgbImage::new(720, 1280);
        assert!(filled(Command::Upload(Upload { slot: 4, title: "a".into(), picture, quality: 80 })));
        assert!(!filled(Command::Erase(4)));
    }

    #[test]
    fn a_failed_upload_forgets_the_old_file_only_if_it_is_gone() {
        for (fails_at_once, gone) in [(true, false), (false, true)] {
            let mut model = PanelModel::new(|m| {
                m.total = movie().len() / 2;
                m.open_result = fails_at_once.then_some(4);
            });
            *model.file(Slot::avi(2)) = Some(vec![1; 1000]);
            let (events, rx) = Events::new(&egui::Context::default());
            let place = Place::FullScreen;
            let upload = AnimationJob::Upload {
                slot: Slot::avi(2), title: "a".into(), data: movie(), place, save: false, file: 7,
            };
            run_animation(LcdModel::Extreme, &mut model, upload, &AtomicBool::new(false), &events, None).unwrap_err();
            let changed = rx.try_iter().any(|e| matches!(e, Event::SlotChanged(slot) if slot == Slot::avi(2)));
            assert_eq!((changed, model.file(Slot::avi(2)).is_none()), (gone, gone));
        }
    }

    #[test]
    fn an_erase_without_an_answer_forgets_the_file_only_if_it_is_gone() {
        for gone in [false, true] {
            let mut model = PanelModel::new(|m| {
                m.mute_erase = gone;
                m.silent = (!gone).then_some(0x73);
            });
            *model.file(Slot::avi(2)) = Some(vec![1; 1000]);
            let (events, rx) = Events::new(&egui::Context::default());
            let erase = AnimationJob::Erase(Slot::avi(2));
            run_animation(LcdModel::Extreme, &mut model, erase, &AtomicBool::new(false), &events, None).unwrap_err();
            let changed = rx.try_iter().any(|e| matches!(e, Event::SlotChanged(slot) if slot == Slot::avi(2)));
            assert_eq!((changed, model.file(Slot::avi(2)).is_none()), (gone, gone));
        }
    }

    #[test]
    fn a_saved_choice_for_the_power_tells_what_the_panel_shows() {
        for (running, standby, save, shows) in [
            (Some(1), Some(1), true, Some(1)),
            (Some(1), Some(3), true, Some(3)),
            (Some(1), None, false, None),
            (None, None, true, None),
        ] {
            let mut model = PanelModel::new(|_| {});
            for slot in [1, 3] {
                *model.file(Slot::avi(slot)) = Some(movie().to_vec());
            }
            let (_, done) = job(&mut model, AnimationJob::Power { running, standby, save, file: 9 }, None);
            let expected = shows.map(|n| Shown { slot: Slot::avi(n), place: Place::FullScreen, file: 9 });
            assert_eq!(done.unwrap().1, expected);
            assert_eq!(model.screen, shows.map_or([0x14, 0, 0], |n| [0x14, 1, n]));
        }
    }

    #[test]
    fn a_panel_that_does_not_tell_its_state_is_an_answer() {
        let (info, _) = job(&mut PanelModel::new(|_| {}), AnimationJob::Look, None);
        assert!(info.unwrap().is_ok());
        let (info, done) = job(&mut PanelModel::new(|m| m.silent = Some(0xf1)), AnimationJob::Look, None);
        assert!(info.unwrap().is_err());
        assert!(done.is_none());
    }

    #[test]
    fn the_copy_tells_its_progress_now_and_then() {
        let total = 0x380_0000;
        let read = |done| backup_progress(Progress::Read { done, total });
        assert_eq!(read(0x1_0000), None);
        assert_eq!(read(0x1c0_0000).unwrap(), "Copying the preload image: 50 %");
        assert_eq!(read(total).unwrap(), "Copying the preload image: 100 %");
        assert!(backup_progress(Progress::Resumed(5_000_000)).unwrap().contains("5 MB"));
    }

    #[test]
    fn the_demo_reports_the_chosen_model() {
        for model in [LcdModel::Extreme, LcdModel::Glacial] {
            let (events, rx) = Events::new(&egui::Context::default());
            let commands = start_device(events, Some(model));
            commands.send(Command::Connect).unwrap();
            assert!(matches!(rx.recv(), Ok(Event::Connected(found)) if found == model));
        }
    }
}
