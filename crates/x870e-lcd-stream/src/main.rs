//! ASUS ROG Crosshair X870E LCD Live Streamer (CLI & GUI).

mod clock;
mod font;
mod gui;
mod jpeg_transport;
mod media;
#[cfg(test)]
mod panel_model;
mod playback;
mod renderer;
mod streamer;
mod transport;
mod video;

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use x870e_lcd_core::jpeg_stream::{self, query_support, Reason, ReportLink, Support};
use x870e_lcd_core::{Feature, HardwareMonitor, HidChannel, LcdDevice, FRAME_RAW_SIZE};

use crate::gui::StreamGuiApp;
use crate::clock::SystemClock;
use crate::playback::{Playback, RawPipe, Taken};
use crate::renderer::{DashboardData, ThemeColor};
use crate::streamer::{PACING_WARNING, SAFE_PACING_MS};

/// Time between two readings of the sensors
const SENSOR_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Parser)]
#[command(name = "x870e-lcd-stream")]
#[command(about = "Live video, telemetry dashboard, and media streaming utility for the LCD of the ASUS ROG X870E Extreme")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch the interactive graphical streaming control panel (default if no command given)
    Gui {
        /// Run without the panel: a stream goes nowhere
        #[arg(long)]
        demo: bool,

        /// With --demo: save pictures of the window to this directory and quit
        #[arg(long, requires = "demo")]
        screenshots: Option<PathBuf>,
    },

    /// Stream live system telemetry dashboard (clock, CPU, GPU, RAM)
    Dashboard {
        /// Header title text
        #[arg(short, long, default_value = "ROG CROSSHAIR X870E")]
        title: String,

        /// Dashboard theme color (rog, cyber, matrix, amber, purple)
        #[arg(long, default_value = "rog")]
        theme: String,

        /// Asset pack for the font and the background: a name, or "none". Without this
        /// option the pack selected in x870e-lcd-gui is used
        #[arg(long)]
        pack: Option<String>,

        /// Wait after each frame in milliseconds. Below 200 the picture can tear
        #[arg(short, long, default_value_t = 250)]
        pacing_ms: u64,
    },

    /// Stream video file (MP4, MKV, WebM, GIF, etc.) directly to the ROG LCD panel
    Video {
        /// Path to the video file
        path: PathBuf,

        /// Wait after each frame in milliseconds. Below 200 the picture can tear
        #[arg(short, long, default_value_t = 200)]
        pacing_ms: u64,

        /// Scaling mode: fill (crop to 9:16), fit (letterbox), stretch
        #[arg(long, default_value = "fill")]
        scale: String,

        /// Rotation in degrees: 0, 90, 180, 270
        #[arg(long, default_value_t = 0)]
        rotation: u32,
    },

    /// Stream test pattern (vertical-split, colorbars, gradient)
    Pattern {
        /// Pattern name
        #[arg(default_value = "vertical-split")]
        pattern: String,

        /// Wait after each frame in milliseconds. Below 200 the picture can tear
        #[arg(short, long, default_value_t = 250)]
        pacing_ms: u64,
    },

    /// Stream a static image
    Image {
        /// Path to the image file
        path: PathBuf,

        /// Crop to fill display instead of letterboxing
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        fill: bool,
    },

    /// Show the counters, timings and clocks of a panel with the custom firmware. Works while
    /// another program streams
    Diag {
        /// Set counters and timings to zero after showing them
        #[arg(long)]
        reset: bool,
    },

    /// Read raw 720x1280 BGRA8888 frames from standard input (e.g. piped from ffmpeg)
    Pipe {
        /// Wait after each frame in milliseconds. Below 200 the picture can tear
        #[arg(short, long, default_value_t = 250)]
        pacing_ms: u64,

        /// Frames per second of the input. Without this option each frame counts as due when
        /// it arrives, so the writing program must keep the time (ffmpeg -re)
        #[arg(long, value_parser = parse_fps)]
        fps: Option<f64>,
    },
}

