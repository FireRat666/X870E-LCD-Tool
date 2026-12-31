//! Flashes custom firmware that has the recovery marker. With `--recovery-test` it also proves
//! on this very panel that a firmware which crashes ends in Update Mode, with the image that
//! is to stay.
//!
//! Such a firmware is on trial after each flash. Its first instructions leave the request
//! for Update Mode, and only after 60 s of working USB is it taken back. A crash on purpose
//! during the trial must therefore bring the panel back as 0b05:1c82.

use std::path::Path;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};

use crate::confirm::{wants_stock, Console};
use crate::device::Bus;
use crate::flash::{self, CrashAnswer, GlacialFound, Panel};
use crate::guard::{say, Guard};
use crate::image::Image;

const fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}

const POLL: Duration = Duration::from_millis(10);
/// A good start takes less than this.
const START: Duration = seconds(30);
/// Crash after 1 to 2 s, watchdog after about 5 s, and the start of the bootloader.
const RECOVERY: Duration = seconds(40);
/// The firmware gives up by itself after 120 s or 180 s.
const LAST_CHANCE: Duration = seconds(4 * 60);
/// More than the 60 s of the trial.
const STEADY: Duration = seconds(75);

const NOT_TESTED: &str = "\
Stopped. A custom firmware is completely written, but the recovery test is not finished.
Leave the power on. If the panel appears as 0b05:1c82, flash again with --no-reboot; otherwise
leave PC and panel alone for two minutes, so that the firmware can finish its trial.";
const PROVEN_NOT_SETTLED: &str = "\
Stopped. The recovery is proven on this panel and the custom firmware is completely written.
Leave PC and panel alone for two minutes, so that the firmware can finish its trial.";

/// The usual way, shown before the confirmation.
pub const PLAN_ONCE: &str = "\
The image is flashed once, and the panel starts it. Stop other programs that use the panel
first, and leave the power on. (--recovery-test also tests that a crash ends in Update Mode.)";

/// The recovery test, shown before the confirmation.
pub fn plan(stock: &str) -> String {
    format!(
        "What will happen (stop other programs that use the panel first, and leave the power on):\n\
         \x20 1. The image is flashed, and the panel starts it             flash + up to {} s\n\
         \x20 2. The firmware is told to crash on purpose. The panel must\n\
         \x20    then appear in Update Mode by itself                      up to {} s\n\
         \x20 3. The same image is flashed again, without a new question   flash + up to {} s\n\
         \x20 4. The panel is watched. Leave PC and panel alone            {} s\n\
         If the panel does not appear in step 1 or 2, the tool waits up to {} minutes.\n\
         A panel at another USB port is never taken for this one.\n\
         If step 2 shows that the recovery does not work, the tool offers to flash\n\
         {stock}\n\
         Ctrl-C during a flash takes effect only when the flash is complete.",
        START.as_secs(),
        RECOVERY.as_secs(),
        START.as_secs(),
        STEADY.as_secs(),
        LAST_CHANCE.as_secs() / 60,
    )
}

/// What the panel did after it was told to restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Normal,
    Update,
    /// It is gone
    Nothing,
    /// It never left the mode it was in
    NoRestart,
    /// The bus showed more than one panel at the end, or could not be read
    Unknown,
}

/// Follows one restart. The panel stays on the bus for a moment in its old mode, so what is
/// seen counts only after it was gone, or when the mode is another one.
struct Restart<'a> {
    bus: &'a dyn Bus,
    before: Panel,
    gone: bool,
    /// The last look did not tell the mode.
    unclear: bool,
    start: Duration,
}

impl<'a> Restart<'a> {
    fn new(bus: &'a dyn Bus, before: Panel) -> Self {
        Self { bus, before, gone: false, unclear: false, start: bus.now() }
    }

