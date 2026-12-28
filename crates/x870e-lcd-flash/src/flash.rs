//! Finding the panel, bringing it into Update Mode and writing the image.

use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use tracing::debug;

use crate::device::{Bus, Link, EXTREME_PRODUCT_ID, GLACIAL_PRODUCT_ID, UPDATE_PRODUCT_ID};
use crate::guard::{say, Guard};

const PACKET_LEN: usize = 65;
type Packet = [u8; PACKET_LEN];
const REPORT_ID: u8 = 0xec;
/// Bytes 5..14 of the erase command up to the size, exactly as in the capture of ASUS's
/// updater: `00 00 10 00 00`, then the size in bytes 10..14.
///
/// Known: these bytes write the image to the place where it runs (0x70001000).
/// Not known: how the bootloader divides them. Read as a little-endian number at byte 5
/// they are 0x00100000, with an unexplained zero before the size. Read at byte 6 they are
/// 0x00001000, directly followed by the size, which fits the address 0x70000000 + 0x1000
/// and is therefore more likely. Nobody has tried another value and nobody knows what one
/// would overwrite (perhaps the bootloader), so there is no option to change it.
const ERASE_TARGET: [u8; 5] = [0x00, 0x00, 0x10, 0x00, 0x00];
pub const BULK_CHUNK_SIZE: usize = 4096;
const BULK_ACK_TIMEOUT: Duration = Duration::from_secs(30);
/// Lets the kernel finish with the new device.
const SETTLE: Duration = Duration::from_millis(300);

/// How long `--catch` waits.
const CATCH_TIME: Duration = Duration::from_secs(5 * 60);
/// Pause between two looks at the bus while the panel is away.
const CATCH_POLL: Duration = Duration::from_millis(2);
/// Time after which the request for Update Mode is repeated.
const CATCH_REPEAT: Duration = Duration::from_millis(20);

/// Longer than the firmware waits before it crashes, because each request starts that again.
const CRASH_ANSWER: Duration = Duration::from_secs(3);

const AFTER_ERASE: &str = "\
FLASHING FAILED after the erase command. The firmware of the panel is incomplete now.
  - The panel was NOT restarted. It should still be in Update Mode, where it can be repaired.
  - LEAVE THE POWER ON. Do not shut down, restart or suspend the computer.
  - Run this tool again with --no-reboot, best with the official stock image";
const DEVRST_FAILED: &str = "\
The panel did not confirm the restart. The whole image was written and every block acknowledged.
  - If the panel comes back by itself, everything is good.
  - If it stays in Update Mode (0b05:1c82), LEAVE THE POWER ON and run this tool again with
    --no-reboot, best with the official stock image";
const NOTHING_ERASED: &str = "\
Stopped before the erase command, the firmware of the panel was not changed.
If the panel is in Update Mode (0b05:1c82), leave the power on and run this tool again with
--no-reboot.
If the reason is a missing permission, run it as root, or install the current udev rules of this
project: older ones do not cover the Update Mode";

/// What is on the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Missing,
    Normal,
    Update,
    /// More than one panel, or one that is just changing its mode
    Unclear,
}

/// Looks for the panel. A Glacial on the bus is always an error, whatever else is there:
/// a panel in Update Mode could then be the Glacial's.
pub fn find_panel(bus: &dyn Bus) -> Result<Panel> {
    let panels = bus.panels().context("cannot list the USB devices")?;
    if panels.contains(&GLACIAL_PRODUCT_ID) {
        bail!(GlacialFound);
    }
    Ok(match panels[..] {
        [] => Panel::Missing,
        [EXTREME_PRODUCT_ID] => Panel::Normal,
        [UPDATE_PRODUCT_ID] => Panel::Update,
        _ => Panel::Unclear,
    })
}

#[derive(Debug, thiserror::Error)]
#[error(
    "The panel of a ROG Crosshair X870E GLACIAL (0b05:1d93) is connected. This tool is only for the \
     ROG Crosshair X870E Extreme, nothing is sent"
)]
pub struct GlacialFound;

