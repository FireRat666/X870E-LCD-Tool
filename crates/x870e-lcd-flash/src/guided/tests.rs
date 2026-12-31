use std::cell::RefCell;
use std::rc::Rc;

use anyhow::ensure;

use super::*;
use crate::confirm::tests::{image, MockConsole};
use crate::device::{Found, Link, Target, EXTREME_PRODUCT_ID, GLACIAL_PRODUCT_ID, UPDATE_PRODUCT_ID};
use crate::guard::Signal;
use crate::image::Kind;

/// How the panel shows up on the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Gone,
    Normal,
    Update,
}
use Mode::*;

/// What the panel does after an event: (ms after it, new mode).
type Course = &'static [(u64, Mode)];

const GOOD_START: Course = &[(300, Gone), (4000, Normal)];
const TO_UPDATE: Course = &[(100, Gone), (1500, Update)];
/// Crash after 2 s, watchdog after 5 s more
const CRASH_TO_UPDATE: Course = &[(7000, Gone), (8500, Update)];

struct Sim {
    now: Duration,
    mode: Mode,
    ahead: Vec<(Duration, Mode)>,
    /// One course for each flash
    starts: Vec<Course>,
    crash: Course,
    /// Answer to "Crash!"
    status: Option<u8>,
    replies: Vec<Vec<u8>>,
    incoming: Vec<u8>,
    flashed: Vec<Vec<u8>>,
    crash_requests: Vec<Duration>,
    last_start: Duration,
    /// Ctrl-C at this block, counted over all flashes
    interrupt: Option<(usize, Rc<Guard>)>,
    blocks: usize,
    glacial: bool,
    cannot_open: bool,
    /// The bus cannot be read in this time (ms after the last start)
    unreadable: Option<(u64, u64)>,
    /// The same for the first image
    unreadable_first: Option<(u64, u64)>,
    target: Target,
    /// When what is on the bus is another panel at another port
    other: fn(&Sim) -> bool,
}

#[derive(Clone)]
struct SimBus(Rc<RefCell<Sim>>);
struct SimLink(Rc<RefCell<Sim>>, Mode);

impl Sim {
    fn follow(&mut self, course: Course) {
        self.ahead = course
            .iter()
            .map(|&(ms, mode)| (self.now + Duration::from_millis(ms), mode))
            .collect();
    }

    fn advance(&mut self, time: Duration) {
        self.now += time;
        while self.ahead.first().is_some_and(|(at, _)| *at <= self.now) {
            self.mode = self.ahead.remove(0).1;
        }
    }
}

impl SimBus {
    fn new(starts: &[Course], crash: Course) -> Self {
        Self(Rc::new(RefCell::new(Sim {
            now: Duration::ZERO,
            mode: Update,
            ahead: vec![],
            starts: starts.to_vec(),
            crash,
            status: Some(0),
            replies: vec![],
            incoming: vec![],
            flashed: vec![],
            crash_requests: vec![],
            last_start: Duration::ZERO,
            interrupt: None,
            blocks: 0,
            glacial: false,
            cannot_open: false,
            unreadable: None,
            unreadable_first: None,
            target: Target::default(),
            other: |_| false,
        })))
    }

    fn with(self, change: impl FnOnce(&mut Sim)) -> Self {
        change(&mut self.0.borrow_mut());
        self
    }

    /// Which images were flashed completely.
    fn flashed(&self) -> Vec<&'static str> {
        let name = |data: &Vec<u8>| if *data == stock().data { "stock" } else { "custom" };
        self.0.borrow().flashed.iter().map(name).collect()
    }

    fn crash_requests(&self) -> usize {
        self.0.borrow().crash_requests.len()
    }

    fn seconds(&self) -> u64 {
        self.0.borrow().now.as_secs()
    }
}

