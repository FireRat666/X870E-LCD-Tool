mod animation;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

use image::DynamicImage;

use x870e_lcd_assets::{extract::extract, list_packs, pack::{check_pack_id, restore_moved_packs}, packs_dir, AssetPack, Skin};
use x870e_lcd_core::flash_backup::{backup_preload, Progress};
use x870e_lcd_core::{
    config_dir, encode_to_jpeg, process_image, DisplayMode, Feature, FitMode, HardwareMonitor, HwLayout, LcdDevice,
    SensorMetric, SlotCatalog, SlotEntry, CUSTOM_SLOT_COUNT,
};

#[derive(Parser)]
#[command(name = "x870e-lcd")]
#[command(about = "Linux management CLI for ASUS ROG Crosshair X870E Motherboard 5\" LCD Panels")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Check if the LCD panel is detected and reachable
    Info,

    /// Set display operational mode
    Mode {
        #[arg(value_enum)]
        mode: CliMode,

        /// Preset index for default wallpaper (0..5), custom slot (0..31), or animation preset (0..1)
        #[arg(short, long, default_value_t = 0)]
        index: u8,

        /// Hardware monitor layout (single, dual, triple, multi)
        #[arg(short, long, value_enum, default_value_t = CliHwLayout::Triple)]
        layout: CliHwLayout,

        /// Theme (0..3; 4 shows the BIOS Flashback video; multi always uses 3)
        #[arg(short, long, default_value_t = 2)]
        theme: u8,
    },

    /// Set backlight brightness level (0 - 100)
    Brightness {
        #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
        level: u8,

        /// Keep default wallpaper visible on standby power when PC sleeps or is soft-off
        #[arg(long)]
        standby_wallpaper: Option<bool>,
    },

    /// Configure whether default wallpaper remains on during sleep/hibernate/soft-off
    StandbyWallpaper {
        #[arg(action = clap::ArgAction::Set)]
        enabled: bool,
    },

    /// Erase custom flashed image from SPI flash slot
    Erase {
        /// Custom flash slot to erase (0..31)
        #[arg(short, long, default_value_t = 0, value_parser = parse_slot)]
        slot: u8,
    },

    /// List all custom images registered in the local slot catalog
    ListImages,

    /// Upload and display a custom image (PNG, JPEG, WebP, BMP, GIF)
    SetImage {
        /// Path to image file
        path: PathBuf,

        /// Fit mode for scaling to 720x1280
        #[arg(short, long, value_enum, default_value_t = CliFitMode::Cover)]
        fit: CliFitMode,

        /// JPEG quality (1 - 100)
        #[arg(short, long, default_value_t = 90)]
        quality: u8,

        /// Custom storage slot on panel (0..=31). If omitted, automatically selects next free slot.
        #[arg(short, long, value_parser = parse_slot)]
        slot: Option<u8>,
    },

    /// Copy the panel's preload image (56 MB: animations, wallpapers, theme backgrounds) to a
    /// file. Only reads. Needs the custom firmware built with FLASH_READ=1,
    /// which only exists for the X870E Extreme
    BackupFlash {
        /// The new file. Default: backup/preload.bin in the configuration directory
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Extract, list and check asset packs (images, fonts, animations) of the X870E Extreme. Does not use the panel
    Assets {
        #[command(subcommand)]
        command: AssetCommands,
    },

    /// Your own animations: full screen, behind the hardware monitor, at the start and on standby.
    /// Needs the custom firmware built with ANIM=1, which only exists for the X870E Extreme
    Animation {
        #[command(subcommand)]
        command: animation::AnimationCommands,
    },

    /// Run hardware telemetry daemon, updating CPU/GPU/fan stats
    Monitor {
        /// Update interval in seconds
        #[arg(short, long, default_value_t = 1.0)]
        interval: f32,

        /// Layout style
        #[arg(short, long, value_enum, default_value_t = CliHwLayout::Triple)]
        layout: CliHwLayout,

        /// Theme (0..3; 4 shows the BIOS Flashback video; multi always uses 3)
        #[arg(short, long, default_value_t = 3)]
        theme: u8,

        /// Temperature threshold in Celsius for visual warning alert (e.g. 75, 80, 85, 90, 95, 100)
        #[arg(long)]
        temp_warning: Option<u32>,
    },
}

