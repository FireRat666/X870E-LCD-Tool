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
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use clap::Parser;

mod confirm;
mod device;
mod flash;
mod guard;
mod guided;
mod image;

use confirm::{Console, Extreme, Terminal};
use device::{Bus, UsbBus};
use flash::{Panel, BULK_CHUNK_SIZE};
use guard::{say, Guard, Signal};
use image::{Image, Kind, Policy};

/// Shown for every custom image.
const CUSTOM_WARNING: &str = "\
WARNING: this is custom firmware. The checks found no reason why it cannot start, but they
cannot prove that it starts. If it does not start and does not reach Update Mode by itself,
USB cannot repair the panel, and the motherboard may have to go back to ASUS.";

/// Known before anything is sent: the panel would go into Update Mode, which only root can open.
const NEEDS_ROOT: &str = "Replacing the firmware needs root: run the same command with sudo. Nothing was sent";

const WRITTEN: &str = "Stopped. The image is completely written, the panel starts it now.";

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

    /// The official stock firmware 0109, the way back. Needed for every custom image
    #[arg(long, value_name = "FILE")]
    stock: Option<PathBuf>,

    /// Also test that custom firmware which crashes ends in Update Mode: flash it, crash it on
    /// purpose, and flash it again. Once for each panel is enough
    #[arg(long, requires = "allow_custom")]
    recovery_test: bool,
}

/// The images, all checked before anything is sent.
struct Job {
    image: Image,
    stock: Option<Image>,
    /// Flash, crash on purpose, flash again
    recovery_test: bool,
}

impl Job {
    fn new(cli: &Cli, image: Image, stock: Option<Image>) -> Result<Self> {
        if let Some(stock) = &stock {
            ensure!(
                stock.kind == Kind::Stock,
                "--stock {}: this is not the official stock firmware 0109, but {}",
                stock.name,
                stock.kind.describe()
            );
        }
        ensure!(
            !image.kind.is_custom() || stock.is_some(),
            "Custom firmware needs --stock FILE with the official firmware 0109 (ALDR4-S7R7-0109.bin), \
             so that the way back is at hand. Nothing was sent"
        );
        ensure!(
            !cli.recovery_test || image.kind == (Kind::Custom { recovery: true }),
            "--recovery-test needs custom firmware with the recovery marker. Nothing was sent"
        );
        Ok(Self { image, stock, recovery_test: cli.recovery_test })
    }

    /// The stock image, when the image is custom firmware with the recovery marker
    fn way_back(&self) -> Option<&Image> {
        self.stock.as_ref().filter(|_| self.image.kind == Kind::Custom { recovery: true })
    }

    fn plan(&self) -> String {
        match self.way_back() {
            Some(stock) if self.recovery_test => guided::plan(&stock.name),
            Some(_) => guided::PLAN_ONCE.into(),
            None => "The image is flashed once. It has NO recovery marker.".into(),
        }
    }
}

/// Reads and checks the images.
fn load(cli: &Cli) -> Result<Job> {
    let read = |path: &Path, policy| {
        let data = fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
        image::check(&path.display().to_string(), data, policy)
            .with_context(|| format!("{} is refused", path.display()))
    };
    let policy = Policy {
        allow_custom: cli.allow_custom,
        allow_no_recovery: cli.no_recovery_i_accept_the_risk,
    };
    let image = read(&cli.firmware, policy)?;
    // Anything whole is let through here, because Job::new says clearly what it is instead of stock
    let any = Policy { allow_custom: true, allow_no_recovery: true };
    let stock = cli.stock.as_deref().map(|path| read(path, any)).transpose()?;
    let job = Job::new(cli, image, stock)?;
    if let (Some(_), Some(path)) = (job.way_back(), &cli.stock) {
        guided::check_paths(path, std::env::current_exe().ok().as_deref())?;
    }
    Ok(job)
}

/// Asks the user, brings the panel into Update Mode where needed and writes the image.
fn run(cli: &Cli, job: &Job, bus: &dyn Bus, console: &dyn Console, guard: &Guard) -> Result<()> {
    // Before the question, so that the owner of a Glacial is not asked at all
    flash::find_panel(bus)?;
    confirm::confirm(console, &job.image, cli.board, &job.plan())?;
    reach_update_mode(cli, bus)?;
    match job.way_back() {
        Some(stock) if job.recovery_test => guided::test_recovery(bus, console, guard, &job.image, stock),
        Some(stock) => guided::flash_once(bus, guard, &job.image, stock),
        None => {
            flash::write_firmware(bus, &job.image.data, guard, WRITTEN)?;
            // Ctrl-C had to wait for the end of the write
            ensure!(!guard.stop_requested(), WRITTEN);
            Ok(())
        }
    }
}

fn reach_update_mode(cli: &Cli, bus: &dyn Bus) -> Result<()> {
    if cli.catch {
        return flash::catch_update_mode(bus);
    }
    // Again, because the answer can take long
    match flash::find_panel(bus)? {
        Panel::Update => say!("The panel is already in Update Mode (0b05:1c82)."),
        Panel::Normal if cli.no_reboot => {
            bail!("The panel is in normal mode, not in Update Mode: run again without --no-reboot")
        }
        Panel::Normal => flash::enter_update_mode(bus)?,
        Panel::Missing => bail!(
            "No panel found (0b05:1c83, or 0b05:1c82 in Update Mode). If it appears only for moments, use --catch"
        ),
        Panel::Unclear => bail!("More than one panel found. Nothing is sent, because it is not clear which one is meant"),
    }
    Ok(())
}

