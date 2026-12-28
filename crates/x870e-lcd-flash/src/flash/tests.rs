use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use super::*;
use crate::guard::Signal;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sent {
    Hid(Vec<u8>),
    Bulk(Vec<u8>),
}

/// Where the simulated panel goes wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fail {
    /// No answer to this command
    Silent(u8),
    /// Writing this command fails
    Write(u8),
    /// Another chunk size is announced
    ChunkSize,
    BulkError(usize),
    BulkShort(usize),
    BulkSilent(usize),
    BulkWrongReport(usize),
    BulkReadError(usize),
}

/// A simulated panel. Time passes only when somebody waits.
#[derive(Default)]
pub struct World {
    pub now: Duration,
    pub sent: Vec<Sent>,
    pub replies: VecDeque<Vec<u8>>,
    pub fail: Option<Fail>,
    pub blocks: usize,
    /// Panel ids which are always there
    pub others: Vec<u16>,
    /// The Extreme's panel is in normal mode during these times (ms)
    pub normal: Vec<(u64, u64)>,
    /// The panel is in Update Mode from this time on
    pub update_from: Option<Duration>,
    /// The panel ignores this many requests for Update Mode
    pub ignore_requests: usize,
    /// Opening the panel fails until it was visible for this long
    pub open_delay: Duration,
    /// The update mode cannot be opened
    pub update_locked: bool,
    /// Ctrl-C at this block
    pub interrupt: Option<(usize, Rc<Guard>)>,
}

#[derive(Clone, Default)]
pub struct MockBus(pub Rc<RefCell<World>>);

struct MockLink {
    world: Rc<RefCell<World>>,
    /// End of the time in which this connection works
    until: Option<Duration>,
}

impl World {
    pub fn window(&self) -> Option<(Duration, Duration)> {
        if self.update_from.is_some_and(|from| self.now >= from) {
            return None;
        }
        self.normal
            .iter()
            .map(|&(a, b)| (Duration::from_millis(a), Duration::from_millis(b)))
            .find(|(a, b)| (*a..*b).contains(&self.now))
    }

    fn answer(&mut self, packet: &[u8]) {
        let command = packet[1];
        if self.fail == Some(Fail::Silent(command)) {
            return;
        }
        let mut reply = vec![0u8; PACKET_LEN];
        reply[..2].copy_from_slice(&[0xec, command]);
        match command {
            0x8c => reply[1] = 0x0c,
            0x7f => {
                let size: u32 = if self.fail == Some(Fail::ChunkSize) { 512 } else { 4096 };
                reply[3..7].copy_from_slice(&size.to_le_bytes());
            }
            0x10 if self.ignore_requests > 0 => {
                self.ignore_requests -= 1;
                return;
            }
            0x10 => self.update_from = self.update_from.or(Some(self.now + Duration::from_millis(40))),
            _ => (),
        }
        self.replies.push_back(reply);
    }
}

impl MockBus {
    pub fn normal() -> Self {
        let bus = Self::default();
        bus.0.borrow_mut().normal = vec![(0, u64::MAX)];
        bus
    }

    pub fn update() -> Self {
        let bus = Self::default();
        bus.0.borrow_mut().update_from = Some(Duration::ZERO);
        bus
    }

    pub fn with(self, change: impl FnOnce(&mut World)) -> Self {
        change(&mut self.0.borrow_mut());
        self
    }

    pub fn sent(&self) -> Vec<Sent> {
        self.0.borrow().sent.clone()
    }

    /// Command bytes of all HID reports.
    pub fn commands(&self) -> Vec<u8> {
        self.sent()
            .iter()
            .filter_map(|sent| match sent {
                Sent::Hid(packet) => Some(packet[1]),
                Sent::Bulk(_) => None,
            })
            .collect()
    }
}

impl Bus for MockBus {
    fn panels(&self) -> Result<Vec<u16>> {
        let mut world = self.0.borrow_mut();
        world.now += Duration::from_millis(1);
        let mut panels = world.others.clone();
        if world.update_from.is_some_and(|from| world.now >= from) {
            panels.push(UPDATE_PRODUCT_ID);
        } else if world.window().is_some() {
            panels.push(EXTREME_PRODUCT_ID);
        }
        Ok(panels)
    }