impl Bus for SimBus {
    fn panels(&self) -> Result<Vec<u16>> {
        let mut sim = self.0.borrow_mut();
        sim.advance(Duration::from_millis(1));
        let running = (sim.now - sim.last_start).as_millis() as u64;
        let unreadable = match sim.flashed.len() {
            1 => sim.unreadable_first,
            2 => sim.unreadable,
            _ => None,
        };
        ensure!(!unreadable.is_some_and(|(a, b)| (a..b).contains(&running)), "cannot read");
        let port = if (sim.other)(&sim) { "8-2" } else { "8-9" };
        let found = |product, port: &str| Found { product, port: port.into() };
        let mut panels = match sim.mode {
            Gone => vec![],
            Normal => vec![found(EXTREME_PRODUCT_ID, port)],
            Update => vec![found(UPDATE_PRODUCT_ID, port)],
        };
        if sim.glacial {
            panels.push(found(GLACIAL_PRODUCT_ID, "1-1"));
        }
        Ok(sim.target.look(&panels))
    }

    fn open_normal(&self) -> Result<Box<dyn Link>> {
        let sim = self.0.borrow();
        ensure!(sim.mode == Normal && !sim.cannot_open, "cannot open");
        Ok(Box::new(SimLink(self.0.clone(), Normal)))
    }

    fn open_update(&self) -> Result<Box<dyn Link>> {
        ensure!(self.0.borrow().mode == Update, "cannot open");
        Ok(Box::new(SimLink(self.0.clone(), Update)))
    }

    /// Goes on with every look, as a real clock does
    fn now(&self) -> Duration {
        let mut sim = self.0.borrow_mut();
        sim.advance(Duration::from_nanos(100));
        sim.now
    }

    fn sleep(&self, time: Duration) {
        self.0.borrow_mut().advance(time);
    }
}

impl Link for SimLink {
    fn write(&self, report: &[u8]) -> Result<()> {
        let mut sim = self.0.borrow_mut();
        ensure!(sim.mode == self.1, "no such device");
        let mut reply = vec![0u8; 65];
        reply[..2].copy_from_slice(&[0xec, report[1]]);
        match (self.1, report[1], &report[2..8]) {
            (Normal, 0x10, [0xaa, b'A', b'S', b'U', b'S', 0xaa]) => sim.follow(TO_UPDATE),
            (Normal, 0x10, b"Crash!") => {
                assert!(report[8..].iter().all(|&b| b == 0));
                let now = sim.now;
                sim.crash_requests.push(now);
                if sim.status != Some(2) && sim.crash_requests.len() == 1 {
                    let course = sim.crash;
                    sim.follow(course);
                }
                match sim.status {
                    Some(status) => reply[2] = status,
                    None => return Ok(()),
                }
            }
            (Update, 0x8c, _) => reply[1] = 0x0c,
            (Update, 0x20, _) => sim.incoming.clear(),
            (Update, 0x7f, _) => reply[3..7].copy_from_slice(&4096u32.to_le_bytes()),
            (Update, 0x2f, b"DevRst") => {
                let data = std::mem::take(&mut sim.incoming);
                sim.flashed.push(data);
                let start = sim.starts.remove(0);
                sim.last_start = sim.now;
                sim.follow(start);
            }
            other => panic!("unexpected command {other:?}"),
        }
        sim.replies.push(reply);
        Ok(())
    }

    fn read(&self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
        let mut sim = self.0.borrow_mut();
        if sim.replies.is_empty() {
            sim.advance(timeout);
            ensure!(sim.mode == self.1, "no such device");
            return Ok(0);
        }
        let reply = sim.replies.remove(0);
        buf[..reply.len()].copy_from_slice(&reply);
        Ok(reply.len())
    }

    fn write_bulk(&self, data: &[u8], _timeout: Duration) -> Result<usize> {
        let mut sim = self.0.borrow_mut();
        assert_eq!(self.1, Update);
        sim.incoming.extend_from_slice(data);
        if let Some((block, guard)) = &sim.interrupt {
            if *block == sim.blocks {
                assert_eq!(guard.signal(), Signal::Finish);
            }
        }
        sim.blocks += 1;
        sim.replies.push(vec![0xee, 0x01]);
        Ok(data.len())
    }
}

fn custom() -> Image {
    Image { name: "custom.bin".into(), ..image(Kind::Custom { recovery: true }) }
}

fn stock() -> Image {
    Image { name: "stock.bin".into(), data: vec![0x11; 4 * 4096], ..image(Kind::Stock) }
}