/// Ends the program on Ctrl-C, but not while the firmware is being written.
fn handle_ctrl_c(guard: Arc<Guard>) -> Result<()> {
    ctrlc::set_handler(move || {
        let mut stderr = std::io::stderr();
        match guard.signal() {
            Signal::Finish => {
                let _ = writeln!(
                    stderr,
                    "\nNOT STOPPING NOW: a half-written firmware does not start. The flash is finished first. Leave the power on."
                );
            }
            Signal::Exit(note) => {
                let _ = writeln!(stderr, "\n{note}");
                std::process::exit(130);
            }
        }
    })
    .context("cannot handle Ctrl-C")
}

#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no conditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn is_root() -> bool {
    true
}

/// Main entry point for the x870e-lcd-flash CLI utility.
fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();

    let job = load(&cli)?;
    say!("{}", job.image.summary());
    if cli.dry_run {
        if job.image.kind.is_custom() {
            say!("\n{CUSTOM_WARNING}\n\n{}\n", job.plan());
        }
        say!(
            "Dry run OK. Would flash {} x {BULK_CHUNK_SIZE}B bulk packets.",
            job.image.data.len() / BULK_CHUNK_SIZE
        );
        return Ok(());
    }
    ensure!(is_root(), NEEDS_ROOT);
    let guard = Arc::new(Guard::new());
    handle_ctrl_c(guard.clone())?;
    run(&cli, &job, &UsbBus::new()?, &Terminal, &guard)
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;
    use confirm::tests::{image, MockConsole};
    use device::{EXTREME_PRODUCT_ID, GLACIAL_PRODUCT_ID};
    use flash::tests::{sequence_before, MockBus};

    fn job(options: &Cli, kind: Kind) -> Job {
        Job::new(options, image(kind), Some(image(Kind::Stock))).unwrap()
    }

    fn go(options: &[&str], kind: Kind, bus: &MockBus, console: &MockConsole) -> Result<()> {
        let cli = cli(options);
        run(&cli, &job(&cli, kind), bus, console, &Guard::new())
    }

    fn cli(options: &[&str]) -> Cli {
        Cli::try_parse_from(["x870e-lcd-flash", "x.bin"].iter().chain(options)).unwrap()
    }

    fn refused(options: &[&str], bus: &MockBus, console: &MockConsole) -> String {
        let error = format!("{:#}", go(options, Kind::Stock, bus, console).unwrap_err());
        assert!(bus.sent().is_empty(), "{error}");
        error
    }

    #[test]
    fn normal_flash() {
        let image = image(Kind::Patched);
        let bus = MockBus::normal();
        go(&[], Kind::Patched, &bus, &MockConsole::new(&["EXTREME"])).unwrap();
        assert!(bus.sent() == sequence_before(&image.data, true));

        // In a script; and with a panel that is already in Update Mode
        for options in [&["--board", "x870e-extreme"][..], &["--board", "x870e-extreme", "--no-reboot"]] {
            let bus = MockBus::update();
            go(options, Kind::Patched, &bus, &MockConsole::no_terminal()).unwrap();
            assert!(bus.sent() == sequence_before(&image.data, false));
        }
    }

    #[test]
    fn ctrl_c_during_a_flash_is_reported_afterwards() {
        let flash = |fail| {
            let cli = cli(&["--board", "x870e-extreme"]);
            let guard = Rc::new(Guard::new());
            let bus = MockBus::update().with(|w| (w.interrupt, w.fail) = (Some((1, guard.clone())), fail));
            let result = run(&cli, &job(&cli, Kind::Patched), &bus, &MockConsole::no_terminal(), &guard);
            (bus, format!("{:#}", result.unwrap_err()))
        };
        let (bus, error) = flash(None);
        assert_eq!(error, WRITTEN);
        assert!(bus.sent() == sequence_before(&image(Kind::Patched).data, false), "the write is finished first");
        let (_, error) = flash(Some(flash::tests::Fail::BulkError(2)));
        assert!(error.contains("FLASHING FAILED"), "{error}");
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
        go(&["--catch"], Kind::Stock, &bus, &MockConsole::new(&["EXTREME"])).unwrap();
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
    fn custom_images_need_the_stock_file() {
        let cli = cli(&["--allow-custom"]);
        for recovery in [true, false] {
            let custom = || image(Kind::Custom { recovery });
            assert!(Job::new(&cli, custom(), None).err().unwrap().to_string().contains("--stock"));
            for wrong in [Kind::Patched, Kind::Custom { recovery: true }] {
                let error = Job::new(&cli, custom(), Some(image(wrong))).err().unwrap();
                assert!(error.to_string().contains("not the official stock"));
            }
        }
        assert!(Job::new(&cli, image(Kind::Patched), None).is_ok());
    }

    #[test]
    fn the_recovery_is_tested_only_on_request() {
        let marked = Kind::Custom { recovery: true };
        let test = ["--allow-custom", "--recovery-test"];
        assert!(!job(&cli(&["--allow-custom"]), marked).recovery_test);
        assert!(job(&cli(&["--allow-custom"]), marked).plan().contains("flashed once"));
        assert!(job(&cli(&test), marked).recovery_test);
        assert!(job(&cli(&test), marked).plan().contains("crash on purpose"));
        for kind in [Kind::Custom { recovery: false }, Kind::Stock, Kind::Patched] {
            let error = Job::new(&cli(&test), image(kind), Some(image(Kind::Stock))).err().unwrap();
            assert!(error.to_string().contains("recovery marker"));
        }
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
