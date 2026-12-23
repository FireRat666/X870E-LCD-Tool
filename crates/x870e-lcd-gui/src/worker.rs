//! Threads for everything that takes time: the USB device, the sensors and the preview.
//! The window only sends commands and reads events, so it never waits for them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use image::{DynamicImage, RgbImage};

use x870e_lcd_assets::Skin;
use x870e_lcd_core::{
    encode_to_jpeg, DisplayMode, HardwareMonitor, HwLayout, LcdDevice, LcdError, LcdModel,
    SlotCatalog, SlotEntry, TelemetrySnapshot,
};
use x870e_lcd_preview::{render, Screen};

/// Time between two updates of the sensor values, while they are sent and otherwise.
const LIVE_INTERVAL: Duration = Duration::from_millis(800);
const IDLE_INTERVAL: Duration = Duration::from_secs(2);

pub enum Command {
    Connect,
    Brightness { level: u8, standby: bool },
    Mode(DisplayMode),
    Monitor { layout: HwLayout, theme: u8 },
    Telemetry(Vec<(String, String)>),
    Upload(Upload),
    Erase(u8),
}

pub struct Upload {
    pub slot: u8,
    pub title: String,
    pub picture: RgbImage,
    pub quality: u8,
}

pub enum Event {
    Connected(LcdModel),
    Disconnected(String),
    /// A command failed, but the panel is still there.
    Failed(String),
    Sensors(TelemetrySnapshot),
    Progress(String),
    /// The job that `Progress` was about is over, with an error or not.
    Uploaded { slot: u8, picture: Arc<RgbImage> },
    Erased { slot: u8 },
    JobFailed(String),
    /// A file dialog or a decoder thread of the window is done.
    Window(WindowEvent),
}

pub enum WindowEvent {
    ImagePicked { path: std::path::PathBuf, slot: u8 },
    /// `shown` is a copy small enough for a texture.
    ImageLoaded { name: String, slot: u8, image: Arc<DynamicImage>, shown: egui::ColorImage },
    CropPreview { image: egui::ColorImage, kilobytes: usize },
    FirmwarePicked(std::path::PathBuf),
    PreloadPicked(std::path::PathBuf),
    MbManagerPicked(std::path::PathBuf),
    Extracted(Result<x870e_lcd_assets::extract::Extracted, String>),
    SkinLoaded { id: Option<String>, skin: Result<Arc<Skin>, String> },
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
    for command in rx {
        match command {
            Command::Connect => events.send(Event::Connected(model)),
            Command::Upload(upload) => {
                events.send(Event::Progress(format!("Uploading to slot {} (demo)...", upload.slot)));
                std::thread::sleep(Duration::from_secs(1));
                let (slot, picture) = (upload.slot, Arc::new(upload.picture));
                events.send(Event::Uploaded { slot, picture });
            }
            Command::Erase(slot) => events.send(Event::Erased { slot }),
            Command::Brightness { .. }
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
                Ok(opened) => {
                    let model = opened.model();
                    device = Some(opened);
                    events.send(Event::Connected(model));
                }
                Err(e) => events.send(Event::Disconnected(explain(&e))),
            }
            continue;
        }
        let is_job = matches!(command, Command::Upload(_) | Command::Erase(_));
        let Some(panel) = &device else {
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

fn run_command(panel: &LcdDevice, command: Command, events: &Events) -> Result<(), LcdError> {
    match command {
        Command::Connect => Ok(()),
        Command::Brightness { level, standby } => panel.set_brightness_config(level, standby),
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
            if let Err(e) = SlotCatalog::load().add_slot(entry, &picture) {
                events.send(Event::Failed(format!("The list of images cannot be saved: {e}")));
            }
            events.send(Event::Uploaded { slot, picture: Arc::new(picture.into_rgb8()) });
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
pub fn load_image(path: &std::path::Path, slot: u8) -> WindowEvent {
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    match image::open(path) {
        Ok(image) => {
            let shown = image.thumbnail(image.width().min(1600), image.height().min(1600)).to_rgb8();
            WindowEvent::ImageLoaded { name, slot, image: Arc::new(image), shown: color_image(&shown) }
        }
        Err(e) => WindowEvent::Nothing(Some(format!("{name} cannot be read: {e}"))),
    }
}

pub fn color_image(image: &RgbImage) -> egui::ColorImage {
    egui::ColorImage::from_rgb([image.width() as usize, image.height() as usize], image.as_raw())
}

#[cfg(test)]
mod tests {
    use super::*;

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