#[derive(Subcommand)]
enum AssetCommands {
    /// Make an asset pack from your own firmware file
    Extract {
        /// The firmware file (for example ALDR4-S7R7-0109.bin): fonts and icons
        firmware: PathBuf,

        /// The separate 56 MB preload image: animations, wallpapers and theme backgrounds
        #[arg(long)]
        preload: Option<PathBuf>,

        /// ASUS's "MB Manager" (MB_ModelApp_*.zip as downloaded, or the installed
        /// "ASUS MB Manager.exe"): the wallpapers and small previews of the animations,
        /// for those who have no preload image
        #[arg(long)]
        mb_manager: Option<PathBuf>,

        /// Name of the new pack
        #[arg(short, long, default_value = "firmware")]
        name: String,

        /// Replace a pack of that name
        #[arg(long)]
        force: bool,
    },

    /// List the installed packs
    List,

    /// Read every asset of a pack and report what is wrong or missing
    Check {
        /// Name of an installed pack, or the path of a directory
        pack: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliMode {
    Off,
    Monitor,
    Animation,
    DefaultWallpaper,
    CustomSlot,
    Image, // Alias for CustomSlot
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliFitMode {
    Cover,
    Fit,
    Stretch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliHwLayout {
    Single,
    Dual,
    Triple,
    Multi,
}

impl From<CliFitMode> for FitMode {
    /// Converts a CLI fit mode argument into the core library [`FitMode`].
    fn from(mode: CliFitMode) -> Self {
        match mode {
            CliFitMode::Cover => FitMode::Cover,
            CliFitMode::Fit => FitMode::Fit,
            CliFitMode::Stretch => FitMode::Stretch,
        }
    }
}

impl From<CliHwLayout> for HwLayout {
    /// Converts a CLI hardware layout argument into the core library [`HwLayout`].
    fn from(layout: CliHwLayout) -> Self {
        match layout {
            CliHwLayout::Single => HwLayout::Single,
            CliHwLayout::Dual => HwLayout::Dual,
            CliHwLayout::Triple => HwLayout::Triple,
            CliHwLayout::Multi => HwLayout::Multi,
        }
    }
}

/// Entry point for the `x870e-lcd` command-line utility.
fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()))
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Info => {
            println!("Connecting to ASUS Motherboard LCD Panel...");
            let dev = LcdDevice::open().context("Failed to connect to LCD panel. Ensure udev rules are installed.")?;
            println!(
                "✓ Found and connected to ASUS {} (0b05:{:04x})!",
                dev.model().display_name(),
                dev.model().product_id()
            );
            println!("  Resolution: 720 x 1280 (Portrait)");
            println!("  Interfaces: Interface 0 (Bulk EP2 OUT) & Interface 1 (HID Report 0xEC)");
        }

        Commands::Mode { mode, index, layout, mut theme } => {
            let dev = LcdDevice::open()?;
            let hw_layout: HwLayout = layout.into();
            theme = if hw_layout == HwLayout::Multi { 3 } else { theme.min(4) };
            match mode {
                CliMode::Off => dev.set_mode(DisplayMode::Off)?,
                CliMode::Monitor => dev.init_hw_monitor(hw_layout, theme)?,
                CliMode::Animation => {
                    let clamped = index.min(1);
                    dev.set_mode(DisplayMode::Animation(clamped))?;
                }
                CliMode::DefaultWallpaper => {
                    let clamped = index.min(5);
                    dev.set_mode(DisplayMode::DefaultWallpaper(clamped))?;
                }
                CliMode::CustomSlot | CliMode::Image => {
                    dev.set_mode(DisplayMode::CustomSlot(index))?;
                }
            }
            println!("✓ Display mode set successfully!");
        }

        Commands::Brightness { level, standby_wallpaper } => {
            LcdDevice::open()?.set_display_options(Some(level), standby_wallpaper)?;
            match standby_wallpaper {
                Some(on) => println!("✓ Backlight brightness set to {level}% (Standby Wallpaper: {})", if on { "ON" } else { "OFF" }),
                None => println!("✓ Backlight brightness set to {level}%"),
            }
        }

        Commands::StandbyWallpaper { enabled } => {
            LcdDevice::open()?.set_display_options(None, Some(enabled))?;
            println!("✓ Sleep/Standby wallpaper configured to: {}", if enabled { "ENABLED" } else { "DISABLED" });
        }

        Commands::Erase { slot } => {
            println!("Erasing custom image from motherboard SPI flash slot {}...", slot);
            let dev = LcdDevice::open()?;
            dev.delete_custom_image_slot(slot)?;
            let mut catalog = SlotCatalog::load();
            catalog.remove_slot(slot).context("Failed to update slot catalog")?;
            println!("✓ Custom image slot {} erased from SPI flash and catalog! Screen reverted to factory default wallpaper.", slot);
        }

        Commands::ListImages => {
            let catalog = SlotCatalog::load();
            if catalog.slots.is_empty() {
                println!("No custom images recorded in local catalog (0 / {CUSTOM_SLOT_COUNT} slots used).");
                println!("Use `x870e-lcd set-image <PATH>` to upload images.");
            } else {
                println!("Installed Custom Images ({}/{CUSTOM_SLOT_COUNT} slots used):", catalog.slots.len());
                println!("{:<6} {:<24} {:<10} {:<24}", "Slot", "Title", "Size", "Original File");
                println!("{:-<6} {:-<24} {:-<10} {:-<24}", "", "", "", "");
                for (slot, entry) in &catalog.slots {
                    let size_str = format!("{:.1} KB", entry.file_size_bytes as f64 / 1024.0);
                    println!("{:<6} {:<24} {:<10} {:<24}", slot, entry.title, size_str, entry.original_filename);
                }
            }
        }

        Commands::SetImage { path, fit, quality, slot } => {
            if !path.exists() {
                anyhow::bail!("Image file not found: {:?}", path);
            }
            let mut catalog = SlotCatalog::load();
            let target_slot = match slot {
                Some(s) => s,
                None => catalog.next_free_slot().context("All 32 custom image slots are in use. Erase one, or choose one to overwrite with --slot")?,
            };
            if slot.is_none() {
                println!("Auto-allocated next available slot: Slot {}", target_slot);
            }

            println!("Loading and processing {:?} (Fit: {:?}, Quality: {})...", path, fit, quality);
            let img = image::open(&path).context("Failed to open image file")?;
            let processed = process_image(&img, fit.into());
            let jpeg_data = encode_to_jpeg(&processed, quality).context("Failed to encode JPEG")?;
            println!("Encoded YUV 4:2:0 JPEG with standard JFIF components: {} bytes. Uploading to custom slot {}...", jpeg_data.len(), target_slot);

            let dev = LcdDevice::open()?;
            dev.upload_and_display_jpeg(&jpeg_data, target_slot)?;

            let filename = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| format!("slot_{target_slot}"));
            let entry = SlotEntry::new(target_slot, &filename, jpeg_data.len());
            let dyn_img = DynamicImage::ImageRgb8(processed);
            catalog.add_slot(entry, &dyn_img).context("Failed to update slot catalog")?;

            println!("✓ Image successfully uploaded and active in slot {}!", target_slot);
        }

