//! Interactive desktop GUI for custom live streaming to the ASUS ROG X870E LCD.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use eframe::egui::{self, Color32, ComboBox, Pos2, Rect, RichText, Sense, Slider, Stroke, StrokeKind, Vec2};
use x870e_lcd_core::{HardwareMonitor, FRAME_RAW_SIZE, FRAME_WIDTH, FRAME_HEIGHT};

use crate::clock::SystemClock;
use crate::media::{self, MediaConfig, Rotation, ScaleMode};
use crate::playback::Taken;
use crate::renderer::{self, DashboardData, DashboardSection, ThemeColor, TimezoneConfig};
use crate::streamer::{self, FrameSource, Sending, StreamerHandle, StreamerStats, DEFAULT_PACING_MS, PACING_WARNING, SAFE_PACING_MS};
use crate::transport::{DemoTransport, Method, Mode};
use crate::video::{VideoInfo, VideoPlayer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamMode {
    Dashboard,
    Media,
    Pattern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    None,
    Image,
    Video,
}

/// Thread-safe configuration synchronized between the GUI and background streaming worker.
#[derive(Clone)]
struct SharedStreamConfig {
    mode: StreamMode,
    selected_pattern: String,
    media_kind: MediaKind,
    image_data: Option<Arc<image::DynamicImage>>,
    media_config: MediaConfig,
    dashboard_data: DashboardData,
}

/// Time between two drawings of the dashboard
const DASHBOARD_INTERVAL: Duration = Duration::from_millis(200);
/// Time between two frames of a video in the preview
const VIDEO_PREVIEW_INTERVAL: Duration = Duration::from_millis(40);
/// Highest limit of the frame rate that can be selected. Here it means no limit
const NO_FPS_LIMIT: u32 = 30;

/// Frames of whatever is selected in the window, for the panel or the preview
struct SelectedSource {
    config: Arc<Mutex<SharedStreamConfig>>,
    video: Arc<Mutex<VideoPlayer>>,
    /// Mode and kind of media of the last frame
    shown: Option<(StreamMode, MediaKind)>,
    /// Image and settings of the last frame, to draw it only once
    image: Option<(Option<Arc<image::DynamicImage>>, MediaConfig)>,
    dashboard_drawn: Option<Instant>,
    pattern_frame: u32,
    /// Number of the player's playback and the last value of its counter of dropped frames
    video_dropped: Option<(u64, u64)>,
}

impl SelectedSource {
    fn new(config: Arc<Mutex<SharedStreamConfig>>, video: Arc<Mutex<VideoPlayer>>) -> Self {
        Self { config, video, shown: None, image: None, dashboard_drawn: None, pattern_frame: 0, video_dropped: None }
    }
}

/// Dropped frames since the last look. Both are the number of a playback and its counter, which
/// starts again with each file and each change of the settings.
fn newly_dropped(before: Option<(u64, u64)>, (playback, dropped): (u64, u64)) -> u64 {
    match before {
        Some((same, before)) if same == playback => dropped.saturating_sub(before),
        Some(_) => dropped,
        None => 0,
    }
}

impl FrameSource for SelectedSource {
    fn newest(&mut self, frame: &mut Vec<u8>, stats: &StreamerStats) -> Result<Taken> {
        let config = self.config.lock().map_err(|_| anyhow!("The window has failed"))?.clone();
        let switched = self.shown.replace((config.mode, config.media_kind)) != self.shown;
        if switched {
            (self.image, self.dashboard_drawn, self.video_dropped) = (None, None, None);
        }
        match (config.mode, config.media_kind) {
            (StreamMode::Dashboard, _) => {
                if self.dashboard_drawn.is_some_and(|t| t.elapsed() < DASHBOARD_INTERVAL) {
                    return Ok(Taken::Nothing);
                }
                self.dashboard_drawn = Some(Instant::now());
                renderer::render_dashboard(&config.dashboard_data, frame);
            }
            (StreamMode::Pattern, _) => {
                renderer::render_pattern(&config.selected_pattern, self.pattern_frame, frame);
                self.pattern_frame = self.pattern_frame.wrapping_add(1);
            }
            (StreamMode::Media, MediaKind::Video) => {
                let mut video = self.video.lock().map_err(|_| anyhow!("The video player has failed"))?;
                if switched {
                    video.show_again();
                }
                let dropped = (video.playback_number(), video.dropped());
                let before = self.video_dropped.replace(dropped);
                stats.dropped.fetch_add(newly_dropped(before, dropped), Ordering::Relaxed);
                // A video that ended stays on the screen.
                return Ok(match video.take(frame)? {
                    Taken::End => Taken::Nothing,
                    taken => taken,
                });
            }
            (StreamMode::Media, _) => {
                let same = self.image.as_ref().is_some_and(|(image, media)| {
                    *media == config.media_config
                        && image.as_ref().map(Arc::as_ptr) == config.image_data.as_ref().map(Arc::as_ptr)
                });
                if same {
                    return Ok(Taken::Nothing);
                }
                match &config.image_data {
                    Some(image) => media::process_image_to_bgra(image, &config.media_config, frame),
                    None => renderer::fill_rect_bgra(frame, 0, 0, FRAME_WIDTH as usize, FRAME_HEIGHT as usize, [0, 0, 0, 0xff]),
                }
                self.image = Some((config.image_data, config.media_config));
            }
        }
        Ok(Taken::Frame)
    }
}

pub struct StreamGuiApp {
    mode: StreamMode,
    dashboard_data: DashboardData,
    /// Asset pack of the dashboard
    pack: Option<String>,
    selected_pattern: String,

    // Media streaming state
    media_path: Option<PathBuf>,
    media_kind: MediaKind,
    /// The video that ffprobe looks at before it is played
    opening: Option<(PathBuf, Receiver<VideoInfo>)>,
    image_data: Option<Arc<image::DynamicImage>>,
    video_player: Arc<Mutex<VideoPlayer>>,
    media_config: MediaConfig,
    source_thumb_tex: Option<egui::TextureHandle>,

    /// Position the user drags the video to
    seek_to: Option<f64>,

    pacing_ms: u64,
    /// Lets the user select a wait that may tear
    allow_short_pacing: bool,
    method: Method,
    /// 1 to `NO_FPS_LIMIT`
    max_fps: u32,
    /// How the running stream sends its frames
    connection_message: String,

    // Streaming state
    stream: Option<StreamerHandle>,
    /// Numbers of the current or the last stream
    stats: StreamerStats,
    /// The last frame that was sent
    active_frame: Arc<Mutex<Vec<u8>>>,

    // Preview
    preview_source: SelectedSource,
    preview_frame: Vec<u8>,
    preview_texture: Option<egui::TextureHandle>,
    hw_mon: HardwareMonitor,
    last_hw_update: Instant,
    last_preview_time: Instant,
    shared_config: Arc<Mutex<SharedStreamConfig>>,
    new_frame_available: Arc<AtomicBool>,
    theme_custom_rgb: [u8; 3],
    theme_hex_input: String,
    status_message: String,
    /// Without the panel
    demo: bool,
    screenshots: Option<Screenshots>,
}

/// Demo mode only: saves pictures of the window, then closes the program.
struct Screenshots {
    dir: PathBuf,
    step: usize,
    since: Instant,
    asked: bool,
}

impl StreamGuiApp {
    /// Creates and initializes the GUI application state with default dashboard telemetry.
    pub fn new(_cc: &eframe::CreationContext<'_>, pack: Option<String>, demo: bool, screenshots: Option<PathBuf>) -> Self {
        let mut hw_mon = HardwareMonitor::new();
        let snap = hw_mon.refresh();

        let mut data = DashboardData::default();
        data.cpu_name = snap.cpu_name.clone();
        data.cpu_usage = snap.cpu_usage_pct;
        data.cpu_temp = snap.cpu_temp_c.unwrap_or(45.0);
        data.cpu_freq_mhz = snap.cpu_freq_mhz as f32;

        data.gpu_name = snap.gpu_name;
        data.gpu_usage = snap.gpu_usage_pct.unwrap_or(0.0);
        data.gpu_temp = snap.gpu_temp_c.unwrap_or(50.0);
        data.gpu_vram_used_gb = snap.gpu_mem_used_gb.unwrap_or(2.0);
        data.gpu_vram_total_gb = snap.gpu_mem_total_gb.unwrap_or(16.0);

        data.mem_used_gb = snap.ram_used_gb;
        data.mem_total_gb = snap.ram_total_gb;
        data.net_rx_kbps = snap.net_rx_kbps;
        data.net_tx_kbps = snap.net_tx_kbps;

        let default_theme_rgb = data.theme.rgb();
        let default_theme_hex = data.theme.hex();
        let initial_buf = vec![0u8; FRAME_RAW_SIZE];

        let shared_config = Arc::new(Mutex::new(SharedStreamConfig {
            mode: StreamMode::Dashboard,
            selected_pattern: "vertical-split".to_string(),
            media_kind: MediaKind::None,
            image_data: None,
            media_config: MediaConfig::default(),
            dashboard_data: data.clone(),
        }));
        let video_player = Arc::new(Mutex::new(VideoPlayer::new(&SystemClock::new())));

        Self {
            mode: StreamMode::Dashboard,
            dashboard_data: data,
            pack,
            selected_pattern: "vertical-split".to_string(),
            media_path: None,
            media_kind: MediaKind::None,
            opening: None,
            image_data: None,
            video_player: video_player.clone(),
            media_config: MediaConfig::default(),
            source_thumb_tex: None,
            seek_to: None,
            pacing_ms: DEFAULT_PACING_MS,
            allow_short_pacing: false,
            method: Method::Auto,
            max_fps: NO_FPS_LIMIT,
            connection_message: String::new(),
            stream: None,
            stats: StreamerStats::new(DEFAULT_PACING_MS),
            active_frame: Arc::new(Mutex::new(initial_buf)),
            preview_source: SelectedSource::new(shared_config.clone(), video_player),
            preview_frame: vec![0u8; FRAME_RAW_SIZE],
            preview_texture: None,
            hw_mon,
            last_hw_update: Instant::now(),
            last_preview_time: Instant::now(),
            shared_config,
            new_frame_available: Arc::new(AtomicBool::new(false)),
            theme_custom_rgb: default_theme_rgb,
            theme_hex_input: default_theme_hex,
            status_message: if demo { "Demo, no panel" } else { "Ready to stream" }.to_string(),
            demo,
            screenshots: screenshots
                .filter(|_| demo)
                .map(|dir| Screenshots { dir, step: 0, since: Instant::now(), asked: false }),
        }
    }

    /// Periodically queries hardware sensors to refresh dashboard telemetry.
    fn update_telemetry(&mut self) {
        if self.last_hw_update.elapsed() >= Duration::from_millis(500) {
            let snap = self.hw_mon.refresh();
            self.dashboard_data.cpu_usage = snap.cpu_usage_pct;
            if let Some(t) = snap.cpu_temp_c {
                self.dashboard_data.cpu_temp = t;
            }
            if snap.cpu_freq_mhz > 0 {
                self.dashboard_data.cpu_freq_mhz = snap.cpu_freq_mhz as f32;
            }

            self.dashboard_data.gpu_name = snap.gpu_name;
            if let Some(u) = snap.gpu_usage_pct {
                self.dashboard_data.gpu_usage = u;
            }
            if let Some(t) = snap.gpu_temp_c {
                self.dashboard_data.gpu_temp = t;
            }
            if let Some(v) = snap.gpu_mem_used_gb {
                self.dashboard_data.gpu_vram_used_gb = v;
            }
            if let Some(tot) = snap.gpu_mem_total_gb {
                self.dashboard_data.gpu_vram_total_gb = tot;
            }

            self.dashboard_data.mem_used_gb = snap.ram_used_gb;
            self.dashboard_data.mem_total_gb = snap.ram_total_gb;

            self.dashboard_data.net_rx_kbps = snap.net_rx_kbps;
            self.dashboard_data.net_tx_kbps = snap.net_tx_kbps;

            self.last_hw_update = Instant::now();
        }
    }

    /// Passes what is selected in the window to the stream and the preview.
    fn sync_config(&self) {
        if let Ok(mut cfg) = self.shared_config.lock() {
            *cfg = SharedStreamConfig {
                mode: self.mode,
                selected_pattern: self.selected_pattern.clone(),
                media_kind: self.media_kind,
                image_data: self.image_data.clone(),
                media_config: self.media_config.clone(),
                dashboard_data: self.dashboard_data.clone(),
            };
        }
        if let Ok(mut player) = self.video_player.lock() {
            player.set_visible(self.shows_video());
        }
    }

    fn shows_video(&self) -> bool {
        self.mode == StreamMode::Media && self.media_kind == MediaKind::Video
    }

    /// Loads an image or video media file and configures decoder / preview textures.
    fn load_media_file(&mut self, path: PathBuf, ctx: &egui::Context) {
        let ext = path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_lowercase();

        let is_video = matches!(ext.as_str(), "mp4" | "mkv" | "webm" | "avi" | "mov" | "flv" | "gif");

        if is_video {
            // ffprobe can take long. An earlier video that is still being opened is given up.
            let (tx, info) = mpsc::channel();
            let (file, ctx) = (path.clone(), ctx.clone());
            std::thread::spawn(move || {
                let _ = tx.send(VideoInfo::probe(&file));
                ctx.request_repaint();
            });
            self.opening = Some((path, info));
            self.status_message = "Opening the video...".to_string();
        } else {
            match image::open(&path) {
                Ok(img) => {
                    // Stop any playing video
                    self.opening = None;
                    if let Ok(mut player) = self.video_player.lock() {
                        player.close();
                    }
                    self.show_image(path, img, ctx);
                }
                Err(e) => {
                    self.status_message = format!("Image Load Error: {}", e);
                }
            }
        }
    }

    /// Plays the video that was being opened, as soon as ffprobe has looked at it.
    fn finish_opening(&mut self) {
        let Some((path, info)) = &self.opening else { return };
        let info = match info.try_recv() {
            Err(TryRecvError::Empty) => return,
            info => info.map(|info| (path.clone(), info)),
        };
        self.opening = None;
        let Ok((path, info)) = info else {
            self.status_message = "Video Load Error: the file could not be examined".to_string();
            return;
        };
        if let Ok(mut player) = self.video_player.lock() {
            if let Err(e) = player.load(&path, info, self.media_config.clone()) {
                self.status_message = format!("Video Load Error: {e:#}");
                return;
            }
        }
        self.media_kind = MediaKind::Video;
        self.image_data = None;
        self.source_thumb_tex = None;
        self.media_path = Some(path);
        self.status_message = "Video loaded successfully".to_string();
    }

    /// Plays the video from its start. One that is not there after an error is opened again.
    fn restart_video(&mut self, ctx: &egui::Context) {
        let loaded = self.video_player.lock().is_ok_and(|mut player| {
            if player.is_loaded() {
                player.seek(Duration::ZERO);
                player.set_playing(true);
            }
            player.is_loaded()
        });
        if let (false, None, Some(path)) = (loaded, &self.opening, self.media_path.clone()) {
            self.load_media_file(path, ctx);
        }
    }

    /// Synchronizes zoom, pan, and rotation configuration with the running video player.
    fn sync_video_config(&mut self) {
        if self.media_kind == MediaKind::Video {
            if let Ok(mut player) = self.video_player.lock() {
                if let Err(e) = player.set_config(self.media_config.clone()) {
                    self.status_message = format!("Video Error: {e:#}");
                }
            }
        }
    }

    /// Shows the position in the video and lets the user change it.
    fn position_slider(&mut self, ui: &mut egui::Ui) {
        let Some((position, duration)) = self.video_player.lock().ok().and_then(|player| player.position()) else {
            return;
        };
        if let Some(target) = position_slider(ui, position, duration, &mut self.seek_to).1 {
            if let Ok(mut player) = self.video_player.lock() {
                player.seek(target);
            }
        }
    }

    /// Converts a BGRA8888 buffer to RGBA8888 and updates the egui preview texture.
    fn update_preview_texture(&mut self, ctx: &egui::Context) {
        let bgra = &self.preview_frame;
        let mut rgba = vec![0u8; FRAME_RAW_SIZE];
        for i in (0..FRAME_RAW_SIZE).step_by(4) {
            rgba[i] = bgra[i + 2];     // R
            rgba[i + 1] = bgra[i + 1]; // G
            rgba[i + 2] = bgra[i];     // B
            rgba[i + 3] = 255;          // A
        }

        let color_img = egui::ColorImage::from_rgba_unmultiplied(
            [FRAME_WIDTH as usize, FRAME_HEIGHT as usize],
            &rgba,
        );

        if let Some(tex) = &mut self.preview_texture {
            tex.set(color_img, egui::TextureOptions::LINEAR);
        } else {
            self.preview_texture = Some(ctx.load_texture("lcd_preview", color_img, egui::TextureOptions::LINEAR));
        }
    }

    /// The limit of the frame rate as the stream wants it: 0 for none
    fn fps_limit(&self) -> u32 {
        if self.max_fps >= NO_FPS_LIMIT { 0 } else { self.max_fps }
    }

    /// Connects to the LCD panel and starts background frame streaming.
    fn start_streaming(&mut self) {
        self.sync_config();
        self.new_frame_available.store(false, Ordering::SeqCst);
        let source = SelectedSource::new(self.shared_config.clone(), self.video_player.clone());
        let active_frame = self.active_frame.clone();
        let new_frame_available = self.new_frame_available.clone();
        let on_sent = move |frame: &[u8]| {
            if let Ok(mut guard) = active_frame.lock() {
                guard.copy_from_slice(frame);
            }
            new_frame_available.store(true, Ordering::Release);
        };
        let sending = Sending { method: self.method, pacing_ms: self.pacing_ms, max_fps: self.fps_limit() };
        let started = if self.demo {
            let mode = match self.method {
                Method::Auto => Mode::Jpeg,
                Method::Raw => Mode::Raw("this method was selected".into()),
            };
            Ok(streamer::start_stream_to(Box::new(DemoTransport), mode, source, sending, on_sent))
        } else {
            streamer::start_stream(source, sending, on_sent)
        };
        match started {
            Ok(stream) => {
                self.stats = stream.stats().clone();
                self.connection_message = self.stats.mode().map(|m| m.message()).unwrap_or_default();
                self.stream = Some(stream);
            }
            Err(e) => self.status_message = format!("Device Error: {e:#}"),
        }
    }

    /// Stops streaming and gives the preview back to the window.
    fn stop_streaming(&mut self, message: String) {
        self.stream = None;
        self.preview_source = SelectedSource::new(self.shared_config.clone(), self.video_player.clone());
        self.status_message = message;
    }

    fn take_screenshots(&mut self, ctx: &egui::Context) {
        let Some(shots) = &mut self.screenshots else { return };
        let done = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(picture) = done {
            let [w, h] = picture.size.map(|side| side as u32);
            let pixels = picture.pixels.iter().flat_map(|p| p.to_array()).collect();
            let path = shots.dir.join(format!("stream-{}.png", shots.step));
            let saved = image::RgbaImage::from_raw(w, h, pixels).map(|image| image.save(&path));
            if !matches!(saved, Some(Ok(()))) {
                tracing::error!("Cannot save {}", path.display());
            }
            shots.step += 1;
            shots.since = Instant::now();
            shots.asked = false;
            let size = |w, h| ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(w, h)));
            match shots.step {
                1 => self.start_streaming(),
                2 => {
                    let gradient = image::RgbImage::from_fn(1600, 1000, |x, y| {
                        image::Rgb([(x / 7) as u8, (y / 4) as u8, ((x ^ y) & 128) as u8])
                    });
                    let gradient = image::DynamicImage::ImageRgb8(gradient);
                    self.show_image("a picture with a rather long file name for this window.png".into(), gradient, ctx);
                    self.media_config.scale_mode = ScaleMode::CustomCrop;
                    self.mode = StreamMode::Media;
                }
                3 => {
                    self.stop_streaming("Demo, no panel".into());
                    self.mode = StreamMode::Pattern;
                }
                // The smallest window
                4 => size(760.0, 600.0),
                5 => {
                    self.mode = StreamMode::Dashboard;
                    self.start_streaming();
                }
                _ => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            }
        } else if !shots.asked && shots.since.elapsed() > Duration::from_secs(2) {
            shots.asked = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
    }

    fn show_image(&mut self, path: PathBuf, img: image::DynamicImage, ctx: &egui::Context) {
        // Generate thumbnail texture for the framing preview
        let thumb = img.thumbnail(320, 320);
        let color_img = egui::ColorImage::from_rgba_unmultiplied(
            [thumb.width() as usize, thumb.height() as usize],
            &thumb.to_rgba8(),
        );
        self.source_thumb_tex = Some(ctx.load_texture("source_thumb", color_img, egui::TextureOptions::LINEAR));
        self.image_data = Some(Arc::new(img));
        self.media_kind = MediaKind::Image;
        self.media_path = Some(path);
        self.status_message = "Image loaded successfully".to_string();
    }
}