    fn open_normal(&self) -> Result<Box<dyn Link>> {
        let world = self.0.borrow();
        let (from, until) = world.window().context("no panel in normal mode")?;
        ensure!(world.now >= from + world.open_delay, "permission denied");
        Ok(Box::new(MockLink { world: self.0.clone(), until: Some(until) }))
    }

    fn open_update(&self) -> Result<Box<dyn Link>> {
        let world = self.0.borrow();
        ensure!(!world.update_locked, "permission denied");
        ensure!(world.update_from.is_some_and(|from| world.now >= from), "no panel in update mode");
        Ok(Box::new(MockLink { world: self.0.clone(), until: None }))
    }

    fn now(&self) -> Duration {
        self.0.borrow().now
    }

    fn sleep(&self, time: Duration) {
        self.0.borrow_mut().now += time;
    }
}

impl MockLink {
    fn alive(&self) -> Result<()> {
        let world = self.world.borrow();
        let gone = self.until.is_some_and(|until| {
            world.now >= until || world.update_from.is_some_and(|from| world.now >= from)
        });
        ensure!(!gone, "no such device");
        Ok(())
    }
}

impl Link for MockLink {
    fn write(&self, report: &[u8]) -> Result<()> {
        self.alive()?;
        let mut world = self.world.borrow_mut();
        ensure!(world.fail != Some(Fail::Write(report[1])), "write error");
        // The two modes know different commands
        assert_eq!(self.until.is_some(), report[1] == 0x10, "command 0x{:02x} in the wrong mode", report[1]);
        world.sent.push(Sent::Hid(report.to_vec()));
        world.answer(report);
        Ok(())
    }

    fn read(&self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
        self.alive()?;
        let mut world = self.world.borrow_mut();
        match world.replies.pop_front() {
            Some(reply) if reply.is_empty() => bail!("read error"),
            Some(reply) => {
                buf[..reply.len()].copy_from_slice(&reply);
                Ok(reply.len())
            }
            None => {
                world.now += timeout;
                Ok(0)
            }
        }
    }

    fn write_bulk(&self, data: &[u8], _timeout: Duration) -> Result<usize> {
        assert!(self.until.is_none(), "bulk data in normal mode");
        let mut world = self.world.borrow_mut();
        let block = world.blocks;
        world.blocks += 1;
        if let Some((_, guard)) = world.interrupt.as_ref().filter(|(at, _)| *at == block) {
            guard.signal();
        }
        world.sent.push(Sent::Bulk(data.to_vec()));
        let reply = match world.fail {
            Some(Fail::BulkError(i)) if i == block => bail!("pipe error"),
            Some(Fail::BulkShort(i)) if i == block => return Ok(data.len() - 512),
            Some(Fail::BulkSilent(i)) if i == block => return Ok(data.len()),
            Some(Fail::BulkWrongReport(i)) if i == block => vec![0xee, 0x02, 0, 0],
            Some(Fail::BulkReadError(i)) if i == block => vec![],
            _ => vec![0xee, 0x01, 0, 0],
        };
        world.replies.push_back(reply);
        Ok(data.len())
    }
}

/// The packets as the tool built them before the safety work, copied from that version. A
/// flash with exactly these bytes is known to work.
mod before {
    pub const DEFAULT_FLASH_ADDR: u32 = 0x0010_0000;
    const PACKET_LEN: usize = 65;
    const REPORT_ID: u8 = 0xec;

    pub fn rep_enter_bootloader() -> [u8; PACKET_LEN] {
        let mut p = [0u8; PACKET_LEN];
        p[0] = REPORT_ID;
        p[1] = 0x10;
        p[2..8].copy_from_slice(&[0xaa, 0x41, 0x53, 0x55, 0x53, 0xaa]);
        p
    }

    pub fn rep_info() -> [u8; PACKET_LEN] {
        let mut p = [0u8; PACKET_LEN];
        p[0] = REPORT_ID;
        p[1] = 0x8c;
        p
    }

    pub fn rep_erase(addr: u32, size: u32) -> [u8; PACKET_LEN] {
        let mut p = [0u8; PACKET_LEN];
        p[0] = REPORT_ID;
        p[1] = 0x20;
        p[2] = 0x02;
        p[3] = 0x01;
        p[4] = 0x01;
        p[5..9].copy_from_slice(&addr.to_le_bytes());
        p[10..14].copy_from_slice(&size.to_le_bytes());
        p
    }

