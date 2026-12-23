//! Linux firmware flasher for the ASUS ROG Crosshair X870E LCD panel.
//!
//! Reimplements the exact flashing protocol used by ASUS `AIOFanFWUpdate.exe`,
//! reverse-engineered from a USBPcap capture of a full stock-restore session
//! (see `findings_tearing.md` section 10):
//!
//!   0. `ec 10 aa 41 53 55 53 aa`          -> ACK `ec 10 00` (ENTER BOOTLOADER;
//!                                            device re-enumerates as 0x1c82
//!                                            "Motherboard LCD Panel Update Mode")
//!   1. `ec 8c` info probe                 -> ACK `ec 0c 00` + SPI NOR info
//!   2. `ec 20 02 01 01 <target> <size>`   -> ACK `ec 20 00` (erase/prepare)
//!   3. `ec 7f 01 <size>`                  -> ACK `ec 7f 00 <chunk_le32>`
//!   4. N x 4096 B bulk EP 0x02 writes     -> per-packet ACK `ee 01`
//!   5. `ec 2f "DevRst"`                   -> ACK `ec 2f 00` (verify + reboot)
//!
//! The bootloader verifies the image (including the trailing Sum32) before
//! accepting DevRst. This tool never changes an image: it refuses one whose Sum32
//! does not fit.
//!
//! DevRst is sent only when every block was acknowledged. After an error the panel stays in
//! the bootloader, where it can be flashed again.

use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::Parser;

mod device;
mod flash;
mod image;

use device::{Bus, UsbBus};
use flash::{Panel, BULK_CHUNK_SIZE};
use image::{Image, Policy};

/// Shown for every custom image.
const CUSTOM_WARNING: &str = "\
WARNING: this is custom firmware. The checks found no reason why it cannot start, but they
cannot prove that it starts. If it does not start and does not reach Update Mode by itself,
USB cannot repair the panel, and the motherboard may have to go back to ASUS.";

#[derive(Parser, Debug)]
#[command(name = "x870e-lcd-flash")]
#[command(about = "Linux firmware flasher for the ASUS ROG Crosshair X870E LCD panel")]
#[command(version)]
struct Cli {
    /// Firmware image to flash (stock or patched, e.g. ALDR4-S7R7-0109.bin)
    firmware: PathBuf,

    /// Only check the image, without touching the device
    #[arg(long)]
    dry_run: bool,

    /// The panel is already in Update Mode (0b05:1c82): do not ask it to change
    #[arg(long)]
    no_reboot: bool,

    /// Allow custom firmware. The image must pass checks that find many images which cannot
    /// start, but no check can prove that an image starts
    #[arg(long)]
    allow_custom: bool,

    /// Allow custom firmware without the recovery marker. If it does not start, the panel may
    /// be lost until ASUS repairs the board
    #[arg(long, requires = "allow_custom")]
    no_recovery_i_accept_the_risk: bool,
}

/// Reads and checks the image and shows what it is.
fn load(cli: &Cli) -> Result<Image> {
    let policy = Policy {
        allow_custom: cli.allow_custom,
        allow_no_recovery: cli.no_recovery_i_accept_the_risk,
    };
    let data = fs::read(&cli.firmware)
        .with_context(|| format!("Failed to read {}", cli.firmware.display()))?;
    image::check(&cli.firmware.display().to_string(), data, policy)
}

/// Brings the panel into Update Mode where needed and writes the image.
fn run(cli: &Cli, image: &Image, bus: &dyn Bus) -> Result<()> {
    match flash::find_panel(bus)? {
        Panel::Update => println!("The panel is already in Update Mode (0b05:1c82)."),
        Panel::Normal if cli.no_reboot => {
            bail!("The panel is in normal mode, not in Update Mode: run again without --no-reboot")
        }
        Panel::Normal => flash::enter_update_mode(bus)?,
        Panel::Missing => bail!("No panel found (0b05:1c83, or 0b05:1c82 in Update Mode)"),
        Panel::Unclear => bail!("More than one panel found. Nothing is sent, because it is not clear which one is meant"),
    }
    flash::write_firmware(bus, &image.data)
}

/// Main entry point for the x870e-lcd-flash CLI utility.
fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();

    let image = load(&cli)?;
    println!("{}", image.summary());
    if cli.dry_run {
        println!(
            "Dry run OK. Would flash {} x {BULK_CHUNK_SIZE}B bulk packets.",
            image.data.len() / BULK_CHUNK_SIZE
        );
        return Ok(());
    }
    run(&cli, &image, &UsbBus::new()?)
}