    /// Waits until this time after the start.
    fn wait(&mut self, limit: Duration) -> Result<Seen> {
        while self.bus.now() - self.start < limit {
            let panel = look(self.bus)?;
            self.gone |= panel == Panel::Missing;
            self.unclear = panel == Panel::Unclear;
            if self.gone || panel != self.before {
                match panel {
                    Panel::Normal => return Ok(Seen::Normal),
                    Panel::Update => return Ok(Seen::Update),
                    Panel::Missing | Panel::Unclear => (),
                }
            }
            self.bus.sleep(POLL);
        }
        Ok(match self {
            Self { unclear: true, .. } => Seen::Unknown,
            Self { gone: true, .. } => Seen::Nothing,
            _ => Seen::NoRestart,
        })
    }

    /// Waits for the usual time, then as long as the firmware's own limits need.
    fn wait_long(&mut self, usual: Duration) -> Result<Seen> {
        let seen = self.wait(usual)?;
        let what = match seen {
            Seen::Nothing => "nothing",
            Seen::Unknown => "the bus still does not show one panel clearly",
            _ => return Ok(seen),
        };
        say!(
            "      {what} after {} s. LEAVE THE POWER ON: the firmware has its own time limits.",
            usual.as_secs()
        );
        say!("      Watching for up to {} minutes in all...", LAST_CHANCE.as_secs() / 60);
        self.wait(LAST_CHANCE)
    }
}

/// Like `find_panel`, but one failed look at the bus while a device disappears is no reason
/// to give up.
fn look(bus: &dyn Bus) -> Result<Panel> {
    match flash::find_panel(bus) {
        Err(e) if !e.is::<GlacialFound>() => Ok(Panel::Unclear),
        other => other,
    }
}

/// Flashes the image, which is confirmed already, to a panel in Update Mode, and waits until
/// it starts.
pub fn flash_once(bus: &dyn Bus, guard: &Guard, image: &Image, stock: &Image) -> Result<()> {
    write(bus, guard, image, crate::WRITTEN)?;
    wait_for_start(bus, stock)?;
    say!(
        "\nDONE. {} is running.\n\
         Leave PC and panel on for two minutes: a restart in the first minute ends in Update Mode.",
        image.version
    );
    Ok(())
}

/// Like `flash_once`, but tests the recovery with the image and then flashes it again.
pub fn test_recovery(bus: &dyn Bus, console: &dyn Console, guard: &Guard, image: &Image, stock: &Image) -> Result<()> {
    say!("\n=== Step 1 of 4: first flash ===");
    write(bus, guard, image, NOT_TESTED)?;
    wait_for_start(bus, stock)?;

    say!("\n=== Step 2 of 4: recovery test ===");
    let mut restart = Restart::new(bus, Panel::Normal);
    let answer = flash::request_crash(bus)
        .context("The custom firmware is on the panel, but THE RECOVERY WAS NOT TESTED. Flash again as root to test it")?;
    match answer {
        CrashAnswer::Accepted => say!("The firmware crashes on purpose now. The panel goes dark, that is right."),
        CrashAnswer::Silent => say!("The firmware did not answer. Watching what the panel does."),
        CrashAnswer::Refused(status) => {
            say!(
                "The firmware refused the test (status {status}): it has already proven itself on this\n\
                 panel, or it is an older build which does not know the test. The panel works."
            );
            watch(bus, stock)?;
            say!(
                "\nDONE, but the RECOVERY WAS NOT TESTED in this run. Unless an earlier run proved it,\n\
                 do not rely on it when you try the next image."
            );
            return Ok(());
        }
    }
    match restart.wait_long(RECOVERY)? {
        Seen::Update => say!("RECOVERY PROVEN ON THIS PANEL: after a crash it came back in Update Mode by itself."),
        Seen::Normal => {
            say!(
                "\nTHE RECOVERY DOES NOT WORK ON THIS BOARD. After the crash the panel started the same\n\
                 firmware again, not the Update Mode. The panel works now, but an image that cannot start\n\
                 could NOT be repaired over USB. Do not try other custom images on this board."
            );
            return offer_stock(bus, console, guard, stock, "The recovery does not work on this board");
        }
        Seen::NoRestart => {
            say!(
                "\nTHE RECOVERY IS NOT PROVEN. The panel did not restart after the request to crash, so\n\
                 nobody knows whether an image that cannot start could be repaired over USB."
            );
            return offer_stock(bus, console, guard, stock, "The recovery is not proven on this board");
        }
        Seen::Nothing => bail!(lost(stock)),
        Seen::Unknown => bail!("THE RECOVERY WAS NOT TESTED. {}", unknown(stock)),
    }

    say!("\n=== Step 3 of 4: the same image again ===");
    write(bus, guard, image, PROVEN_NOT_SETTLED)?;
    wait_for_start(bus, stock)?;

    watch(bus, stock)?;
    say!(
        "\nDONE.\n\
         \x20 Firmware: {} ({})\n\
         \x20 Recovery: proven on this panel, a crash during the trial ends in Update Mode\n\
         \x20 Now:      the panel ran for {} s without a restart, longer than its trial\n\
         Every new custom image starts its own trial. Keep the stock file {}.",
        image.version,
        image.name,
        STEADY.as_secs(),
        stock.name
    );
    Ok(())
}

