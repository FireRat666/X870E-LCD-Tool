//! `x870e-lcd animation ...`: the user's own animations on a panel with the custom firmware.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand};
use image::DynamicImage;

use x870e_lcd_core::animation::{Animations, FileKind, Slot, Step};
use x870e_lcd_core::animation_catalog::AnimationCatalog;
use x870e_lcd_core::animation_convert::{convert_picture, convert_video, Options};
use x870e_lcd_core::animation_file::{read_and_check, FileInfo, Limits};
use x870e_lcd_core::jpeg_stream::PanelLink;
use x870e_lcd_core::{Feature, HwLayout, LcdDevice, SlotCatalog, SlotEntry};

use crate::{parse_slot, CliFitMode, CliHwLayout};

#[derive(Subcommand)]
pub enum AnimationCommands {
    /// Convert a video with ffmpeg (or, if OUTPUT ends in .jpg, a picture) for the panel. Does not
    /// use the panel, except with --panel
    Prepare {
        input: PathBuf,

        /// The new file: .avi for an animation, .jpg for a picture behind the hardware monitor
        output: PathBuf,

        /// Fit mode for scaling to 720x1280
        #[arg(short, long, value_enum, default_value_t = CliFitMode::Cover)]
        fit: CliFitMode,

        /// Frames per second (1 to 60; the panel shows at most 29). Default: chosen so that the file fits
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=60))]
        fps: Option<u32>,

        /// ffmpeg's quality, 2 (best) to 31 (smallest). Default: chosen so that the file fits
        #[arg(short, long, value_parser = clap::value_parser!(u32).range(2..=31))]
        quality: Option<u32>,

        /// Where to begin, in seconds
        #[arg(long, default_value = "0", value_parser = parse_seconds)]
        start: Duration,

        /// How many seconds to take. Default: to the end
        #[arg(short = 't', long, value_parser = parse_seconds)]
        length: Option<Duration>,

        /// Replace OUTPUT if it exists
        #[arg(long)]
        force: bool,

        #[command(flatten)]
        limit: LimitArgs,
    },

    /// Check whether the panel could show a file. Does not use the panel, except with --panel
    Check {
        file: PathBuf,

        #[command(flatten)]
        limit: LimitArgs,
    },

    /// Check a file, store it in the panel's flash and show it. Takes about 20 to 30 s per MB
    Upload {
        /// An AVI, or a JPEG for the background of the hardware monitor (see "prepare")
        file: PathBuf,

        /// Slot (0..=31); a file in it is replaced. Default: the next free one. JPEGs share the
        /// slots of the custom images
        #[arg(short, long, value_parser = parse_slot)]
        slot: Option<u8>,
    },

    /// Show an uploaded animation full screen
    Show {
        #[arg(short, long, value_parser = parse_slot)]
        slot: u8,
    },

    /// Show an uploaded animation or image behind the hardware monitor
    Background {
        /// Slot of the animation, or of the custom image with --image
        #[arg(short, long, value_parser = parse_slot, required_unless_present = "off")]
        slot: Option<u8>,

        /// The slot is one of the custom images, also one uploaded with "set-image"
        #[arg(long)]
        image: bool,

        /// Back to the built-in videos
        #[arg(long, conflicts_with_all = ["slot", "image"])]
        off: bool,

        /// Layout of the monitor
        #[arg(short, long, value_enum, default_value_t = CliHwLayout::Triple)]
        layout: CliHwLayout,

        /// Theme of the monitor (0..3; multi always uses 3)
        #[arg(short, long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(0..=3))]
        theme: u8,

        /// Also write the choice to the panel's flash, once the panel has shown the file.
        /// Without it the choice lasts until the panel's next start
        #[arg(long)]
        save: bool,
    },

    /// Use uploaded animations in place of the built-in one at the start and on standby
    Startup {
        /// Slot for the start and while the PC runs, or "off" for the built-in animation
        #[arg(long, value_parser = parse_choice, required_unless_present = "standby")]
        running: Option<PowerChoice>,

        /// Slot while the PC is off, or "off" for the built-in animation
        #[arg(long, value_parser = parse_choice)]
        standby: Option<PowerChoice>,

        /// Also write the choice to the panel's flash. Each animation is shown first
        #[arg(long)]
        save: bool,
    },

    /// Tell what the panel can do, has stored, and is doing
    State,

    /// Delete a stored animation, to make room
    Erase {
        #[arg(short, long, value_parser = parse_slot)]
        slot: u8,
    },
}

#[derive(Args)]
pub struct LimitArgs {
    /// Largest file in bytes. Default: 13074432, which every custom firmware with animations takes
    #[arg(long, conflicts_with = "panel")]
    limit: Option<usize>,