    pub fn rep_announce(size: u32) -> [u8; PACKET_LEN] {
        let mut p = [0u8; PACKET_LEN];
        p[0] = REPORT_ID;
        p[1] = 0x7f;
        p[2] = 0x01;
        p[3..7].copy_from_slice(&size.to_le_bytes());
        p
    }

    pub fn rep_devrst() -> [u8; PACKET_LEN] {
        let mut p = [0u8; PACKET_LEN];
        p[0] = REPORT_ID;
        p[1] = 0x2f;
        p[2..8].copy_from_slice(b"DevRst");
        p
    }
}

/// Everything the previous version sent for a normal flash, in its order.
pub fn sequence_before(image: &[u8], with_reboot: bool) -> Vec<Sent> {
    let size = image.len() as u32;
    let hid = |packet: [u8; 65]| Sent::Hid(packet.to_vec());
    let mut all = Vec::new();
    if with_reboot {
        all.push(hid(before::rep_enter_bootloader()));
    }
    all.push(hid(before::rep_info()));
    all.push(hid(before::rep_erase(before::DEFAULT_FLASH_ADDR, size)));
    all.push(hid(before::rep_announce(size)));
    all.extend(image.chunks(4096).map(|block| Sent::Bulk(block.to_vec())));
    all.push(hid(before::rep_devrst()));
    all
}

fn small_image() -> Vec<u8> {
    (0..8 * BULK_CHUNK_SIZE).map(|i| (i % 253) as u8).collect()
}

fn text(result: Result<()>) -> String {
    format!("{:#}", result.unwrap_err())
}

#[test]
fn erase_bytes_are_those_of_the_capture() {
    let p = rep_erase(0x7f_f000);
    assert_eq!(p[..14], [0xec, 0x20, 0x02, 0x01, 0x01, 0, 0, 0x10, 0, 0, 0, 0xf0, 0x7f, 0]);
    assert!(p[14..].iter().all(|&b| b == 0));
}

#[test]
fn sends_the_same_bytes_as_before() {
    // The full size, as a real flash has it
    let image: Vec<u8> = (0..x870e_lcd_patcher::EXPECTED_FW_SIZE).map(|i| (i % 253) as u8).collect();
    let bus = MockBus::normal();
    enter_update_mode(&bus).unwrap();
    write_firmware(&bus, &image, &Guard::new(), "written").unwrap();
    assert!(bus.sent() == sequence_before(&image, true));

    let bus = MockBus::update();
    write_firmware(&bus, &image, &Guard::new(), "written").unwrap();
    assert!(bus.sent() == sequence_before(&image, false));
}

#[test]
fn no_restart_after_an_error() {
    let all = [
        Fail::Silent(0x20),
        Fail::Write(0x20),
        Fail::Silent(0x7f),
        Fail::Write(0x7f),
        Fail::ChunkSize,
        Fail::BulkError(0),
        Fail::BulkError(3),
        Fail::BulkShort(3),
        Fail::BulkSilent(3),
        Fail::BulkWrongReport(3),
        Fail::BulkReadError(3),
        // The very last block counts too
        Fail::BulkSilent(7),
    ];
    for fail in all {
        let bus = MockBus::update().with(|w| w.fail = Some(fail));
        let guard = Guard::new();
        let error = text(write_firmware(&bus, &small_image(), &guard, "written"));
        assert_eq!(guard.signal(), Signal::Exit(AFTER_ERASE));
        assert!(!bus.commands().contains(&0x2f), "{fail:?}");
        assert!(error.contains("LEAVE THE POWER ON") && error.contains("--no-reboot"), "{fail:?}: {error}");
        // Nothing more is sent after a failed block
        if let Fail::BulkError(i) | Fail::BulkShort(i) | Fail::BulkSilent(i) = fail {
            assert_eq!(bus.0.borrow().blocks, i + 1);
        }
    }
}

#[test]
fn error_before_the_erase_changes_nothing() {
    for fail in [Fail::Silent(0x8c), Fail::Write(0x8c)] {
        let bus = MockBus::update().with(|w| w.fail = Some(fail));
        assert!(text(write_firmware(&bus, &small_image(), &Guard::new(), "written")).contains("was not changed"));
        assert!(!bus.commands().contains(&0x20));
    }
    let bus = MockBus::update().with(|w| w.update_locked = true);
    let error = text(write_firmware(&bus, &small_image(), &Guard::new(), "written"));
    assert!(error.contains("as root") && error.contains("permission denied"));
    assert!(bus.sent().is_empty());
}