/// Flashes, and stops afterwards when Ctrl-C was pressed in the meantime.
fn write(bus: &dyn Bus, guard: &Guard, image: &Image, note: &'static str) -> Result<()> {
    flash::settle(bus);
    flash::write_firmware(bus, &image.data, guard, note)?;
    if guard.stop_requested() {
        bail!(note);
    }
    Ok(())
}

/// Waits until the firmware that was just written shows up.
fn wait_for_start(bus: &dyn Bus, stock: &Image) -> Result<()> {
    say!("Waiting up to {} s for the panel (0b05:1c83)...", START.as_secs());
    match Restart::new(bus, Panel::Update).wait_long(START)? {
        Seen::Normal => {
            say!("      the panel is there");
            Ok(())
        }
        Seen::Update => bail!(
            "THE IMAGE FAILED ITS TRIAL: it did not start properly, and the panel came back in Update\n\
             Mode (0b05:1c82) by itself. This is the state in which it can be repaired. {}",
            repair(stock)
        ),
        Seen::NoRestart => bail!(
            "The panel stayed in Update Mode (0b05:1c82): the bootloader did not start the image. {}",
            repair(stock)
        ),
        Seen::Nothing => bail!(lost(stock)),
        Seen::Unknown => bail!(unknown(stock)),
    }
}

/// The command that flashes the stock file, ready to be copied into a shell.
fn command(stock: &Image) -> String {
    let sudo = if cfg!(unix) { "sudo " } else { "" };
    format!("{sudo}{} {}", program(), shell_word(&stock.name))
}

/// Refuses paths that [`command`] could not show as they are, because they are not UTF-8.
pub fn check_paths(stock: &Path, program: Option<&Path>) -> Result<()> {
    for path in [Some(stock), program].into_iter().flatten() {
        ensure!(
            path.to_str().is_some(),
            "{}: this path is not valid UTF-8, so the tool could not show a command that repairs the \
             panel. Rename the file or directory. Nothing was sent",
            path.display()
        );
    }
    Ok(())
}

/// This program as the shell finds it: it need not be in the PATH.
fn program() -> String {
    let path = std::env::current_exe().ok().filter(|path| path.exists());
    path.map_or("x870e-lcd-flash".into(), |path| shell_word(&path.to_string_lossy()))
}

/// A path as one word for the shell, which is not taken for an option either.
fn shell_word(path: &str) -> String {
    let path = if path.starts_with('-') { format!("./{path}") } else { path.to_string() };
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+:@%,".contains(c);
    if !path.is_empty() && path.chars().all(plain) {
        return path;
    }
    format!("'{}'", path.replace('\'', r"'\''"))
}

fn repair(stock: &Image) -> String {
    format!(
        "Leave the power on and flash the stock firmware:\n  {} --no-reboot",
        command(stock)
    )
}