    /// Ask the connected panel for its limit
    #[arg(long)]
    panel: bool,
}

impl LimitArgs {
    fn get(&self) -> Result<Limits> {
        if self.panel {
            let mut device = open()?;
            return Ok(Animations::connect(&mut device)?.capabilities.limits());
        }
        let default = Limits::default();
        Ok(Limits { max_file: self.limit.unwrap_or(default.max_file), ..default })
    }
}

/// A slot, or the built-in animation
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerChoice(Option<u8>);

fn parse_choice(text: &str) -> Result<PowerChoice, String> {
    if text == "off" { Ok(PowerChoice(None)) } else { parse_slot(text).map(|slot| PowerChoice(Some(slot))) }
}

fn parse_seconds(text: &str) -> Result<Duration, String> {
    let seconds = text.parse().map_err(|_| "a number of seconds is needed".to_string())?;
    Duration::try_from_secs_f64(seconds).map_err(|e| e.to_string())
}

/// The Glacial is refused before anything is sent.
fn open() -> Result<LcdDevice> {
    LcdDevice::open_for(Feature::Animations).context("Failed to connect to LCD panel")
}

pub fn run(command: AnimationCommands) -> Result<()> {
    match command {
        AnimationCommands::Prepare { input, output, fit, fps, quality, start, length, force, limit } => {
            let options =
                Options { fit: fit.into(), fps, quality, start, length, limits: limit.get()?, overwrite: force };
            let info = prepare(&input, &output, &options)?;
            println!("✓ {}: {info}", output.display());
        }
        AnimationCommands::Check { file, limit } => {
            let info = check_file(&file, &limit.get()?)?.1;
            println!("✓ {} can be shown: {info}", file.display());
        }
        command => {
            let mut device = open()?;
            let mut out = std::io::stdout();
            use_panel(&mut device, command, true, &mut out)?;
        }
    }
    Ok(())
}

fn prepare(input: &Path, output: &Path, options: &Options) -> Result<FileInfo> {
    ensure!(input.is_file(), "File not found: {}", input.display());
    ensure!(options.overwrite || !output.exists(), "{} exists (--force replaces it)", output.display());
    let same = |a: &Path, b: &Path| a.canonicalize().ok().is_some_and(|a| b.canonicalize().ok() == Some(a));
    ensure!(!same(input, output), "The input cannot be the output");
    let extension = output.extension().unwrap_or_default().to_ascii_lowercase();
    match extension.to_str() {
        Some("jpg" | "jpeg") => Ok(convert_picture(input, output, options)?),
        Some("avi") => {
            let mut line = Line::default();
            // So that the unfinished file is deleted
            let _ = ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed));
            let result = convert_video(input, output, options, &mut |attempt| {
                line.show(&attempt.to_string());
                !STOP.load(Ordering::Relaxed)
            });
            line.end();
            Ok(result?)
        }
        _ => bail!("The output must end in .avi (animation) or .jpg (picture)"),
    }
}

fn check_file(file: &Path, limits: &Limits) -> Result<(Vec<u8>, FileInfo)> {
    let checked = read_and_check(file, limits).with_context(|| format!("Cannot read {}", file.display()))?;
    checked.with_context(|| {
        format!("The panel cannot show {}. \"x870e-lcd animation prepare\" makes a file that fits", file.display())
    })
}

/// One line on the terminal that is written again and again
#[derive(Default)]
struct Line {
    last: String,
}

impl Line {
    fn show(&mut self, text: &str) {
        if text != self.last && std::io::stdout().is_terminal() {
            print!("\r\x1b[K{text}");
            let _ = std::io::stdout().flush();
            self.last = text.to_string();
        }
    }