fn parse_fps(text: &str) -> Result<f64, String> {
    text.parse().ok().filter(|fps| (0.1..=1000.0).contains(fps)).ok_or("not a number from 0.1 to 1000".into())
}

/// Main entry point for the x870e-lcd-stream application.
fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();

    match cli.command {
        None => launch_gui(false, None),
        Some(Commands::Gui { demo, screenshots }) => launch_gui(demo, screenshots),
        Some(Commands::Dashboard { title, theme, pack, pacing_ms }) => {
            load_pack(pack.as_deref())?;
            run_cli_dashboard(title, &theme, pacing_ms)
        },
        Some(Commands::Video { path, pacing_ms, scale, rotation }) => run_cli_video(&path, pacing_ms, &scale, rotation),
        Some(Commands::Pattern { pattern, pacing_ms }) => run_cli_pattern(&pattern, pacing_ms),
        Some(Commands::Image { path, fill }) => run_cli_image(&path, fill),
        Some(Commands::Diag { reset }) => run_cli_diag(reset),
        Some(Commands::Pipe { pacing_ms, fps }) => run_cli_pipe(pacing_ms, fps),
    }
}

/// Loads an asset pack for the dashboard and returns its name. `None`: the pack the user
/// selected in x870e-lcd-gui, if any.
fn load_pack(name: Option<&str>) -> Result<Option<String>> {
    use x870e_lcd_assets::{pack, packs_dir, AssetPack, Skin};
    let dir = packs_dir();
    let id = match name {
        Some("none") => None,
        Some(name) => Some(name.to_string()),
        None => pack::selected_pack(&dir),
    };
    let Some(id) = id else { return Ok(None) };
    pack::check_pack_id(&id)?;
    pack::restore_moved_packs(&dir);
    let pack = AssetPack::open(&dir.join(&id)).with_context(|| format!("Asset pack \"{id}\""))?;
    let skin = Skin::from_pack(&pack);
    skin.problems.iter().for_each(|p| tracing::warn!("Asset pack \"{id}\": {p}"));
    println!("Using the asset pack \"{id}\".");
    renderer::set_skin(Some(skin));
    Ok(Some(id))
}

/// Launches the interactive desktop GUI for the LCD live streamer.
fn launch_gui(demo: bool, screenshots: Option<PathBuf>) -> Result<()> {
    // A pack that cannot be used must not keep the window from opening.
    let pack = load_pack(None).unwrap_or_else(|e| {
        tracing::warn!("{e:#}");
        None
    });
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("ROG X870E LCD Live Streamer")
            .with_inner_size(eframe::egui::Vec2::new(960.0, 780.0))
            .with_min_inner_size(eframe::egui::Vec2::new(760.0, 600.0)),
        ..Default::default()
    };

    eframe::run_native(
        "ROG X870E LCD Live Streamer",
        options,
        Box::new(move |cc| Ok(Box::new(StreamGuiApp::new(cc, pack, demo, screenshots)))),
    )
    .map_err(|e| anyhow::anyhow!("GUI error: {}", e))
}