fn go_with(bus: &SimBus, answers: &[&'static str], guard: &Guard) -> Result<()> {
    test_recovery(bus, &MockConsole::new(answers), guard, &custom(), &stock())
}

fn go(bus: &SimBus, answers: &[&'static str]) -> Result<()> {
    go_with(bus, answers, &Guard::new())
}

fn error(bus: &SimBus) -> String {
    format!("{:#}", go(bus, &[]).unwrap_err())
}

#[test]
fn normally_the_image_is_flashed_once_and_never_crashed() {
    let bus = SimBus::new(&[GOOD_START], TO_UPDATE);
    flash_once(&bus, &Guard::new(), &custom(), &stock()).unwrap();
    assert_eq!(bus.flashed(), ["custom"]);
    assert_eq!(bus.crash_requests(), 0);
    assert!(bus.0.borrow().now < seconds(30), "no long wait after the start");

    let bus = SimBus::new(&[CRASH_TO_UPDATE], TO_UPDATE);
    let error = flash_once(&bus, &Guard::new(), &custom(), &stock()).unwrap_err().to_string();
    assert!(error.contains("FAILED ITS TRIAL"), "{error}");
}

#[test]
fn recovery_is_proven_and_the_image_flashed_again() {
    let bus = SimBus::new(&[GOOD_START, GOOD_START], CRASH_TO_UPDATE);
    // No answers: there must be no question
    go(&bus, &[]).unwrap();
    assert_eq!(bus.flashed(), ["custom", "custom"]);
    let sim = bus.0.borrow();
    // The request came directly after the start, long before the end of the trial
    assert_eq!(sim.crash_requests.len(), 1);
    assert!(sim.crash_requests[0] < seconds(8));
    // Watched for the whole time after the panel appeared (4 s after the restart)
    assert!(sim.now - sim.last_start >= seconds(4) + STEADY);
    assert_eq!(sim.mode, Normal);
}

#[test]
fn another_panel_proves_nothing_and_is_not_flashed() {
    // After the first flash, and in Update Mode after the crash
    for (other, crashes) in [
        ((|s| s.flashed.len() == 1) as fn(&Sim) -> bool, 0),
        (|s| !s.crash_requests.is_empty(), 1),
    ] {
        let bus = SimBus::new(&[GOOD_START, GOOD_START], CRASH_TO_UPDATE).with(|s| s.other = other);
        let error = error(&bus);
        assert!(error.contains("did not appear") && error.contains("another panel"), "{error}");
        assert_eq!((bus.flashed(), bus.crash_requests()), (vec!["custom"], crashes));
    }
    // While the panel is watched
    let bus = SimBus::new(&[GOOD_START, GOOD_START], CRASH_TO_UPDATE)
        .with(|s| s.other = |s| s.flashed.len() == 2 && s.now - s.last_start > seconds(30));
    assert!(error(&bus).contains("did not appear"));
}

#[test]
fn image_that_fails_its_trial_at_once() {
    let bus = SimBus::new(&[&[(300, Gone), (9000, Update)]], CRASH_TO_UPDATE);
    let error = error(&bus);
    assert!(error.contains("FAILED ITS TRIAL") && error.contains("stock.bin --no-reboot"), "{error}");
    assert_eq!((bus.flashed().len(), bus.crash_requests()), (1, 0));
}

#[test]
fn bootloader_that_does_not_start_the_image() {
    let error = error(&SimBus::new(&[&[]], CRASH_TO_UPDATE));
    assert!(error.contains("stayed in Update Mode") && error.contains("stock.bin --no-reboot"));
}

#[test]
fn dark_panel_is_watched_for_minutes() {
    // The firmware's own limit brings the Update Mode after 180 s
    let bus = SimBus::new(&[&[(300, Gone), (181_000, Update)]], CRASH_TO_UPDATE);
    assert!(error(&bus).contains("FAILED ITS TRIAL"));

    // Never
    let bus = SimBus::new(&[&[(300, Gone)]], CRASH_TO_UPDATE);
    let error = error(&bus);
    assert!(error.contains("LEAVE THE POWER ON") && error.contains("stock.bin --catch"));
    assert!((240..245).contains(&bus.seconds()));
    assert_eq!((bus.flashed().len(), bus.crash_requests()), (1, 0));
}

#[test]
fn late_start_is_still_tested() {
    let bus = SimBus::new(&[&[(300, Gone), (50_000, Normal)], GOOD_START], CRASH_TO_UPDATE);
    go(&bus, &[]).unwrap();
    assert_eq!((bus.flashed().len(), bus.crash_requests()), (2, 1));
}

#[test]
fn refused_test_is_reported_without_a_second_flash() {
    let bus = SimBus::new(&[GOOD_START], CRASH_TO_UPDATE).with(|s| s.status = Some(2));
    go(&bus, &[]).unwrap();
    assert_eq!((bus.flashed().len(), bus.crash_requests()), (1, 1));
    assert!(bus.seconds() >= 79);
}

#[test]
fn missing_answer_is_decided_by_what_the_panel_does() {
    let bus = SimBus::new(&[GOOD_START, GOOD_START], CRASH_TO_UPDATE).with(|s| s.status = None);
    go(&bus, &[]).unwrap();
    assert_eq!(bus.flashed(), ["custom", "custom"]);
}

#[test]
fn recovery_that_does_not_work() {
    const CRASH_TO_NORMAL: Course = &[(7000, Gone), (11_000, Normal)];
    // Stock only when the phrase is typed
    for answer in ["", "y", "stock"] {
        let bus = SimBus::new(&[GOOD_START], CRASH_TO_NORMAL);
        let error = format!("{:#}", go(&bus, &[answer]).unwrap_err());
        assert!(error.contains("does not work") && error.contains(&command(&stock())));
        assert_eq!(bus.flashed(), ["custom"]);
        assert_eq!(bus.0.borrow().mode, Normal);
    }
    let bus = SimBus::new(&[GOOD_START, GOOD_START], CRASH_TO_NORMAL);
    go(&bus, &["FLASH STOCK"]).unwrap();
    assert_eq!(bus.flashed(), ["custom", "stock"]);
    assert_eq!(bus.0.borrow().mode, Normal);
}

#[test]
fn panel_that_never_restarts_proves_nothing() {
    let bus = SimBus::new(&[GOOD_START], &[]);
    assert!(error(&bus).contains("not proven"));
    assert_eq!(bus.flashed(), ["custom"]);
}

#[test]
fn dark_panel_after_the_crash() {
    // Update Mode comes late
    let bus = SimBus::new(&[GOOD_START, GOOD_START], &[(7000, Gone), (125_000, Update)]);
    go(&bus, &[]).unwrap();
    assert_eq!(bus.flashed(), ["custom", "custom"]);

    // Never
    let bus = SimBus::new(&[GOOD_START], &[(7000, Gone)]);
    assert!(error(&bus).contains("--catch"));
    assert!((240..260).contains(&bus.seconds()));
    assert_eq!(bus.flashed(), ["custom"]);
}

#[test]
fn restart_while_the_panel_is_watched() {
    let cases: [(Course, &str); 3] = [
        (&[(300, Gone), (4000, Normal), (50_000, Gone), (52_000, Update)], "FAILED ITS TRIAL"),
        (&[(300, Gone), (4000, Normal), (50_000, Gone), (54_000, Normal)], "Do not trust this image"),
        (&[(300, Gone), (4000, Normal), (50_000, Gone)], "--catch"),
    ];
    for (course, text) in cases {
        let bus = SimBus::new(&[GOOD_START, course], CRASH_TO_UPDATE);
        let error = error(&bus);
        assert!(error.contains(text), "{error}");
        assert_eq!(bus.flashed(), ["custom", "custom"]);
    }
}

#[test]
fn time_in_which_the_bus_cannot_be_read_does_not_count() {
    let good = || SimBus::new(&[GOOD_START, GOOD_START], CRASH_TO_UPDATE);
    let bus = good().with(|s| s.unreadable = Some((60_000, 61_000)));
    go(&bus, &[]).unwrap();
    let sim = bus.0.borrow();
    assert!(sim.now - sim.last_start >= seconds(61) + STEADY);
    drop(sim);

    let bus = good().with(|s| s.unreadable = Some((60_000, u64::MAX)));
    assert!(error(&bus).contains("COULD NOT BE VERIFIED"));
}

#[test]
fn bus_that_cannot_be_read_is_no_missing_restart() {
    // From the flash on, and from the request to crash on: for the usual time, then for ever
    for (from, to_first, crashes) in [(0, 35_000, 0), (5000, 60_000, 1)] {
        let bus = SimBus::new(&[GOOD_START, GOOD_START], CRASH_TO_UPDATE)
            .with(|s| s.unreadable_first = Some((from, to_first)));
        go(&bus, &[]).unwrap();
        assert_eq!((bus.flashed().len(), bus.crash_requests()), (2, 1), "it goes on when the bus can be read");

        let bus = SimBus::new(&[GOOD_START], CRASH_TO_UPDATE).with(|s| s.unreadable_first = Some((from, u64::MAX)));
        // Without an answer: there must be no question about stock
        let error = error(&bus);
        assert!(error.contains("NOT KNOWN") && !error.contains("not proven"), "{error}");
        assert!((240..260).contains(&bus.seconds()));
        assert_eq!((bus.flashed(), bus.crash_requests()), (vec!["custom"], crashes));
    }
}

#[test]
fn commands_can_be_copied_with_any_path() {
    assert_eq!(shell_word("/a/ALDR4-S7R7-0109.bin"), "/a/ALDR4-S7R7-0109.bin");
    assert_eq!(shell_word("my files/it's $HOME.bin"), r"'my files/it'\''s $HOME.bin'");
    assert_eq!(shell_word("-x.bin"), "./-x.bin");
    // Also when the program is not in the PATH
    assert_eq!(program(), shell_word(std::env::current_exe().unwrap().to_str().unwrap()));
    let stock = Image { name: "a b.bin".into(), ..stock() };
    // Without it the tool would only say that it needs it
    let sudo = if cfg!(unix) { "  sudo " } else { "  " };
    assert!(repair(&stock).contains(&format!("{sudo}{} 'a b.bin' --no-reboot", program())));
    assert!(lost(&stock).contains(&format!("{sudo}{} 'a b.bin' --catch", program())));
}

#[cfg(unix)]
#[test]
fn paths_that_no_command_can_show_are_refused() {
    use std::os::unix::ffi::OsStrExt;
    let good = Path::new("/a/b c.bin");
    let bad = Path::new(std::ffi::OsStr::from_bytes(b"/a/\xff.bin"));
    check_paths(good, Some(good)).unwrap();
    check_paths(good, None).unwrap();
    for (stock, program) in [(bad, good), (good, bad)] {
        let error = check_paths(stock, Some(program)).unwrap_err().to_string();
        assert!(error.contains("Nothing was sent"), "{error}");
    }
}

#[test]
fn panel_that_cannot_be_opened() {
    let bus = SimBus::new(&[GOOD_START], CRASH_TO_UPDATE).with(|s| s.cannot_open = true);
    assert!(error(&bus).contains("could not be sent"));
    assert_eq!(bus.crash_requests(), 0);
}

#[test]
fn glacial_that_appears_stops_everything() {
    let bus = SimBus::new(&[GOOD_START], CRASH_TO_UPDATE).with(|s| s.glacial = true);
    assert!(error(&bus).contains("GLACIAL"));
    assert!(bus.flashed().is_empty());
}

#[test]
fn ctrl_c_during_a_flash_finishes_it() {
    // In the first flash, in the last block of it, and in the second flash
    for (block, flashes, text) in [(1, 1, "not finished"), (3, 1, "not finished"), (5, 2, "recovery is proven")] {
        let guard = Rc::new(Guard::new());
        let bus = SimBus::new(&[GOOD_START, GOOD_START], CRASH_TO_UPDATE)
            .with(|s| s.interrupt = Some((block, guard.clone())));
        let error = format!("{:#}", go_with(&bus, &[], &guard).unwrap_err());
        assert!(error.contains(text), "{error}");
        assert_eq!(bus.flashed().len(), flashes);
        assert!(bus.0.borrow().flashed.iter().all(|data| *data == custom().data));
        // Pressed again later, it ends the program with the same advice
        assert!(matches!(guard.signal(), Signal::Exit(note) if note.contains(text)));
    }
}