    fn end(&mut self) {
        if !self.last.is_empty() {
            println!();
            self.last.clear();
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

/// The commands that need a panel. `keep`: remember uploads in the lists on this computer.
fn use_panel(link: &mut dyn PanelLink, command: AnimationCommands, keep: bool, out: &mut dyn Write) -> Result<()> {
    let mut line = Line::default();
    let mut step = |s: Step| {
        line.show(&s.to_string());
        !STOP.load(Ordering::Relaxed)
    };
    let mut panel = Animations::connect(link)?;
    match command {
        AnimationCommands::Prepare { .. } | AnimationCommands::Check { .. } => unreachable!("they need no panel"),

        AnimationCommands::Upload { file, slot } => {
            let (data, info) = check_file(&file, &panel.capabilities.limits())?;
            let slot = match slot {
                Some(number) => Slot { kind: info.kind, number },
                None => panel
                    .storage()?
                    .next_free(info.kind)
                    .with_context(|| format!("All {} slots are in use. Choose one to overwrite with --slot", info.kind))?,
            };
            writeln!(out, "Uploading {} ({info}) to {slot}. Ctrl+C stops it and deletes the incomplete file.", file.display())?;
            // A stop in the middle would leave the file open on the panel.
            let _ = ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed));
            let uploaded = panel.upload(slot, &data, &mut step);
            line.end();
            uploaded?;
            if keep {
                remember(slot, &file, &data).context("Uploaded, but the list on this computer cannot be saved")?;
            }
            writeln!(out, "✓ Stored in {slot}.")?;
            if slot.kind == FileKind::Jpeg {
                writeln!(out, "  Show it behind the monitor: x870e-lcd animation background --image --slot {}", slot.number)?;
                return Ok(());
            }
            let mut step = |s: Step| { line.show(&s.to_string()); !STOP.load(Ordering::Relaxed) };
            let shown = panel.show(slot.number, &mut step);
            line.end();
            writeln!(out, "✓ On the panel: {}", shown?)?;
        }

        AnimationCommands::Show { slot } => {
            let shown = panel.show(slot, &mut step);
            line.end();
            writeln!(out, "✓ On the panel: {}", shown?)?;
        }

        AnimationCommands::Background { off: true, save, .. } => {
            panel.clear_background(save)?;
            writeln!(out, "✓ The hardware monitor has its built-in background again{}.", until(save))?;
            tell_saved(&mut panel, save, out)?;
        }

        AnimationCommands::Background { slot, image, layout, theme, save, .. } => {
            let number = slot.context("--slot is missing")?;
            let slot = if image { Slot::jpeg(number) } else { Slot::avi(number) };
            let layout: HwLayout = layout.into();
            let theme = if layout == HwLayout::Multi { 3 } else { theme };
            let shown = panel.set_background(slot, (layout, theme), save, &mut step);
            line.end();
            writeln!(out, "✓ Behind the hardware monitor: {}{}.", shown?, until(save))?;
            tell_saved(&mut panel, save, out)?;
        }

        AnimationCommands::Startup { running, standby, save } => {
            let now = panel.state()?.choice;
            let running = running.map_or(now.running, |c| c.0);
            let standby = standby.map_or(now.standby, |c| c.0);
            let set = panel.set_power(running, standby, save, &mut step);
            line.end();
            set?;
            writeln!(out, "✓ Used from the next start or change of the power state{}.", until(save))?;
            writeln!(out, "  Only where the panel's settings ask for an animation; for standby: x870e-lcd standby-wallpaper true")?;
            if !save {
                writeln!(out, "  The files were not tested. --save shows each one first.")?;
            }
            tell_saved(&mut panel, save, out)?;
        }

        AnimationCommands::State => {
            let limits = panel.capabilities;
            writeln!(out, "Largest file: {} bytes; largest frame: {} bytes", limits.max_file, limits.max_frame)?;
            if limits.reason.0 != 0 {
                writeln!(out, "Nothing can be played: {}", limits.reason)?;
            }
            let state = panel.state()?;
            writeln!(out, "Now: {state}")?;
            if state.decoder_errors > 0 {
                writeln!(out, "Decoder errors since the start: {}", state.decoder_errors)?;
            }
            writeln!(out, "Chosen: {}", state.choice)?;
            if state.blocked {
                writeln!(out, "The saved choice is not used, because the panel's last start ended while it was new. \
                               Choose again to use it.")?;
            }
            let storage = panel.storage()?;
            let filled: Vec<_> =
                (0..32).filter(|&n| storage.is_filled(Slot::avi(n))).map(|n| n.to_string()).collect();
            writeln!(out, "Animations in slots: {}", if filled.is_empty() { "none".into() } else { filled.join(", ") })?;
            writeln!(out, "Free: {:.1} of {:.1} MB", f64::from(storage.free_kb) / 1e3, f64::from(storage.total_kb) / 1e3)?;
        }

        AnimationCommands::Erase { slot } => {
            panel.erase(Slot::avi(slot))?;
            if keep {
                AnimationCatalog::load().remove(slot).context("Failed to update the list on this computer")?;
            }
            writeln!(out, "✓ Animation slot {slot} is empty.")?;
        }
    }
    Ok(())
}

fn until(save: bool) -> &'static str {
    if save { ", saved" } else { " (until the panel's next start; --save keeps it)" }
}

/// The panel has one record for all of the choice, so saving one part saves the others too.
fn tell_saved(panel: &mut Animations, save: bool, out: &mut dyn Write) -> Result<()> {
    if save {
        writeln!(out, "  The panel has saved all of its choice: {}", panel.state()?.choice)?;
    } else {
        writeln!(out, "  Note: a change of the brightness makes the panel save this choice too.")?;
    }
    Ok(())
}