/// The slider for the position in a video, and where to go if the user has moved it.
/// `seek_to` keeps the place while it is being dragged.
fn position_slider(
    ui: &mut egui::Ui,
    position: Duration,
    duration: Duration,
    seek_to: &mut Option<f64>,
) -> (egui::Response, Option<Duration>) {
    // The slider rounds its value and calls that a change. With a rounded one only the user makes one.
    let rounded = (position.as_secs_f64() * 10.0).round() / 10.0;
    let mut seconds = seek_to.unwrap_or(rounded);
    let slider = Slider::new(&mut seconds, 0.0..=duration.as_secs_f64()).fixed_decimals(1).suffix(" s").text("Position");
    let response = ui.add(slider);
    if response.dragged() {
        *seek_to = Some(seconds);
    } else if response.drag_stopped() || response.changed() {
        // Each seek starts ffmpeg again, so only once.
        *seek_to = None;
        return (response, Some(Duration::from_secs_f64(seconds.max(0.0))));
    }
    (response, None)
}

impl eframe::App for StreamGuiApp {
    /// Renders the GUI interface and processes egui events for each frame.
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let repaint = if self.shows_video() { VIDEO_PREVIEW_INTERVAL } else { Duration::from_millis(100) };
        ctx.request_repaint_after(repaint);

