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

mod confirm;
mod device;
mod flash;
mod image;

use confirm::{Console, Extreme, Terminal};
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

    /// For a panel that restarts again and again: wait up to 5 minutes for it and ask it for
    /// Update Mode as soon as it appears, then flash
    #[arg(long, conflicts_with = "no_reboot")]
    catch: bool,

    /// The motherboard, instead of being asked for it. Only `x870e-extreme` is supported
    #[arg(long, value_parser = confirm::parse_board)]
    board: Option<Extreme>,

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

/// Asks the user, brings the panel into Update Mode where needed and writes the image.
fn run(cli: &Cli, image: &Image, bus: &dyn Bus, console: &dyn Console) -> Result<()> {
    // Before the question, so that the owner of a Glacial is not asked at all
    flash::find_panel(bus)?;
    confirm::confirm(console, image, cli.board)?;

    if cli.catch {
        flash::catch_update_mode(bus)?;
        return flash::write_firmware(bus, &image.data);
    }

    // Again, because the answer can take long
    match flash::find_panel(bus)? {
        Panel::Update => println!("The panel is already in Update Mode (0b05:1c82)."),
        Panel::Normal if cli.no_reboot => {
            bail!("The panel is in normal mode, not in Update Mode: run again without --no-reboot")
        }
        Panel::Normal => flash::enter_update_mode(bus)?,
        Panel::Missing => bail!(
            "No panel found (0b05:1c83, or 0b05:1c82 in Update Mode). If it appears only for moments, use --catch"
        ),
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
    run(&cli, &image, &UsbBus::new()?, &Terminal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use confirm::tests::{image, MockConsole};
    use device::{EXTREME_PRODUCT_ID, GLACIAL_PRODUCT_ID};
    use flash::tests::{sequence_before, MockBus};
    use image::Kind;

    fn cli(options: &[&str]) -> Cli {
        Cli::try_parse_from(["x870e-lcd-flash", "x.bin"].iter().chain(options)).unwrap()
    }

    fn refused(options: &[&str], bus: &MockBus, console: &MockConsole) -> String {
        let error = format!("{:#}", run(&cli(options), &image(Kind::Stock), bus, console).unwrap_err());
        assert!(bus.sent().is_empty(), "{error}");
        error
    }

    #[test]
    fn normal_flash() {
        let image = image(Kind::Patched);
        let bus = MockBus::normal();
        run(&cli(&[]), &image, &bus, &MockConsole::new(&["EXTREME"])).unwrap();
        assert!(bus.sent() == sequence_before(&image.data, true));

        // In a script; and with a panel that is already in Update Mode
        for options in [&["--board", "x870e-extreme"][..], &["--board", "x870e-extreme", "--no-reboot"]] {
            let bus = MockBus::update();
            run(&cli(options), &image, &bus, &MockConsole::no_terminal()).unwrap();
            assert!(bus.sent() == sequence_before(&image.data, false));
        }
    }

    #[test]
    fn nothing_is_sent_without_confirmation() {
        for bus in [MockBus::normal(), MockBus::update()] {
            assert!(refused(&[], &bus, &MockConsole::new(&["y"])).contains("Not confirmed"));
            assert!(refused(&[], &bus, &MockConsole::no_terminal()).contains("--board"));
        }
    }

    #[test]
    fn glacial_is_refused_before_the_question() {
        for bus in [MockBus::default(), MockBus::normal(), MockBus::update()] {
            let bus = bus.with(|w| w.others = vec![GLACIAL_PRODUCT_ID]);
            let console = MockConsole::new(&["EXTREME"]);
            assert!(refused(&[], &bus, &console).contains("GLACIAL"));
            assert!(console.shown.borrow().is_empty());
            assert!(refused(&["--board", "x870e-extreme"], &bus, &console).contains("GLACIAL"));
        }
    }

    #[test]
    fn missing_or_unclear_panels_are_refused() {
        let board = ["--board", "x870e-extreme"];
        let console = MockConsole::no_terminal();
        assert!(refused(&board, &MockBus::default(), &console).contains("No panel"));
        let two = MockBus::update().with(|w| w.others = vec![EXTREME_PRODUCT_ID]);
        assert!(refused(&board, &two, &console).contains("More than one"));
        let options = ["--board", "x870e-extreme", "--no-reboot"];
        assert!(refused(&options, &MockBus::normal(), &console).contains("normal mode"));
    }

    #[test]
    fn catch_flashes_a_panel_that_appears_only_briefly() {
        let image = image(Kind::Stock);
        let bus = MockBus::default().with(|w| w.normal = vec![(4000, 4080), (9000, 9080)]);
        run(&cli(&["--catch"]), &image, &bus, &MockConsole::new(&["EXTREME"])).unwrap();
        // One or more requests for Update Mode, then a normal flash
        let expected = sequence_before(&image.data, true);
        let sent = bus.sent();
        let requests = sent.iter().take_while(|&packet| *packet == expected[0]).count();
        assert!(requests >= 1);
        assert!(sent[requests..] == expected[1..]);
    }

    #[test]
    fn catch_asks_before_it_waits() {
        let bus = MockBus::normal();
        assert!(refused(&["--catch"], &bus, &MockConsole::new(&["no"])).contains("Not confirmed"));
        assert!(refused(&["--catch"], &bus, &MockConsole::no_terminal()).contains("--board"));
        assert!(bus.0.borrow().now.as_secs() == 0);
        assert!(Cli::try_parse_from(["x870e-lcd-flash", "x.bin", "--catch", "--no-reboot"]).is_err());
    }

    #[test]
    fn dangerous_options_are_gone() {
        for options in [
            &["--addr", "0x200000"][..],
            &["--no-fix-checksum"],
            &["--board", "x870e-glacial"],
            // Means nothing alone
            &["--no-recovery-i-accept-the-risk"],
        ] {
            assert!(Cli::try_parse_from(["x870e-lcd-flash", "x.bin"].iter().chain(options)).is_err());
        }
    }
}