fn remember(slot: Slot, file: &Path, data: &[u8]) -> Result<()> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    match slot.kind {
        FileKind::Avi => AnimationCatalog::load().add(slot.number, &name, data)?,
        FileKind::Jpeg => {
            let picture = DynamicImage::ImageRgb8(image::load_from_memory(data)?.to_rgb8());
            SlotCatalog::load().add_slot(SlotEntry::new(slot.number, &name, data.len()), &picture)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Commands};
    use clap::Parser;
    use x870e_lcd_core::animation_file::build_avi;
    use x870e_lcd_core::animation_model::PanelModel;

    fn parse(args: &str) -> Result<AnimationCommands, clap::Error> {
        let args = ["x870e-lcd", "animation"].into_iter().chain(args.split_whitespace());
        match Cli::try_parse_from(args)?.command {
            Commands::Animation { command } => Ok(command),
            _ => unreachable!(),
        }
    }

    fn run_on(model: &mut PanelModel, args: &str) -> Result<String> {
        let mut out = Vec::new();
        use_panel(model, parse(args)?, false, &mut out)?;
        Ok(String::from_utf8(out)?)
    }

    fn animation() -> Vec<u8> {
        let picture = image::RgbImage::from_pixel(720, 1280, image::Rgb([9, 80, 200]));
        build_avi(&vec![x870e_lcd_core::encode_to_jpeg(&picture, 50).unwrap(); 4], 66_667)
    }

    #[test]
    fn arguments_are_checked() {
        for bad in ["show", "show --slot 32", "background", "background --off --slot 1", "startup", "upload",
                    "startup --running 32", "prepare a.mp4", "prepare a b.avi --fps 61", "check a --limit 5 --panel"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        for good in ["background --off", "startup --standby off", "prepare a.mp4 b.avi -t 2.5", "state"] {
            assert!(parse(good).is_ok(), "{good}");
        }
        assert_eq!(parse_choice("off"), Ok(PowerChoice(None)));
    }

    #[test]
    fn upload_background_and_startup() {
        let file = std::env::temp_dir().join(format!("x870e-lcd-cli-{}.avi", std::process::id()));
        std::fs::write(&file, animation()).unwrap();
        let mut model = PanelModel::new(|m| *m.file(Slot::avi(0)) = Some(animation()));
        let text = run_on(&mut model, &format!("upload {}", file.display())).unwrap();
        assert!(text.contains("animation slot 1 is ready"), "{text}");
        std::fs::write(&file, b"RIFF....").unwrap();
        let error = run_on(&mut model, &format!("upload {} --slot 1", file.display())).unwrap_err();
        assert!(format!("{error:#}").contains("simple structure"), "{error:#}");
        std::fs::remove_file(&file).unwrap();
        assert!(model.file(Slot::avi(1)).is_some());

        run_on(&mut model, "background --slot 1").unwrap();
        run_on(&mut model, "startup --standby 0").unwrap();
        assert_eq!((model.choice, model.saved), ([1, 0, 1, 0, 0, 1, 0], None));
        let text = run_on(&mut model, "startup --running 1 --save").unwrap();
        assert!(text.contains("start-up: animation slot 1; standby: animation slot 0"), "{text}");
        assert_eq!(model.saved, Some([1, 0, 1, 1, 1, 1, 0]));
        assert!(run_on(&mut model, "startup --running 9 --save").is_err());
        assert_eq!(model.choice, [1, 0, 1, 1, 1, 1, 0]);
        run_on(&mut model, "background --off --save").unwrap();
        assert_eq!(model.saved.unwrap()[0], 0);
        run_on(&mut model, "erase --slot 1").unwrap();
        assert!(run_on(&mut model, "state").unwrap().contains("Animations in slots: 0\n"));
    }

    #[test]
    fn stock_firmware_gives_a_clear_message() {
        for command in ["state", "show --slot 0", "background --off --save", "startup --running 0"] {
            let mut model = PanelModel::new(|m| m.custom = false);
            let error = run_on(&mut model, command).unwrap_err().to_string();
            assert!(error.contains("custom firmware"), "{error}");
            assert_eq!(model.commands.len(), 1);
        }
    }

    #[test]
    fn existing_files_are_kept() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let options = Options::default();
        let replace = Options { overwrite: true, ..Options::default() };
        assert!(prepare(&here, &here, &options).unwrap_err().to_string().contains("--force"));
        assert!(prepare(&here, &here, &replace).unwrap_err().to_string().contains("input"));
        let error = prepare(&here, Path::new("x.mp4"), &options).unwrap_err().to_string();
        assert!(error.contains(".avi"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_without_an_end_is_refused() {
        let error = check_file(Path::new("/dev/zero"), &Limits::default()).unwrap_err();
        assert!(format!("{error:#}").contains("neither an AVI file"), "{error:#}");
    }
}