        self.take_screenshots(ctx);
        self.finish_opening();
        self.update_telemetry();
        self.stats.pacing_ms.store(self.pacing_ms, Ordering::Relaxed);
        self.stats.max_fps.store(self.fps_limit(), Ordering::Relaxed);
        let paced = self.stream.is_none() || self.stats.needs_pacing();
        self.dashboard_data.pacing_ms = if paced { self.pacing_ms } else { 0 };
        self.dashboard_data.fps = if self.stream.is_some() { self.stats.fps() } else { 0.0 };
        self.sync_config();

        if self.stream.is_some() {
            if !self.stats.is_running() {
                let message = self.stats.error().map_or("Stream stopped".to_string(), |e| format!("Stream stopped: {e}"));
                self.stop_streaming(message);
            } else {
                self.status_message = format!("Live Streaming Active. {}", self.connection_message);
            }

            // Lockstep preview update: only update preview texture when worker transmits a new frame
            if self.new_frame_available.swap(false, Ordering::AcqRel) {
                if let Ok(guard) = self.active_frame.lock() {
                    self.preview_frame.copy_from_slice(&guard);
                }
                self.update_preview_texture(ctx);
            }
        } else {
            let interval = if self.shows_video() { VIDEO_PREVIEW_INTERVAL } else { Duration::from_millis(self.pacing_ms) };
            if self.last_preview_time.elapsed() >= interval {
                // The numbers of the preview are of no interest.
                match self.preview_source.newest(&mut self.preview_frame, &StreamerStats::new(0)) {
                    Ok(Taken::Frame) => {
                        self.update_preview_texture(ctx);
                        self.last_preview_time = Instant::now();
                    }
                    Ok(_) => {}
                    Err(e) => self.status_message = format!("Preview Error: {e:#}"),
                }
            }
        }