/// Sends an HID command and waits for an ACK with the given prefix.
fn command(bus: &dyn Bus, link: &dyn Link, packet: &Packet, ack: &[u8], timeout: Duration) -> Result<Packet> {
    let mut buf = [0u8; PACKET_LEN];
    // Discard old reports
    while link.read(&mut buf, Duration::from_millis(20)).unwrap_or(0) > 0 {}
    debug!("hid cmd 0x{:02x}: {:02x?}", packet[1], &packet[..8]);
    link.write(packet)?;

    let start = bus.now();
    while bus.now() - start < timeout {
        let n = link.read(&mut buf, Duration::from_millis(100))?;
        if n >= ack.len() && &buf[..ack.len()] == ack {
            return Ok(buf);
        }
        if n > 0 {
            debug!("unexpected report while waiting for 0x{:02x}: {:02x?}", packet[1], &buf[..n.min(8)]);
        }
    }
    bail!("timed out waiting for ACK {ack:02x?} (command 0x{:02x})", packet[1]);
}

/// Waits for the per-packet bulk write ACK (`ee 01`).
fn wait_bulk_ack(bus: &dyn Bus, link: &dyn Link, index: usize) -> Result<()> {
    let mut buf = [0u8; PACKET_LEN];
    let start = bus.now();
    while bus.now() - start < BULK_ACK_TIMEOUT {
        let n = link.read(&mut buf, Duration::from_secs(1))?;
        if n >= 2 && buf[..2] == [0xee, 0x01] {
            return Ok(());
        }
        if n > 0 {
            bail!("packet {index}: unexpected report {:02x?} (expected ee 01)", &buf[..n.min(8)]);
        }
    }
    bail!("packet {index}: no ee 01 ACK within {BULK_ACK_TIMEOUT:?}");
}

fn packet(start: &[u8]) -> Packet {
    let mut p = [0u8; PACKET_LEN];
    p[0] = REPORT_ID;
    p[1..1 + start.len()].copy_from_slice(start);
    p
}

/// Update Mode request: ec 10 aa "ASUS" aa.
fn rep_enter_bootloader() -> Packet {
    packet(&[0x10, 0xaa, b'A', b'S', b'U', b'S', 0xaa])
}

/// Flash info probe: ec 8c.
fn rep_info() -> Packet {
    packet(&[0x8c])
}

/// Erase and prepare: ec 20 02 01 01 <target> <size>, all from the capture.
fn rep_erase(size: u32) -> Packet {
    let mut p = packet(&[0x20, 0x02, 0x01, 0x01]);
    p[5..10].copy_from_slice(&ERASE_TARGET);
    p[10..14].copy_from_slice(&size.to_le_bytes());
    p
}

/// Bulk transfer announcement: ec 7f 01 <size>. Subcommand 1 is firmware (2 is a custom
/// image, 3 frame streaming).
fn rep_announce(size: u32) -> Packet {
    let mut p = packet(&[0x7f, 0x01]);
    p[3..7].copy_from_slice(&size.to_le_bytes());
    p
}

/// Asks an image on trial to crash on purpose: ec 10 "Crash!". Same frame as "DevRst" in
/// normal mode.
fn rep_crash() -> Packet {
    packet(b"\x10Crash!")
}

/// The answer of a custom firmware to the request to crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashAnswer {
    Accepted,
    Refused(u8),
    /// No answer, but the firmware may have got the request. What the panel does next decides.
    Silent,
}

/// Asks the running firmware to crash on purpose. An error means that
/// the panel could not even be opened.
pub fn request_crash(bus: &dyn Bus) -> Result<CrashAnswer> {
    let start = bus.now();
    let mut sent = false;
    let mut problem = None;
    while bus.now() - start < Duration::from_secs(10) {
        // Its access rights may come a moment after the device
        let link = match bus.open_normal() {
            Ok(link) => link,
            Err(e) => {
                if sent {
                    break;
                }
                problem = Some(e);
                bus.sleep(Duration::from_millis(50));
                continue;
            }
        };
        match command(bus, link.as_ref(), &rep_crash(), &[REPORT_ID, 0x10], CRASH_ANSWER) {
            Ok(answer) if answer[2] == 0 => return Ok(CrashAnswer::Accepted),
            // After a first request without an answer this is not a clear no
            Ok(answer) if !sent => return Ok(CrashAnswer::Refused(answer[2])),
            Ok(_) => break,
            Err(e) => {
                debug!("request to crash: {e:#}");
                sent = true;
                problem = Some(e);
            }
        }
    }
    match problem {
        Some(e) if !sent => Err(e).context("the request for the recovery test could not be sent"),
        _ => Ok(CrashAnswer::Silent),
    }
}