#[test]
fn unconfirmed_restart_is_explained() {
    let bus = MockBus::update().with(|w| w.fail = Some(Fail::Silent(0x2f)));
    let guard = Guard::new();
    let error = text(write_firmware(&bus, &small_image(), &guard, "written"));
    assert_eq!(guard.signal(), Signal::Exit(DEVRST_FAILED), "not that the image is incomplete");
    assert!(error.contains("every block acknowledged") && error.contains("--no-reboot"));
    assert_eq!(bus.commands().iter().filter(|&&c| c == 0x2f).count(), 1);
}

#[test]
fn firmware_is_never_sent_without_a_single_panel_in_update_mode() {
    for bus in [
        MockBus::normal(),
        MockBus::default(),
        MockBus::update().with(|w| w.others = vec![EXTREME_PRODUCT_ID]),
        MockBus::update().with(|w| w.others = vec![UPDATE_PRODUCT_ID]),
        MockBus::update().with(|w| w.others = vec![GLACIAL_PRODUCT_ID]),
    ] {
        assert!(write_firmware(&bus, &small_image(), &Guard::new(), "written").is_err());
        assert!(bus.sent().is_empty());
    }
}

#[test]
fn glacial_is_refused_next_to_anything() {
    for mut bus in [MockBus::default(), MockBus::normal(), MockBus::update()] {
        bus = bus.with(|w| w.others = vec![GLACIAL_PRODUCT_ID]);
        assert!(find_panel(&bus).unwrap_err().to_string().contains("GLACIAL"));
    }
}

#[test]
fn panel_that_ignores_the_request_is_not_flashed() {
    let bus = MockBus::normal().with(|w| w.ignore_requests = 1);
    assert!(text(enter_update_mode(&bus)).contains("--catch"));
    assert_eq!(bus.commands(), [0x10]);
}

#[test]
fn catch_stops_at_once_in_update_mode() {
    let bus = MockBus::update();
    catch_update_mode(&bus).unwrap();
    assert!(bus.sent().is_empty());
    assert!(bus.0.borrow().now < Duration::from_secs(1));
}

#[test]
fn catch_is_fast_after_the_panel_appears() {
    // The panel lives for 80 ms, and its access rights come after 30 ms
    let bus = MockBus::default().with(|w| {
        w.normal = vec![(60_000, 60_080)];
        w.open_delay = Duration::from_millis(30);
    });
    catch_update_mode(&bus).unwrap();
    let world = bus.0.borrow();
    // The first request took effect 40 ms after it was sent
    let sent_at = world.update_from.unwrap() - Duration::from_millis(40);
    assert!(sent_at <= Duration::from_millis(60_036), "{sent_at:?}");
}

#[test]
fn catch_repeats_until_the_panel_listens() {
    // Six short lives, each with room for a few requests; the first ten are lost
    let bus = MockBus::default().with(|w| {
        w.normal = (1..=6).map(|i| (i * 3000, i * 3000 + 80)).collect();
        w.ignore_requests = 10;
    });
    catch_update_mode(&bus).unwrap();
    let commands = bus.commands();
    assert!(commands.len() >= 11 && commands.iter().all(|&c| c == 0x10));
    assert!(bus.0.borrow().update_from.unwrap() > Duration::from_secs(6));
}

#[test]
fn catch_gives_up_after_some_minutes() {
    // Never there, and there but deaf
    for bus in [
        MockBus::default(),
        MockBus::normal().with(|w| w.ignore_requests = usize::MAX),
    ] {
        assert!(text(catch_update_mode(&bus)).contains("Nothing was erased"));
        let now = bus.0.borrow().now;
        assert!(now >= CATCH_TIME && now < CATCH_TIME + Duration::from_secs(2));
        assert!(bus.commands().iter().all(|&c| c == 0x10));
    }
}

#[test]
fn catch_never_talks_to_a_glacial_or_to_unclear_panels() {
    let bus = MockBus::normal().with(|w| w.others = vec![GLACIAL_PRODUCT_ID]);
    assert!(text(catch_update_mode(&bus)).contains("GLACIAL"));
    assert!(bus.sent().is_empty());

    let bus = MockBus::normal().with(|w| w.others = vec![EXTREME_PRODUCT_ID]);
    assert!(catch_update_mode(&bus).is_err());
    assert!(bus.sent().is_empty());
}