        // Top Control Panel
        egui::TopBottomPanel::top("top_panel").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(RichText::new("ROG X870E LCD Live Streamer").color(Color32::from_rgb(255, 60, 60)).strong());
                ui.separator();

                if self.stream.is_some() {
                    ui.label(RichText::new("▶ STREAMING").color(Color32::GREEN).strong());
                    if ui.button(RichText::new("⏹ Stop Streaming").color(Color32::WHITE)).clicked() {
                        self.stop_streaming("Streaming stopped (Panel reverted to default wallpaper)".to_string());
                    }
                } else {
                    ui.label(RichText::new("○ IDLE").color(Color32::GRAY));
                    if ui.button(RichText::new("▶ Start Live Stream").color(Color32::GREEN).strong()).clicked() {
                        self.start_streaming();
                    }
                }
            });
            // A line of its own: errors are long, and a horizontal row does not wrap.
            ui.label(&self.status_message);
            if self.stream.is_some() {
                ui.label(self.stats.summary()).on_hover_text(
                    "Skipped before sending: frames of the video that were left out so that it keeps its speed, \
                     because it has more than the panel can show or than the limit allows. The frames that were \
                     sent are not among them.\nNot shown: frames that were sent, but that the panel did not show.\n\
                     Unchanged: not sent, because the panel already shows the same picture.",
                );
            }
            ui.add_space(6.0);
        });

        // Left Controls Panel
        egui::SidePanel::left("left_controls")
            .resizable(true)
            .default_width(420.0)
            .width_range(300.0..=460.0)
            .show(ctx, |ui| egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.add_space(8.0);
                ui.heading("Source Stream Mode");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.mode, StreamMode::Dashboard, "📊 Dashboard");
                    ui.selectable_value(&mut self.mode, StreamMode::Media, "🎬 Media (Video/Image)");
                    ui.selectable_value(&mut self.mode, StreamMode::Pattern, "🎨 Patterns");
                });

                ui.separator();

                match self.mode {
                    StreamMode::Dashboard => {
                        ui.heading("Dashboard Appearance & Metrics");
                        ui.add_space(4.0);

                        ui.horizontal(|ui| {
                            ui.label("Title:");
                            ui.text_edit_singleline(&mut self.dashboard_data.title);
                        });
                        let assets = self.pack.as_deref().unwrap_or("built in");
                        ui.label(RichText::new(format!("Font and background: {assets}")).small())
                            .on_hover_text("Select an asset pack in the Assets tab of x870e-lcd-gui, then start this program again");

                        ui.horizontal(|ui| {
                            ui.label("Theme Preset:");
                            ComboBox::from_id_salt("theme_picker")
                                .selected_text(self.dashboard_data.theme.label())
                                .show_ui(ui, |ui| {
                                    if ui.selectable_value(&mut self.dashboard_data.theme, ThemeColor::RogRed, "ROG Red").clicked() {
                                        self.theme_custom_rgb = self.dashboard_data.theme.rgb();
                                        self.theme_hex_input = self.dashboard_data.theme.hex();
                                    }
                                    if ui.selectable_value(&mut self.dashboard_data.theme, ThemeColor::CyberCyan, "Cyber Cyan").clicked() {
                                        self.theme_custom_rgb = self.dashboard_data.theme.rgb();
                                        self.theme_hex_input = self.dashboard_data.theme.hex();
                                    }
                                    if ui.selectable_value(&mut self.dashboard_data.theme, ThemeColor::MatrixGreen, "Matrix Green").clicked() {
                                        self.theme_custom_rgb = self.dashboard_data.theme.rgb();
                                        self.theme_hex_input = self.dashboard_data.theme.hex();
                                    }
                                    if ui.selectable_value(&mut self.dashboard_data.theme, ThemeColor::AmberGold, "Amber Gold").clicked() {
                                        self.theme_custom_rgb = self.dashboard_data.theme.rgb();
                                        self.theme_hex_input = self.dashboard_data.theme.hex();
                                    }
                                    if ui.selectable_value(&mut self.dashboard_data.theme, ThemeColor::NeonPurple, "Neon Purple").clicked() {
                                        self.theme_custom_rgb = self.dashboard_data.theme.rgb();
                                        self.theme_hex_input = self.dashboard_data.theme.hex();
                                    }
                                });
                        });

                        ui.horizontal(|ui| {
                            ui.label("Theme Color (Hex / RGB):");
                            if ui.color_edit_button_srgb(&mut self.theme_custom_rgb).changed() {
                                self.dashboard_data.theme = ThemeColor::Custom(self.theme_custom_rgb);
                                self.theme_hex_input = self.dashboard_data.theme.hex();
                            }
                            let hex_res = ui.add(egui::TextEdit::singleline(&mut self.theme_hex_input).desired_width(75.0));
                            if hex_res.changed() {
                                if let Some(parsed) = ThemeColor::parse(&self.theme_hex_input) {
                                    self.dashboard_data.theme = parsed;
                                    self.theme_custom_rgb = parsed.rgb();
                                }
                            }
                            ui.label(RichText::new(format!("RGB({}, {}, {})", self.theme_custom_rgb[0], self.theme_custom_rgb[1], self.theme_custom_rgb[2])).small().color(Color32::GRAY));
                        });

                        ui.add_space(4.0);
                        ui.group(|ui| {
                            ui.label(RichText::new("Clock & Date Settings").strong());
                            ui.horizontal(|ui| {
                                ui.label("Timezone:");
                                let tz_label = match self.dashboard_data.timezone {
                                    TimezoneConfig::Local => "Local (Computer Default)".to_string(),
                                    TimezoneConfig::Utc => "UTC (Universal Time)".to_string(),
                                    TimezoneConfig::Custom(m) => {
                                        let sign = if m >= 0 { '+' } else { '-' };
                                        let abs = m.abs();
                                        format!("UTC{}{:02}:{:02}", sign, abs / 60, abs % 60)
                                    }
                                };
                                ComboBox::from_id_salt("timezone_picker")
                                    .selected_text(tz_label)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Local, "Local (Computer Default)");
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Utc, "UTC (Universal Time)");
                                        ui.separator();
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Custom(-480), "UTC-08:00 (PST)");
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Custom(-300), "UTC-05:00 (EST)");
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Custom(0), "UTC+00:00 (GMT)");
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Custom(60), "UTC+01:00 (CET)");
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Custom(480), "UTC+08:00 (CST/SGT)");
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Custom(540), "UTC+09:00 (JST)");
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Custom(600), "UTC+10:00 (AEST)");
                                        ui.selectable_value(&mut self.dashboard_data.timezone, TimezoneConfig::Custom(660), "UTC+11:00 (AEDT)");
                                    });
                            });

                            let is_custom = matches!(self.dashboard_data.timezone, TimezoneConfig::Custom(_));
                            let custom_offset_m = match self.dashboard_data.timezone {
                                TimezoneConfig::Custom(m) => m,
                                _ => 0,
                            };
                            ui.horizontal(|ui| {
                                let mut hours = custom_offset_m as f32 / 60.0;
                                ui.label("Custom UTC Offset:");
                                if ui.add_enabled(is_custom, Slider::new(&mut hours, -12.0..=14.0).step_by(0.5).suffix(" hrs")).changed() {
                                    self.dashboard_data.timezone = TimezoneConfig::Custom((hours * 60.0).round() as i32);
                                }
                                if !is_custom && ui.button("Set Custom").clicked() {
                                    self.dashboard_data.timezone = TimezoneConfig::Custom(0);
                                }
                            });

                            ui.checkbox(&mut self.dashboard_data.use_24h_clock, "24-Hour Format");
                        });

                        ui.add_space(8.0);
                        ui.group(|ui| {
                            ui.label(RichText::new("Modular Dashboard Sections (5 Customizable Slots)").strong());
                            ui.add_space(4.0);

                            let section_options = [
                                DashboardSection::Clock,
                                DashboardSection::Cpu,
                                DashboardSection::Gpu,
                                DashboardSection::Ram,
                                DashboardSection::Network,
                                DashboardSection::None,
                            ];

                            let render_slot = |ui: &mut egui::Ui, id: &str, label: &str, slot: &mut DashboardSection| {
                                ui.horizontal(|ui| {
                                    ui.label(label);
                                    ComboBox::from_id_salt(id)
                                        .selected_text(slot.label())
                                        .show_ui(ui, |ui| {
                                            for opt in &section_options {
                                                ui.selectable_value(slot, *opt, opt.label());
                                            }
                                        });
                                });
                            };

                            render_slot(ui, "slot1_picker", "Slot 1:", &mut self.dashboard_data.slot1);
                            render_slot(ui, "slot2_picker", "Slot 2:", &mut self.dashboard_data.slot2);
                            render_slot(ui, "slot3_picker", "Slot 3:", &mut self.dashboard_data.slot3);
                            render_slot(ui, "slot4_picker", "Slot 4:", &mut self.dashboard_data.slot4);
                            render_slot(ui, "slot5_picker", "Slot 5:", &mut self.dashboard_data.slot5);

                            ui.separator();
                            ui.checkbox(&mut self.dashboard_data.show_header, "Show Top Header Banner");
                            ui.checkbox(&mut self.dashboard_data.show_footer, "Show Bottom Stream Footer");
                        });

                        ui.add_space(8.0);
                        ui.group(|ui| {
                            ui.label(RichText::new("Live Telemetry Snapshot").strong());
                            ui.label(format!("CPU: {} (Load: {:.1}%, Temp: {:.1}°C)", self.dashboard_data.cpu_name, self.dashboard_data.cpu_usage, self.dashboard_data.cpu_temp));
                            ui.label(format!("GPU: {} (Load: {:.0}%, Temp: {:.0}°C, VRAM: {:.1}/{:.1} GB)", self.dashboard_data.gpu_name, self.dashboard_data.gpu_usage, self.dashboard_data.gpu_temp, self.dashboard_data.gpu_vram_used_gb, self.dashboard_data.gpu_vram_total_gb));
                            ui.label(format!("RAM: {:.1} GB / {:.1} GB", self.dashboard_data.mem_used_gb, self.dashboard_data.mem_total_gb));
                            ui.label(format!("NET: {:.1} MB/s down, {:.1} MB/s up", self.dashboard_data.net_rx_kbps / 1024.0, self.dashboard_data.net_tx_kbps / 1024.0));
                        });
                    }

                    StreamMode::Media => {
                        ui.heading("Media Player (Videos & Images)");
                        ui.add_space(4.0);

                        ui.horizontal(|ui| {
                            if ui.button("📂 Select Video or Image...").clicked() {
                                if let Some(path) = rfd::FileDialog::new()
                                    .add_filter("Media Files", &["mp4", "mkv", "webm", "avi", "mov", "flv", "gif", "png", "jpg", "jpeg", "webp", "bmp"])
                                    .pick_file()
                                {
                                    self.load_media_file(path, ctx);
                                }
                            }

                            if let Some(ref path) = self.media_path {
                                let name = path.file_name().unwrap_or_default().to_string_lossy();
                                ui.add(egui::Label::new(RichText::new(name).strong()).truncate()).on_hover_text(path.display().to_string());
                            }
                        });

                        ui.add_space(6.0);
                        let mut config_changed = false;

                        ui.group(|ui| {
                            ui.label(RichText::new("Display Scaling & Rotation").strong());

                            ui.horizontal(|ui| {
                                ui.label("Scaling Mode:");
                                let prev_mode = self.media_config.scale_mode;
                                ComboBox::from_id_salt("scale_mode_picker")
                                    .selected_text(self.media_config.scale_mode.label())
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut self.media_config.scale_mode, ScaleMode::Fill, ScaleMode::Fill.label());
                                        ui.selectable_value(&mut self.media_config.scale_mode, ScaleMode::Fit, ScaleMode::Fit.label());
                                        ui.selectable_value(&mut self.media_config.scale_mode, ScaleMode::Stretch, ScaleMode::Stretch.label());
                                        ui.selectable_value(&mut self.media_config.scale_mode, ScaleMode::CustomCrop, ScaleMode::CustomCrop.label());
                                    });
                                if self.media_config.scale_mode != prev_mode {
                                    config_changed = true;
                                }
                            });

                            ui.horizontal(|ui| {
                                ui.label("Rotation:");
                                let prev_rot = self.media_config.rotation;
                                ComboBox::from_id_salt("rotation_picker")
                                    .selected_text(self.media_config.rotation.label())
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut self.media_config.rotation, Rotation::Rot0, Rotation::Rot0.label());
                                        ui.selectable_value(&mut self.media_config.rotation, Rotation::Rot90, Rotation::Rot90.label());
                                        ui.selectable_value(&mut self.media_config.rotation, Rotation::Rot180, Rotation::Rot180.label());
                                        ui.selectable_value(&mut self.media_config.rotation, Rotation::Rot270, Rotation::Rot270.label());
                                    });
                                if self.media_config.rotation != prev_rot {
                                    config_changed = true;
                                }
                            });

                            // Custom Crop, Pan, Zoom controls
                            if self.media_config.scale_mode == ScaleMode::CustomCrop {
                                ui.separator();
                                ui.label(RichText::new("Pan & Zoom Controls").strong());

                                ui.horizontal(|ui| {
                                    ui.label("Zoom:");
                                    if ui.add(Slider::new(&mut self.media_config.zoom, 0.5..=4.0).step_by(0.05)).changed() {
                                        config_changed = true;
                                    }
                                    if ui.button("1.0x").clicked() {
                                        self.media_config.zoom = 1.0;
                                        config_changed = true;
                                    }
                                });

                                ui.horizontal(|ui| {
                                    ui.label("Pan X:");
                                    if ui.add(Slider::new(&mut self.media_config.pan_x, -1.0..=1.0).step_by(0.02)).changed() {
                                        config_changed = true;
                                    }
                                    if ui.button("Center").clicked() {
                                        self.media_config.pan_x = 0.0;
                                        config_changed = true;
                                    }
                                });

                                ui.horizontal(|ui| {
                                    ui.label("Pan Y:");
                                    if ui.add(Slider::new(&mut self.media_config.pan_y, -1.0..=1.0).step_by(0.02)).changed() {
                                        config_changed = true;
                                    }
                                    if ui.button("Center").clicked() {
                                        self.media_config.pan_y = 0.0;
                                        config_changed = true;
                                    }
                                });
                            }

                            // Video specific controls
                            if self.media_kind == MediaKind::Video {
                                ui.separator();
                                ui.label(RichText::new("Video Playback").strong());
                                ui.horizontal(|ui| {
                                    let is_playing = self.video_player.lock().is_ok_and(|player| player.is_playing());

                                    let play_btn_text = if is_playing { "⏸ Pause Video" } else { "▶ Play Video" };
                                    if ui.button(play_btn_text).clicked() {
                                        if let Ok(mut player) = self.video_player.lock() {
                                            player.set_playing(!is_playing);
                                        }
                                    }

                                    if ui.button("⏮ Restart Video").clicked() {
                                        self.restart_video(ctx);
                                    }

                                    if ui.checkbox(&mut self.media_config.loop_media, "Loop Video").changed() {
                                        config_changed = true;
                                    }
                                });
                                self.position_slider(ui);
                            }
                        });

                        // Interactive Dotted Crop Framing Box for loaded images
                        if let Some(ref tex) = self.source_thumb_tex {
                            ui.add_space(8.0);
                            ui.group(|ui| {
                                ui.label(RichText::new("Source Framing Box (Drag to Pan)").strong());
                                let tex_size = tex.size_vec2();
                                let display_w = 260.0;
                                let display_h = display_w * (tex_size.y / tex_size.x);
                                let (rect, response) = ui.allocate_exact_size(Vec2::new(display_w, display_h), Sense::drag());

                                // Draw thumbnail image
                                ui.painter().image(tex.id(), rect, Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)), Color32::WHITE);

                                // Allow dragging directly on the thumbnail to pan
                                if response.dragged() {
                                    let delta = response.drag_delta();
                                    self.media_config.pan_x = (self.media_config.pan_x + delta.x / (display_w * 0.5)).clamp(-1.0, 1.0);
                                    self.media_config.pan_y = (self.media_config.pan_y + delta.y / (display_h * 0.5)).clamp(-1.0, 1.0);
                                    self.media_config.scale_mode = ScaleMode::CustomCrop;
                                    config_changed = true;
                                }

                                // Calculate and draw the dotted 9:16 crop rectangle
                                let zoom = if self.media_config.scale_mode == ScaleMode::CustomCrop { self.media_config.zoom } else { 1.0 };
                                let target_ratio = 720.0 / 1280.0; // 9:16
                                let box_h = (display_h / zoom).min(display_h);
                                let box_w = (box_h * target_ratio).min(display_w);

                                let max_pan_x = (display_w - box_w) / 2.0;
                                let max_pan_y = (display_h - box_h) / 2.0;

                                let center_x = rect.min.x + display_w / 2.0 + self.media_config.pan_x * max_pan_x;
                                let center_y = rect.min.y + display_h / 2.0 + self.media_config.pan_y * max_pan_y;

                                let crop_rect = Rect::from_center_size(Pos2::new(center_x, center_y), Vec2::new(box_w, box_h));

                                // Draw crop rect framing outline
                                let stroke = Stroke::new(2.0f32, Color32::from_rgb(255, 60, 60));
                                ui.painter().rect_stroke(crop_rect, 0.0, stroke, StrokeKind::Middle);
                            });
                        }

                        if config_changed {
                            self.sync_video_config();
                        }
                    }

                    StreamMode::Pattern => {
                        ui.heading("Test Pattern Generator");
                        ui.add_space(4.0);
                        ComboBox::from_id_salt("pattern_picker")
                            .selected_text(&self.selected_pattern)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.selected_pattern, "vertical-split".to_string(), "Vertical Split (Tear Test)");
                                ui.selectable_value(&mut self.selected_pattern, "colorbars".to_string(), "SMPTE Color Bars");
                                ui.selectable_value(&mut self.selected_pattern, "gradient".to_string(), "Rainbow Gradient");
                            });
                        ui.add_space(10.0);
                        ui.label("Ideal for validating tearing immunity and display color response.");
                    }
                }

                ui.separator();
                ui.heading("Sending");
                let before = self.method;
                ui.radio_value(&mut self.method, Method::Auto, "Automatic")
                    .on_hover_text("JPEG frames if the panel has the custom firmware, otherwise raw frames");
                ui.radio_value(&mut self.method, Method::Raw, "Raw frames (old method)")
                    .on_hover_text("Whole frames with a wait after each. Slower, works with every firmware");
                if self.method != before && self.stream.is_some() {
                    self.stop_streaming(String::new());
                    self.start_streaming();
                }
                let limit = Slider::new(&mut self.max_fps, 1..=NO_FPS_LIMIT)
                    .text("frames per second at most")
                    .custom_formatter(|n, _| if n >= f64::from(NO_FPS_LIMIT) { "no limit".into() } else { format!("{n}") });
                ui.add(limit);
                ui.add_space(6.0);
                if self.stream.is_some() && !self.stats.needs_pacing() {
                    ui.label("The custom firmware reports each frame it shows, so no wait is needed. To send fewer frames, lower the limit above.");
                    return;
                }
                let shortest = if self.allow_short_pacing { 0 } else { SAFE_PACING_MS };
                ui.add(Slider::new(&mut self.pacing_ms, shortest..=1000).text("ms wait after each frame"));
                if ui.checkbox(&mut self.allow_short_pacing, "Allow less than 200 ms (may tear)").changed()
                    && !self.allow_short_pacing
                {
                    self.pacing_ms = self.pacing_ms.max(SAFE_PACING_MS);
                }
                if self.pacing_ms < SAFE_PACING_MS {
                    ui.label(RichText::new(PACING_WARNING).small().color(Color32::from_rgb(255, 180, 60)));
                } else {
                    ui.label(RichText::new("200 to 250 ms do not tear with the patched firmware.").small().color(Color32::GRAY));
                }
            }));

        // Center Preview Panel
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Display Preview (720 × 1280)");
            ui.add_space(8.0);

            if let Some(tex) = &self.preview_texture {
                let panel = Vec2::new(FRAME_WIDTH as f32, FRAME_HEIGHT as f32);
                let scale = (ui.available_size() / panel).min_elem().max(0.1);
                ui.image((tex.id(), panel * scale));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_frames_of_a_new_playback_all_count() {
        assert_eq!(newly_dropped(None, (1, 9)), 0);
        assert_eq!(newly_dropped(Some((1, 9)), (1, 12)), 3);
        // Also when it has more than the one before already
        assert_eq!(newly_dropped(Some((1, 9)), (2, 12)), 12);
        assert_eq!(newly_dropped(Some((1, 9)), (2, 4)), 4);
        assert_eq!(newly_dropped(Some((1, 9)), (1, 0)), 0, "closed");
    }

    /// One redraw of a window with only the slider
    fn slider(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        position: Duration,
        duration: Duration,
        seek_to: &mut Option<f64>,
    ) -> (Rect, Option<Duration>) {
        let mut result = None;
        let input = egui::RawInput { events, ..Default::default() };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let (response, target) = position_slider(ui, position, duration, seek_to);
                result = Some((response.rect, target));
            });
        });
        result.unwrap()
    }

    #[test]
    fn only_the_user_moves_the_position() {
        let ctx = egui::Context::default();
        let mut seek_to = None;
        // Every millisecond up to an end that is not round
        let duration = Duration::from_micros(12_033_333);
        for ms in (0..12_033).map(Duration::from_millis).chain([duration]) {
            assert_eq!(slider(&ctx, vec![], ms, duration, &mut seek_to).1, None, "at {ms:?}");
        }

        let at = Duration::from_millis(1234);
        let rect = slider(&ctx, vec![], at, duration, &mut seek_to).0;
        let place = |x: f32| Pos2::new(rect.left() + x, rect.center().y);
        let button = |x, pressed| egui::Event::PointerButton {
            pos: place(x), button: egui::PointerButton::Primary, pressed, modifiers: Default::default(),
        };
        let mut targets = vec![];
        for event in [
            egui::Event::PointerMoved(place(20.0)),
            button(20.0, true),
            egui::Event::PointerMoved(place(40.0)),
            egui::Event::PointerMoved(place(60.0)),
            button(60.0, false),
        ] {
            targets.push(slider(&ctx, vec![event], at, duration, &mut seek_to).1);
        }
        assert!(targets[..4].iter().all(Option::is_none), "{targets:?}");
        assert!(targets[4].unwrap() > Duration::from_secs(4), "{targets:?}");
        assert_eq!((slider(&ctx, vec![], at, duration, &mut seek_to).1, seek_to), (None, None));
    }

    fn wait_until_open(app: &mut StreamGuiApp) {
        let start = Instant::now();
        while app.opening.is_some() {
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
            app.finish_opening();
        }
    }

    /// Plays the files of `X870E_VIDEOS` (separated by `:`) or a made-up one while the window is
    /// drawn, as the program does. Needs ffmpeg: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn a_video_goes_on_while_the_window_is_drawn() {
        let made_up = std::env::temp_dir().join(format!("x870e-lcd-stream-play-{}.mp4", std::process::id()));
        let files: Vec<PathBuf> = match std::env::var("X870E_VIDEOS") {
            Ok(files) => files.split(':').map(PathBuf::from).collect(),
            Err(_) => {
                let made = std::process::Command::new("ffmpeg")
                    .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=30:duration=6"])
                    .arg(&made_up)
                    .status();
                assert!(made.unwrap().success());
                vec![made_up.clone()]
            }
        };
        for file in files {
            let ctx = egui::Context::default();
            let mut app = StreamGuiApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None, true, None);
            app.mode = StreamMode::Media;
            app.load_media_file(file.clone(), &ctx);
            wait_until_open(&mut app);
            let position = |app: &StreamGuiApp| app.video_player.lock().unwrap().position().unwrap().0;
            let mut frame = vec![0; FRAME_RAW_SIZE];
            let mut frames = 0;
            // From the first picture on
            let mut start = None;
            let begin = Instant::now();
            while start.is_none_or(|s: Instant| s.elapsed() < Duration::from_secs(3)) {
                assert!(begin.elapsed() < Duration::from_secs(20), "no picture of {}", file.display());
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.position_slider(ui));
                });
                if app.video_player.lock().unwrap().take(&mut frame).unwrap() == Taken::Frame {
                    frames += 1;
                    start.get_or_insert_with(Instant::now);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            println!("{}: {frames} pictures, now at {:?}", file.display(), position(&app));
            assert!(frames > 70 && position(&app).abs_diff(Duration::from_secs(3)) < Duration::from_millis(500));
        }
        let _ = std::fs::remove_file(made_up);
    }

    /// Needs ffmpeg: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn a_picture_that_cannot_be_opened_leaves_the_video_alone() {
        let dir = std::env::temp_dir().join(format!("x870e-lcd-stream-gui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (video, picture) = (dir.join("a.mp4"), dir.join("a.png"));
        let made = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=30:duration=2"])
            .arg(&video)
            .status();
        assert!(made.unwrap().success());
        std::fs::write(&picture, "no picture").unwrap();

        let ctx = egui::Context::default();
        let mut app = StreamGuiApp::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None, true, None);
        let loaded = |app: &StreamGuiApp| app.video_player.lock().unwrap().position().is_some();
        app.load_media_file(video.clone(), &ctx);
        wait_until_open(&mut app);
        assert!(loaded(&app), "{}", app.status_message);
        app.load_media_file(picture.clone(), &ctx);
        assert!(app.status_message.contains("Image Load Error"));
        assert!(loaded(&app) && app.media_kind == MediaKind::Video && app.media_path.as_ref() == Some(&video));
        // As after a change of the settings that failed
        app.video_player.lock().unwrap().close();
        app.restart_video(&ctx);
        wait_until_open(&mut app);
        assert!(loaded(&app), "{}", app.status_message);
        // A picture that is chosen meanwhile stays.
        app.load_media_file(video, &ctx);
        image::RgbImage::new(8, 8).save(&picture).unwrap();
        app.load_media_file(picture, &ctx);
        std::thread::sleep(Duration::from_millis(500));
        app.finish_opening();
        assert!(!loaded(&app) && app.media_kind == MediaKind::Image);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