/// Streams real-time hardware telemetry dashboard to the LCD panel via CLI.
fn run_cli_dashboard(title: String, theme_name: &str, pacing_ms: u64) -> Result<()> {
    let theme = ThemeColor::parse(theme_name).unwrap_or(ThemeColor::RogRed);

    let mut hw_mon = HardwareMonitor::new();
    let snap = hw_mon.refresh();

    let mut dash_data = DashboardData::default();
    dash_data.title = title;
    dash_data.theme = theme;
    dash_data.cpu_name = snap.cpu_name;
    dash_data.pacing_ms = pacing_ms;

    println!("Starting live dashboard stream to ROG X870E LCD (pacing: {}ms)...", pacing_ms);
    println!("Press Ctrl+C to stop.");

    let mut last_reading: Option<Instant> = None;
    let handle = streamer::start_stream(
        move |buf: &mut Vec<u8>, stats: &streamer::StreamerStats| {
            if last_reading.is_some_and(|t| t.elapsed() < SENSOR_INTERVAL) {
                return Ok(Taken::Nothing);
            }
            last_reading = Some(Instant::now());
            let snap = hw_mon.refresh();
            dash_data.cpu_usage = snap.cpu_usage_pct;
            if let Some(t) = snap.cpu_temp_c {
                dash_data.cpu_temp = t;
            }
            if snap.cpu_freq_mhz > 0 {
                dash_data.cpu_freq_mhz = snap.cpu_freq_mhz as f32;
            }
            dash_data.mem_used_gb = snap.ram_used_gb;
            dash_data.mem_total_gb = snap.ram_total_gb;

            dash_data.gpu_name = snap.gpu_name;
            if let Some(u) = snap.gpu_usage_pct { dash_data.gpu_usage = u; }
            if let Some(t) = snap.gpu_temp_c { dash_data.gpu_temp = t; }
            if let Some(v) = snap.gpu_mem_used_gb { dash_data.gpu_vram_used_gb = v; }
            if let Some(tot) = snap.gpu_mem_total_gb { dash_data.gpu_vram_total_gb = tot; }

            dash_data.net_rx_kbps = snap.net_rx_kbps;
            dash_data.net_tx_kbps = snap.net_tx_kbps;
            dash_data.fps = stats.fps();
            if !stats.needs_pacing() {
                dash_data.pacing_ms = 0;
            }

            renderer::render_dashboard(&dash_data, buf);
            Ok(Taken::Frame)
        },
        pacing_ms,
        |_| {},
    )?;

    // Wait for Ctrl+C or worker termination
    wait_for_stream(handle)
}

fn warn_about_pacing(pacing_ms: u64) {
    if pacing_ms < SAFE_PACING_MS {
        eprintln!("Warning: {PACING_WARNING}");
    }
}