        Commands::BackupFlash { output } => {
            let output = output.unwrap_or_else(|| config_dir().join("backup").join("preload.bin"));
            run_backup(&output)?;
        }

        Commands::Assets { command } => run_assets(command)?,

        Commands::Animation { command } => animation::run(command)?,

        Commands::Monitor { interval, layout, mut theme, temp_warning } => {
            let hw_layout: HwLayout = layout.into();
            theme = if hw_layout == HwLayout::Multi { 3 } else { theme.min(4) };
            println!("Initializing hardware monitor mode ({:?}, theme {})...", hw_layout, theme);
            let dev = LcdDevice::open()?;
            dev.init_hw_monitor(hw_layout, theme)?;

            if let Some(threshold) = temp_warning {
                println!("Temperature warning alert enabled at threshold: {}°C", threshold);
            }

            let mut hwmon = HardwareMonitor::new();
            println!("Starting telemetry update loop (every {:.1}s). Press Ctrl+C to stop.", interval);

            let delay = Duration::from_secs_f32(interval.max(0.2));
            loop {
                let snap = hwmon.refresh();
                
                // Check if any monitored temperature exceeds warning threshold
                let is_warning = if let Some(thresh) = temp_warning {
                    snap.cpu_temp_c.map(|t| t as u32 >= thresh).unwrap_or(false)
                        || snap.gpu_temp_c.map(|t| t as u32 >= thresh).unwrap_or(false)
                } else {
                    false
                };

                match hw_layout {
                    HwLayout::Single => {
                        let (lbl, val) = if is_warning {
                            ("TEMP WARN", format!("{:.1}\u{2103} !", snap.cpu_temp_c.unwrap_or(0.0)))
                        } else {
                            SensorMetric::CpuTemp.format(&snap)
                        };
                        let _ = dev.update_telemetry_slot(0, &lbl, &val);
                    }
                    HwLayout::Dual => {
                        let (l0, v0) = if is_warning {
                            ("CPU WARN", format!("{:.1}\u{2103} !", snap.cpu_temp_c.unwrap_or(0.0)))
                        } else {
                            SensorMetric::CpuTemp.format(&snap)
                        };
                        let (l1, v1) = SensorMetric::GpuTemp.format(&snap);
                        let _ = dev.update_telemetry_slot(0, &l0, &v0);
                        let _ = dev.update_telemetry_slot(1, &l1, &v1);
                    }
                    HwLayout::Triple => {
                        let (l0, v0) = if is_warning {
                            ("CPU WARN", format!("{:.1}\u{2103} !", snap.cpu_temp_c.unwrap_or(0.0)))
                        } else {
                            SensorMetric::CpuTemp.format(&snap)
                        };
                        let (l1, v1) = SensorMetric::GpuTemp.format(&snap);
                        let (l2, v2) = SensorMetric::RamUsage.format(&snap);
                        let _ = dev.update_telemetry_slot(0, &l0, &v0);
                        let _ = dev.update_telemetry_slot(1, &l1, &v1);
                        let _ = dev.update_telemetry_slot(2, &l2, &v2);
                    }
                    HwLayout::Multi => {
                        let (l0, v0) = if is_warning {
                            ("TEMP ALERT", "OVERHEAT".to_string())
                        } else {
                            SensorMetric::CpuModel.format(&snap)
                        };
                        let (l1, v1) = SensorMetric::GpuTemp.format(&snap);
                        let (l2, v2) = SensorMetric::GpuUsage.format(&snap);
                        let (l3, v3) = SensorMetric::CpuTemp.format(&snap);
                        let (l4, v4) = SensorMetric::RamUsage.format(&snap);
                        let _ = dev.update_telemetry_slot(0, &l0, &v0);
                        let _ = dev.update_telemetry_slot(1, &l1, &v1);
                        let _ = dev.update_telemetry_slot(2, &l2, &v2);
                        let _ = dev.update_telemetry_slot(3, &l3, &v3);
                        let _ = dev.update_telemetry_slot(4, &l4, &v4);
                    }
                }

                sleep(delay);
            }
        }
    }

    Ok(())
}