/// Verify and restart: ec 2f "DevRst".
fn rep_devrst() -> Packet {
    packet(b"\x2fDevRst")
}

/// Gives a panel that has just appeared a moment.
pub fn settle(bus: &dyn Bus) {
    bus.sleep(SETTLE);
}

/// Asks a running panel to restart in Update Mode, once, and waits until it is there.
pub fn enter_update_mode(bus: &dyn Bus) -> Result<()> {
    let link = bus.open_normal().context("cannot open the panel")?;
    say!("[0/5] Entering bootloader (ec 10 aa 41 53 55 53 aa)...");
    link.write(&rep_enter_bootloader())?;

    // The ACK ec 10 is not needed: the panel may be gone before it is read
    let mut buf = [0u8; PACKET_LEN];
    let start = bus.now();
    while bus.now() - start < Duration::from_secs(3) {
        match link.read(&mut buf, Duration::from_millis(100)) {
            Ok(n) if n >= 3 && buf[..2] == [REPORT_ID, 0x10] => break,
            Ok(_) => (),
            Err(_) => break,
        }
    }
    drop(link);

    let start = bus.now();
    while bus.now() - start < Duration::from_secs(10) {
        bus.sleep(Duration::from_millis(100));
        if find_panel(bus)? == Panel::Update {
            bus.sleep(SETTLE);
            say!("      panel is in Update Mode (0x{UPDATE_PRODUCT_ID:04x})");
            return Ok(());
        }
    }
    bail!(
        "The panel did not change to Update Mode (0b05:1c82) within 10 s. Nothing was erased. \
         If it restarts again and again, use --catch"
    )
}

/// Waits for a panel that restarts again and again and asks it for Update Mode as soon as it
/// can be reached. The request is repeated until the panel is in Update Mode, because one
/// that comes too early or too late in the short life of the firmware is lost.
pub fn catch_update_mode(bus: &dyn Bus) -> Result<()> {
    say!("Waiting up to {} minutes for the panel. It can be switched off and on now.", CATCH_TIME.as_secs() / 60);
    let start = bus.now();
    let mut link: Option<Box<dyn Link>> = None;
    let mut visible = false;
    let mut seen = 0;
    let mut requests = 0;
    let mut last_problem = None;
    while bus.now() - start < CATCH_TIME {
        let panel = match find_panel(bus) {
            Ok(panel) => panel,
            Err(e) if e.is::<GlacialFound>() => return Err(e),
            // The list can fail while a device disappears
            Err(e) => {
                last_problem = Some(e);
                bus.sleep(CATCH_POLL);
                continue;
            }
        };
        if panel == Panel::Update {
            bus.sleep(SETTLE);
            if matches!(find_panel(bus), Ok(Panel::Update)) {
                say!("      panel is in Update Mode (0x{UPDATE_PRODUCT_ID:04x}) after {requests} request(s)");
                return Ok(());
            }
            continue;
        }
        if panel != Panel::Normal {
            link = None;
            visible = false;
            bus.sleep(CATCH_POLL);
            continue;
        }

        if !visible {
            visible = true;
            seen += 1;
            say!("      panel seen ({seen})");
        }
        if link.is_none() {
            match bus.open_normal() {
                Ok(open) => link = Some(open),
                // Its access rights may come a moment after the device
                Err(e) => last_problem = Some(e),
            }
        }
        let Some(open) = &link else {
            bus.sleep(CATCH_POLL);
            continue;
        };
        let mut buf = [0u8; PACKET_LEN];
        let result = open.write(&rep_enter_bootloader()).and_then(|()| {
            requests += 1;
            open.read(&mut buf, CATCH_REPEAT)
        });
        match result {
            // The answer came: give the panel a moment before the request is repeated
            Ok(n) if n > 0 => bus.sleep(CATCH_REPEAT),
            Ok(_) => (),
            // Most likely the panel has just restarted; open it again
            Err(e) => {
                last_problem = Some(e);
                link = None;
                bus.sleep(CATCH_POLL);
            }
        }
    }

    let problem = last_problem.map_or(String::new(), |e| format!("\nLast problem: {e:#}"));
    bail!(
        "The panel did not reach Update Mode within {} minutes (seen {seen} times, {requests} requests sent). \
         Nothing was erased.\n\
         If it was seen but no request was sent, run the tool as root: access rights set by udev come late.\n\
         If it is never seen, this tool cannot repair it over USB.{problem}",
        CATCH_TIME.as_secs() / 60
    )
}