/// Waits until the stream ends or Ctrl+C is pressed, and shows its numbers.
fn wait_for_stream(mut handle: streamer::StreamerHandle) -> Result<()> {
    let stats = handle.stats().clone();
    if let Some(mode) = stats.mode() {
        println!("{}", mode.message());
    }
    if stats.needs_pacing() {
        warn_about_pacing(stats.pacing_ms.load(std::sync::atomic::Ordering::Relaxed));
    }
    let running = stats.running.clone();
    let _ = ctrlc::set_handler(move || {
        running.store(false, std::sync::atomic::Ordering::SeqCst);
    });

    let live = io::stdout().is_terminal();
    while stats.is_running() {
        if live {
            print!("\r\x1b[K{}", stats.summary());
            let _ = io::stdout().flush();
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    handle.stop();
    println!("{}{}", if live { "\r\x1b[K" } else { "" }, stats.summary());
    match stats.error() {
        Some(error) => bail!("Streaming failed: {error}"),
        None => Ok(()),
    }
}

/// Plays and streams a video file to the LCD panel via CLI.
fn run_cli_video(path: &PathBuf, pacing_ms: u64, scale: &str, rotation: u32) -> Result<()> {
    let mut config = media::MediaConfig::default();
    config.scale_mode = match scale.to_lowercase().as_str() {
        "fit" | "letterbox" => media::ScaleMode::Fit,
        "stretch" => media::ScaleMode::Stretch,
        _ => media::ScaleMode::Fill,
    };
    config.rotation = match rotation {
        90 => media::Rotation::Rot90,
        180 => media::Rotation::Rot180,
        270 => media::Rotation::Rot270,
        _ => media::Rotation::Rot0,
    };

    println!("Streaming video '{}' to ROG X870E LCD (pacing: {}ms)...", path.display(), pacing_ms);
    println!("Press Ctrl+C to stop.");

    wait_for_stream(streamer::start_playback(|| video::play_file(path, &config, &SystemClock::new()), pacing_ms)?)
}

/// Streams a dynamic test pattern to the LCD panel via CLI.
fn run_cli_pattern(pattern: &str, pacing_ms: u64) -> Result<()> {
    let pattern_owned = pattern.to_string();
    let mut frame_count = 0u32;

    println!("Streaming pattern '{}' to ROG X870E LCD...", pattern);
    println!("Press Ctrl+C to stop.");

    let handle = streamer::start_stream(
        move |buf: &mut Vec<u8>, _: &streamer::StreamerStats| {
            renderer::render_pattern(&pattern_owned, frame_count, buf);
            frame_count = frame_count.wrapping_add(1);
            Ok(Taken::Frame)
        },
        pacing_ms,
        |_| {},
    )?;

    wait_for_stream(handle)
}

/// Renders and displays a single static image on the LCD panel via FrameStream mode.
fn run_cli_image(path: &PathBuf, fill: bool) -> Result<()> {
    let img = image::open(path).with_context(|| format!("Failed to open image file: {}", path.display()))?;
    let mut frame_buf = vec![0u8; FRAME_RAW_SIZE];
    renderer::image_to_bgra(&img, &mut frame_buf, fill);

    let device = LcdDevice::open_for(Feature::Streaming)?;
    device.enter_frame_stream()?;

    println!("Displaying image from {} on LCD panel...", path.display());
    device.send_stream_frame(&frame_buf)?;
    println!("Image rendered cleanly in FrameStream mode.");

    Ok(())
}

/// Shows the numbers the custom firmware keeps about its stream.
fn run_cli_diag(reset: bool) -> Result<()> {
    let mut link = HidChannel::open().context("Failed to open ASUS ROG X870E LCD panel")?;
    print!("{}", diagnostics(&mut link, reset)?);
    Ok(())
}

fn diagnostics(link: &mut dyn ReportLink, reset: bool) -> Result<String> {
    let c = match query_support(link)? {
        Support::Yes(capabilities) => capabilities,
        Support::No => bail!("The panel's firmware has no diagnostics: they need the custom firmware built with STREAM=1"),
        Support::NoAnswer => bail!("The panel does not answer"),
    };
    if c.version != jpeg_stream::VERSION {
        bail!(
            "The panel's JPEG stream has version {}, this program knows version {}. Update the older of the two",
            c.version,
            jpeg_stream::VERSION
        );
    }
    let mut text = format!(
        "JPEG stream version {}: {}x{}, {} buffers of {} KB\nState: {}\n\n",
        c.version,
        c.width,
        c.height,
        c.buffers,
        c.buffer_size / 1024,
        if c.reason == Reason::NONE { "ready".to_string() } else { c.reason.to_string() },
    );
    let mut pages = [[0; 15]; jpeg_stream::DIAGNOSTIC_PAGES as usize];
    for (number, page) in pages.iter_mut().enumerate() {
        *page = jpeg_stream::query_diagnostics(link, number as u8)?;
    }
    text += &jpeg_stream::describe_diagnostics(&pages);
    text.push('\n');
    if reset {
        link.write_report(&jpeg_stream::packet_reset_statistics())?;
        text += "\nCounters and timings are zero again.\n";
    }
    Ok(text)
}

/// Streams raw 720x1280 BGRA frames read from standard input to the LCD panel.
fn run_cli_pipe(pacing_ms: u64, fps: Option<f64>) -> Result<()> {
    if io::stdin().is_terminal() {
        bail!("No input. Pipe raw 720x1280 BGRA frames into this command, for example from ffmpeg");
    }
    println!("Streaming raw 720x1280 BGRA frames from stdin (pacing: {pacing_ms}ms)...");
    let play = || {
        let pipe = RawPipe { input: io::stdin(), fps, frames: 0 };
        Ok(Playback::start(pipe, FRAME_RAW_SIZE, &SystemClock::new()))
    };
    wait_for_stream(streamer::start_playback(play, pacing_ms)?)
}