fn lost(stock: &Image) -> String {
    format!(
        "The panel did not appear within {} minutes.\n\
         LEAVE THE POWER ON and let the tool go on waiting for it:\n  {} --catch\n\
         If that does not find it either, look at the README, section Emergency Recovery.\n\
         This run was only about the panel at the USB port where it began. If another panel is\n\
         connected, remove that one first",
        LAST_CHANCE.as_secs() / 60,
        command(stock)
    )
}

/// For when the mode of the panel could not be told until the end.
fn unknown(stock: &Image) -> String {
    format!(
        "It is NOT KNOWN what the panel does: the bus shows more than one panel, or cannot be read.\n\
         LEAVE THE POWER ON and look with lsusb. 0b05:1c83 is good. With 0b05:1c82 it is in Update\n\
         Mode, where the stock firmware can be flashed:\n  {} --no-reboot",
        command(stock)
    )
}

/// Watches that the running panel does not restart until its trial is over.
fn watch(bus: &dyn Bus, stock: &Image) -> Result<()> {
    say!("\n=== Step 4 of 4: watching the panel for {} s ===", STEADY.as_secs());
    say!("Leave the PC and the panel alone for two minutes: no restart, no suspend, no other program.");
    let start = bus.now();
    // Since when the panel was seen running without a gap: it can restart while nobody sees it.
    let mut steady = None;
    loop {
        match look(bus)? {
            Panel::Missing | Panel::Update => break,
            Panel::Normal => {
                let now = bus.now();
                if now - *steady.get_or_insert(now) >= STEADY {
                    return Ok(());
                }
            }
            Panel::Unclear => {
                if steady.take().is_some() {
                    say!("The bus shows more than one panel, or cannot be read. The time starts again.");
                }
            }
        }
        if bus.now() - start >= LAST_CHANCE {
            bail!(
                "THE TRIAL COULD NOT BE VERIFIED: the bus shows more than one panel, or cannot be read.\n\
                 Look with lsusb: 0b05:1c83 is good"
            );
        }
        bus.sleep(POLL);
    }

    say!("The panel restarted by itself after {} s.", (bus.now() - start).as_secs());
    let mut restart = Restart { bus, before: Panel::Normal, gone: true, unclear: false, start: bus.now() };
    match restart.wait_long(RECOVERY)? {
        Seen::Update => bail!(
            "THE IMAGE FAILED ITS TRIAL: it ran for a while, then it crashed. The panel is in Update\n\
             Mode (0b05:1c82), where it can be repaired. {}",
            repair(stock)
        ),
        Seen::Normal | Seen::NoRestart => bail!(
            "The panel restarted during its trial, but started the same firmware again instead of the\n\
             Update Mode. The panel runs now. Do not trust this image: flash the stock firmware:\n  {}",
            command(stock)
        ),
        Seen::Nothing => bail!(lost(stock)),
        Seen::Unknown => bail!(unknown(stock)),
    }
}

/// The panel works, but its way back does not. An error unless stock is flashed.
fn offer_stock(bus: &dyn Bus, console: &dyn Console, guard: &Guard, stock: &Image, reason: &str) -> Result<()> {
    if !wants_stock(console, &stock.name)? {
        bail!(
            "{reason}. The custom firmware stays on the panel. To go back to stock later:\n  {}",
            command(stock)
        );
    }
    match look(bus)? {
        Panel::Update => (),
        Panel::Normal => flash::enter_update_mode(bus)
            .with_context(|| format!("{reason}, and the stock firmware could not be flashed"))?,
        Panel::Missing | Panel::Unclear => bail!(lost(stock)),
    }
    write(bus, guard, stock, "Stopped. The stock firmware is completely written.")?;
    wait_for_start(bus, stock)?;
    say!("\nDONE. The stock firmware is back on the panel. {reason}.");
    Ok(())
}

#[cfg(test)]
mod tests;