/// Writes the image. DevRst is sent only after every block was acknowledged; after any
/// error the panel is left in the bootloader, because that is where it can be repaired.
/// The note is shown when the user breaks off after the image is written.
pub fn write_firmware(bus: &dyn Bus, image: &[u8], guard: &Guard, note: &'static str) -> Result<()> {
    ensure!(!image.is_empty() && image.len() % BULK_CHUNK_SIZE == 0, "wrong image size");

    let link = prepare(bus).context(NOTHING_ERASED)?;
    let link = link.as_ref();
    guard.begin_write()?;
    let written = write_blocks(bus, link, image).context(AFTER_ERASE);
    let failed = if written.is_ok() { DEVRST_FAILED } else { AFTER_ERASE };
    let result = written.and_then(|()| restart(bus, link));
    guard.end_write(if result.is_ok() { note } else { failed });
    result
}

/// Only for a panel that has acknowledged every block.
fn restart(bus: &dyn Bus, link: &dyn Link) -> Result<()> {
    say!("[5/5] DevRst (ec 2f)...");
    command(bus, link, &rep_devrst(), &[REPORT_ID, 0x2f, 0x00], Duration::from_secs(5))
        .context(DEVRST_FAILED)?;
    say!("\nDONE. Panel is rebooting into the new firmware.");
    Ok(())
}

/// Opens the panel in Update Mode and asks for the flash information. Changes nothing.
fn prepare(bus: &dyn Bus) -> Result<Box<dyn Link>> {
    let found = find_panel(bus)?;
    ensure!(found == Panel::Update, "No single panel in Update Mode (0b05:1c82) found");

    // Its access rights may come a moment after the device
    let start = bus.now();
    let link = loop {
        match bus.open_update() {
            Ok(link) => break link,
            Err(e) if bus.now() - start > Duration::from_secs(3) => return Err(e),
            Err(_) => bus.sleep(Duration::from_millis(100)),
        }
    };

    say!("[1/5] Info probe (ec 8c)...");
    let ack = command(bus, link.as_ref(), &rep_info(), &[REPORT_ID, 0x0c, 0x00], Duration::from_secs(5))?;
    say!("      flash info: {:02x?}", &ack[2..18]);
    Ok(link)
}

fn write_blocks(bus: &dyn Bus, link: &dyn Link, image: &[u8]) -> Result<()> {
    let size = image.len() as u32;
    say!("[2/5] Erase/prepare (ec 20): size=0x{size:x}. Do not interrupt from here on.");
    let start = bus.now();
    command(bus, link, &rep_erase(size), &[REPORT_ID, 0x20, 0x00], Duration::from_secs(10))?;
    say!("      accepted in {:.2}s", (bus.now() - start).as_secs_f32());

    say!("[3/5] Announce (ec 7f 01): size=0x{size:x}");
    let ack = command(bus, link, &rep_announce(size), &[REPORT_ID, 0x7f, 0x00], Duration::from_secs(10))?;
    let chunk = u32::from_le_bytes(ack[3..7].try_into().unwrap()) as usize;
    say!("      device accepted, chunk size = {chunk} bytes");
    ensure!(
        chunk == BULK_CHUNK_SIZE,
        "device reported unexpected chunk size {chunk} (expected {BULK_CHUNK_SIZE})"
    );

    let packets = image.len() / chunk;
    say!("[4/5] Flashing {packets} x {chunk}B packets via bulk EP 0x02...");
    let start = bus.now();
    for (i, data) in image.chunks_exact(chunk).enumerate() {
        let sent = link
            .write_bulk(data, Duration::from_secs(10))
            .with_context(|| format!("bulk write {i} failed"))?;
        ensure!(sent == chunk, "bulk write {i}: transferred {sent}/{chunk} bytes");
        wait_bulk_ack(bus, link, i)?;
        if i % 64 == 0 || i == packets - 1 {
            let done = i + 1;
            let elapsed = (bus.now() - start).as_secs_f32();
            say!(
                "      {done}/{packets} ({:5.1}%)  {elapsed:6.1}s elapsed  ETA {:5.1}s",
                100.0 * done as f32 / packets as f32,
                elapsed / done as f32 * (packets - done) as f32
            );
        }
    }
    say!("      done in {:.1}s", (bus.now() - start).as_secs_f32());
    Ok(())
}

#[cfg(test)]
pub mod tests;