fn parse_slot(text: &str) -> Result<u8, String> {
    let last = CUSTOM_SLOT_COUNT - 1;
    text.parse()
        .ok()
        .filter(|slot| (0..=last).contains(slot))
        .ok_or_else(|| format!("the panel has the custom image slots 0 to {last}"))
}

/// The speed of a copy. Each part of it counts its own bytes, some of them from the beginning.
#[derive(Default)]
struct Speed {
    /// Name of the part, bytes and time at its first look
    first: Option<(&'static str, u32, Duration)>,
    last: u32,
}

impl Speed {
    /// Megabytes per second since the first look at this part
    fn update(&mut self, part: &'static str, done: u32, now: Duration) -> f64 {
        let same = self.first.filter(|first| first.0 == part && done >= self.last);
        let (_, bytes, time) = *self.first.insert(same.unwrap_or((part, done, now)));
        self.last = done;
        let seconds = now.saturating_sub(time).as_secs_f64();
        if seconds > 0.0 { f64::from(done - bytes) / 1e6 / seconds } else { 0.0 }
    }
}

fn run_backup(output: &Path) -> Result<()> {
    let mut device = LcdDevice::open_for(Feature::FlashBackup).context("Failed to connect to LCD panel")?;
    println!("Copying the preload image to {}", output.display());
    let (start, mut speed) = (Instant::now(), Speed::default());
    let result = backup_preload(&mut device, output, &mut |progress| {
        let (text, done, total) = match progress {
            Progress::Resumed(done) => {
                println!("Continuing an earlier copy at {:.1} MB", f64::from(done) / 1e6);
                return;
            }
            Progress::Read { done, total } => ("Read", done, total),
            Progress::Comparing { done, total } => ("Read again and compared", done, total),
        };
        // Every 16th block, about once per megabyte
        if done % 0x10_0000 == 0 || done == total {
            let speed = speed.update(text, done, start.elapsed());
            print!(
                "\r\x1b[K{text} {:.1} of {:.1} MB ({} %), {speed:.1} MB/s",
                f64::from(done) / 1e6,
                f64::from(total) / 1e6,
                u64::from(done) * 100 / u64::from(total)
            );
            let _ = std::io::stdout().flush();
        }
    });
    println!();
    if result.is_err() && speed.first.is_some() {
        eprintln!("The backup is not complete. The same command continues where it stopped.");
    }
    result.context("No backup was made")?;
    println!("✓ The checksum is right: {}", output.display());
    println!("  Its animations and wallpapers: x870e-lcd assets extract <FIRMWARE> --preload {}", output.display());
    println!("  The image belongs to ASUS: keep it to yourself.");
    Ok(())
}

fn run_assets(command: AssetCommands) -> Result<()> {
    let dir = packs_dir();
    match command {
        AssetCommands::Extract { firmware, preload, mb_manager, name, force } => {
            let done = extract(&firmware, preload.as_deref(), mb_manager.as_deref(), &dir, &name, force)
                .with_context(|| format!("Could not extract {} (--force replaces a pack)", firmware.display()))?;
            println!(
                "✓ Extracted {} images, {} fonts and {} animations of {} to {}",
                done.images, done.fonts, done.animations, done.firmware, done.path.display()
            );
            if preload.is_none() && mb_manager.is_some() {
                println!("  The animations are small previews. The real ones are in the preload image (--preload).");
            } else if preload.is_none() {
                println!(
                    "  The firmware file has no animations, wallpapers or theme backgrounds. They are\n  \
                     in the panel's separate preload image (--preload)."
                );
            }
            println!("  They are the X870E Extreme's: the panel of a Glacial can look different.");
            println!("  These assets belong to ASUS: keep the pack to yourself.");
        }

        AssetCommands::List => {
            let packs = list_packs(&dir);
            println!("{} pack(s) in {}", packs.len(), dir.display());
            for pack in packs {
                match pack.manifest {
                    Ok(m) => println!(
                        "{:<24} {} ({} images, {} fonts, {} animations)",
                        pack.id, m.name, m.images.len(), m.fonts.len(), m.animations.len()
                    ),
                    Err(e) => println!("{:<24} cannot be used: {e}", pack.id),
                }
            }
        }

        AssetCommands::Check { pack } => {
            restore_moved_packs(&dir);
            let pack = AssetPack::open(&pack_path(&dir, pack))?;
            let skin = Skin::from_pack(&pack);
            let problems = all_problems(pack.problems(), &skin.problems);
            problems.iter().for_each(|p| println!("✗ {p}"));
            println!("Not in the pack: {}", skin.missing().join(", "));
            anyhow::ensure!(problems.is_empty(), "{} asset(s) cannot be used", problems.len());
            println!("✓ All assets of \"{}\" can be used.", pack.manifest.name);
        }
    }
    Ok(())
}

/// Where a pack is: an installed one if `pack` is the name of one, else the path itself.
fn pack_path(dir: &Path, pack: PathBuf) -> PathBuf {
    let name = pack.to_str().is_some_and(|name| check_pack_id(name).is_ok());
    let installed = dir.join(&pack);
    if name && installed.is_dir() { installed } else { pack }
}

/// What is wrong with single assets, and what goes wrong only when all are used together, such
/// as too much memory. The same problem is told once.
fn all_problems(mut single: Vec<String>, together: &[String]) -> Vec<String> {
    for problem in together {
        if !single.contains(problem) {
            single.push(problem.clone());
        }
    }
    single
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_name_means_an_installed_pack() {
        let dir = std::env::temp_dir().join(format!("x870e-names-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("mine")).unwrap();
        let path = |pack: &str| pack_path(&dir, pack.into());
        assert_eq!(path("mine"), dir.join("mine"));
        for other in [".", "./mine", "..", "mine/", "/mine", "elsewhere"] {
            assert_eq!(path(other).as_os_str(), other);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_part_of_a_copy_has_its_own_speed() {
        let (mut speed, s) = (Speed::default(), Duration::from_secs);
        assert_eq!(speed.update("read", 20_000_000, s(5)), 0.0);
        assert_eq!(speed.update("read", 26_000_000, s(7)), 3.0);
        assert_eq!(speed.update("compared", 1_000_000, s(8)), 0.0);
        assert_eq!(speed.update("compared", 5_000_000, s(10)), 2.0);
        // Compared once more, after a wrong checksum
        assert_eq!(speed.update("compared", 1_000_000, s(11)), 0.0);
        assert_eq!(speed.update("compared", 2_000_000, s(12)), 1.0);
    }

    #[test]
    fn check_tells_every_problem_once() {
        let text = |t: &[&str]| t.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        assert_eq!(all_problems(text(&["a", "b"]), &text(&["b", "memory"])), ["a", "b", "memory"]);
        assert!(all_problems(vec![], &[]).is_empty());
    }

    /// Only parses the arguments: nothing here opens the device.
    #[test]
    fn slots_are_checked_before_anything_runs() {
        for slot in ["32", "255", "-1", "x"] {
            for command in [vec!["erase"], vec!["set-image", "a.png"]] {
                let slot = format!("--slot={slot}");
                let args = ["x870e-lcd"].into_iter().chain(command).chain([slot.as_str()]);
                assert!(Cli::try_parse_from(args).is_err());
            }
        }
        assert!(Cli::try_parse_from(["x870e-lcd", "erase", "--slot", "31"]).is_ok());
    }
}
