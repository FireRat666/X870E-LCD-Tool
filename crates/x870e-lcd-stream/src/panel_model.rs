//! A model of the custom firmware for tests, written from its protocol (version 2): buffers, order,
//! refusals and events, in the time of the fake clock. It never opens a device.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use x870e_lcd_core::jpeg_stream::{PanelLink, Report, ReportLink};
use x870e_lcd_core::LcdError;

use crate::clock::fake::FakeClock;
use crate::clock::Clock;

pub fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

const BUFFERS: usize = 4;
const BUFFER_SIZE: usize = 512 * 1024;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Firmware {
    Stock,
    Custom,
}

pub struct Frame {
    seq: u16,
    announced: Duration,
    /// Accepted frames before it
    index: u64,
    length: usize,
    data: Vec<u8>,
    last_data: Duration,
}

struct Drawing {
    frame: Frame,
    done: Duration,
    /// The decoder refuses it when it is done.
    bad: bool,
}

pub struct Model {
    pub firmware: Firmware,
    pub refresh: Duration,
    pub decode: Duration,
    /// Bytes per millisecond
    pub link_speed: u64,
    /// Which accepted frames (counted from 0) do not decode
    pub bad: fn(u64) -> bool,
    /// Which events (counted from 0) get lost
    pub lose_event: fn(u64) -> bool,
    /// Which replies to announcements get lost
    pub lose_reply: fn(u64) -> bool,
    /// Which announcements are refused as busy because of an upload
    pub busy: fn(u64) -> bool,
    /// Which bulk transfers stop in the middle
    pub stall: fn(u64) -> bool,
    pub memory_ok: bool,
    /// Largest frame it takes
    pub buffer_size: usize,
    /// No device in this time
    pub unplugged: Option<(Duration, Duration)>,
    /// It has power while it is unplugged, so it keeps its frames and events.
    pub keeps_power: bool,
    /// Protocol version it reports
    pub version: u8,
    /// The newest accepted `seq`
    pub last_seq: u16,
    /// Which state requests (counted from 0) get no reply
    pub lose_state: fn(u64) -> bool,

    /// Whether it answers the query for its screen
    pub tells_screen: bool,

    /// It shows its stream screen for this long after it was told to show another one.
    pub leaves_late: Duration,
    leaving: Option<(Duration, Report)>,

    screen: [u8; 3],
    screen_from: Option<Duration>,
    receiving: Option<Frame>,
    ready: VecDeque<Frame>,
    drawing: Option<Drawing>,
    next_refresh: Duration,
    replies: VecDeque<Report>,
    event_reports: VecDeque<Report>,
    event_number: u16,

    pub announcements: u64,
    pub accepted: u64,
    pub transfers: u64,
    pub events: u64,
    pub states: u64,
    pub connections: u64,
    /// Accepted frames that have not ended, and the most there ever were
    open: Vec<u16>,
    pub most_open_frames: usize,
    recent_seqs: VecDeque<u16>,
    /// When each frame was shown, and its data
    pub shown: Vec<(Duration, Vec<u8>)>,
    pub modes: Vec<[u8; 3]>,
}

impl Model {
    fn new() -> Self {
        Self {
            firmware: Firmware::Custom,
            refresh: Duration::from_micros(33_580),
            decode: ms(12),
            link_speed: 20_000,
            bad: |_| false,
            lose_event: |_| false,
            lose_reply: |_| false,
            busy: |_| false,
            stall: |_| false,
            memory_ok: true,
            buffer_size: BUFFER_SIZE,
            unplugged: None,
            keeps_power: false,
            version: 2,
            last_seq: 0,
            lose_state: |_| false,
            tells_screen: true,
            leaves_late: Duration::ZERO,
            leaving: None,
            screen: [0x14, 0, 0],
            screen_from: None,
            receiving: None,
            ready: VecDeque::new(),
            drawing: None,
            next_refresh: ms(7),
            replies: VecDeque::new(),
            event_reports: VecDeque::new(),
            event_number: 0,
            announcements: 0,
            accepted: 0,
            transfers: 0,
            events: 0,
            states: 0,
            connections: 0,
            open: Vec::new(),
            most_open_frames: 0,
            recent_seqs: VecDeque::new(),
            shown: Vec::new(),
            modes: Vec::new(),
        }
    }

    fn free(&self) -> usize {
        BUFFERS - usize::from(self.receiving.is_some()) - self.ready.len() - usize::from(self.drawing.is_some())
    }

    /// Number, newest frame and list of open frames, as in events and the state.
    fn ledger(&self) -> [u8; 21] {
        let mut ledger = [0; 21];
        ledger[..2].copy_from_slice(&self.event_number.to_le_bytes());
        ledger[2..4].copy_from_slice(&self.last_seq.to_le_bytes());
        ledger[4] = self.open.len() as u8;
        for (to, seq) in ledger[5..].chunks_mut(2).zip(&self.open) {
            to.copy_from_slice(&seq.to_le_bytes());
        }
        ledger
    }

    fn event(&mut self, at: Duration, frame: &Frame, status: u8, reason: u8) {
        let at_open = self.open.iter().position(|seq| *seq == frame.seq).expect("one event for each frame");
        self.open.remove(at_open);
        self.events += 1;
        self.event_number = self.event_number.wrapping_add(1);
        if (self.lose_event)(self.events - 1) {
            return;
        }
        let mut report = [0; 65];
        report[..2].copy_from_slice(&[0xee, 0x21]);
        report[2..4].copy_from_slice(&frame.seq.to_le_bytes());
        report[4] = status;
        report[5] = self.free() as u8;
        report[6] = reason;
        let time = at.saturating_sub(frame.announced).as_micros() as u32;
        report[8..12].copy_from_slice(&time.to_le_bytes());
        report[12..33].copy_from_slice(&self.ledger());
        if self.event_reports.len() == 32 {
            self.event_reports.pop_front();
        }
        self.event_reports.push_back(report);
    }

    fn drop_waiting(&mut self, at: Duration, reason: u8) {
        for frame in std::mem::take(&mut self.ready) {
            self.event(at, &frame, 1, reason);
        }
        if let Some(frame) = self.receiving.take() {
            self.event(at, &frame, 1, reason);
        }
    }

    fn reset(&mut self) {
        (self.receiving, self.drawing, self.screen_from) = (None, None, None);
        self.screen = [0x14, 0, 0];
        (self.event_number, self.last_seq) = (0, 0);
        self.open.clear();
        self.recent_seqs.clear();
        self.ready.clear();
        self.replies.clear();
        self.event_reports.clear();
    }

    fn present(&mut self, now: Duration) -> bool {
        match self.unplugged {
            Some((from, _)) if now >= from => {
                if !self.keeps_power {
                    self.reset();
                } else if let Some(frame) = self.receiving.take() {
                    self.event(now, &frame, 1, 0x15);
                }
                false
            }
            _ => true,
        }
    }

    /// Everything that happens until `now`
    fn advance(&mut self, now: Duration) {
        while self.next_refresh <= now {
            let at = self.next_refresh;
            self.next_refresh += self.refresh;
            if self.drawing.as_ref().is_some_and(|d| d.done <= at) {
                let Drawing { frame, bad, .. } = self.drawing.take().unwrap();
                if bad {
                    self.event(at, &frame, 2, 0x21);
                } else {
                    self.event(at, &frame, 0, 0);
                    self.shown.push((at, frame.data));
                }
            }
            if self.drawing.is_none() {
                if let Some(frame) = self.ready.pop_back() {
                    let good_header = frame.data.starts_with(&[0xff, 0xd8]) && frame.data.ends_with(&[0xff, 0xd9]);
                    for old in std::mem::take(&mut self.ready) {
                        self.event(at, &old, 1, 0x10);
                    }
                    if good_header {
                        let bad = (self.bad)(frame.index);
                        self.drawing = Some(Drawing { frame, done: at + self.decode, bad });
                    } else {
                        self.event(at, &frame, 2, 0x20);
                    }
                }
            }
        }
        if let Some((_, r)) = self.leaving.take_if(|(at, _)| *at <= now) {
            self.change_screen(now, &r);
        }
        if self.receiving.as_ref().is_some_and(|f| now.saturating_sub(f.last_data) > ms(500)) {
            let frame = self.receiving.take().unwrap();
            self.event(now, &frame, 1, 0x12);
        }
    }

    fn reply(&mut self, bytes: &[u8]) {
        let mut report = [0; 65];
        report[..bytes.len()].copy_from_slice(bytes);
        self.replies.push_back(report);
    }

    fn change_screen(&mut self, now: Duration, r: &Report) {
        self.screen = [r[2], r[3], r[4]];
        self.drop_waiting(now, 0x14);
        if let Some(d) = self.drawing.take() {
            self.event(now, &d.frame, 1, 0x14);
        }
        self.screen_from = (r[2] == 0x20).then_some(now + ms(300));
    }

    fn command(&mut self, now: Duration, r: &Report) {
        match (r[0], r[1], r[2]) {
            (0xec, 0x51, mode) => {
                self.modes.push([r[1], r[2], r[3]]);
                self.leaving = None;
                if mode != 0x20 && !self.leaves_late.is_zero() {
                    self.leaving = Some((now + self.leaves_late, *r));
                } else {
                    self.change_screen(now, r);
                }
            }
            (0xec, 0xd0, _) if self.tells_screen => {
                let [screen, a, b] = self.screen;
                self.reply(&[0xec, 0x50, 0, 1, 0x33, screen, a, b, 1]);
            }
            (0xec, 0x7e, _) if self.firmware == Firmware::Stock => self.reply(&[0xec, 0x7e, 1]),
            (0xec, 0x7e, 0) => {
                let mut reply = vec![0xec, 0x7e, 0, 0, self.version, BUFFERS as u8];
                if self.version == 1 {
                    reply.remove(3);
                }
                reply.extend((self.buffer_size as u32).to_le_bytes());
                reply.extend([0xd0, 2, 0, 5, 16, 3, if self.memory_ok { 0 } else { 9 }]);
                reply.extend(((1e6 / self.refresh.as_secs_f64() / 1e3) as u32).to_le_bytes());
                self.reply(&reply);
            }
            (0xec, 0x7e, 1) => {
                let mut reply = vec![0xec, 0x7e, 0, 1, r[3]];
                if r[3] == 0 {
                    reply.extend((self.accepted as u32).to_le_bytes());
                    reply.extend((self.shown.len() as u32).to_le_bytes());
                }
                self.reply(&reply);
            }
            (0xec, 0x7e, 2) => {
                self.drop_waiting(now, 0x13);
                self.reply(&[0xec, 0x7e, 0, 2]);
            }
            (0xec, 0x7e, 4) => {
                self.states += 1;
                if !(self.lose_state)(self.states - 1) {
                    let mut reply = vec![0xec, 0x7e, 0, 4];
                    reply.extend(self.ledger());
                    reply.extend([self.event_reports.len() as u8, self.free() as u8]);
                    self.reply(&reply);
                }
            }
            (0xec, 0x7e, request) => self.reply(&[0xec, 0x7e, 2, request]),
            (0xec, 0x7f, 4) => self.announce(now, r),
            (0xec, 0x7f, _) => panic!("only JPEG frames are expected"),
            _ => {}
        }
    }

    /// Another program switches the panel to the hardware monitor.
    pub fn show_other_screen(&mut self, now: Duration) {
        let mut report = [0; 65];
        report[..3].copy_from_slice(&[0xec, 0x51, 0x21]);
        self.advance(now);
        self.command(now, &report);
    }

    fn announce(&mut self, now: Duration, r: &Report) {
        let length = u32::from_le_bytes(r[3..7].try_into().unwrap()) as usize;
        if length == 0 {
            // Only asks for the screen, which the firmware checks before the length. Not counted
            let reason = if self.screen_from.is_none_or(|t| now < t) { 1 } else { 2 };
            return self.reply(&[0xec, 0x7f, 2, 0, 0, 0, 0, r[7], r[8], self.free() as u8, reason]);
        }
        self.announcements += 1;
        assert!(r[9..18].iter().all(|b| *b == 0), "a whole frame has no flags and no rectangle");
        let (status, reason) = if !self.memory_ok {
            (2, 0x09)
        } else if self.screen_from.is_none_or(|t| now < t) {
            (2, 0x01)
        } else if !(128..=self.buffer_size).contains(&length) {
            (2, 0x02)
        } else if (self.busy)(self.announcements - 1) {
            (3, 0x08)
        } else if self.receiving.is_some() {
            (3, 0x06)
        } else {
            if self.free() == 0 {
                for old in std::mem::take(&mut self.ready) {
                    self.event(now, &old, 1, 0x10);
                }
            }
            if self.free() == 0 { (3, 0x07) } else { (0, 0) }
        };
        let seq = [r[7], r[8]];
        if status == 0 {
            let seq = u16::from_le_bytes(seq);
            self.receiving = Some(Frame { seq, announced: now, index: self.accepted, length, data: Vec::new(), last_data: now });
            self.accepted += 1;
            assert!(!self.recent_seqs.contains(&seq), "seq {seq} used again within 64 frames");
            self.recent_seqs.push_back(seq);
            if self.recent_seqs.len() > 64 {
                self.recent_seqs.pop_front();
            }
            self.last_seq = seq;
            self.open.push(seq);
            self.most_open_frames = self.most_open_frames.max(self.open.len());
        }
        if !(self.lose_reply)(self.announcements - 1) {
            let l = if status == 0 { [r[3], r[4], r[5], r[6]] } else { [0; 4] };
            let free = self.free() as u8;
            self.reply(&[0xec, 0x7f, status, l[0], l[1], l[2], l[3], seq[0], seq[1], free, reason]);
        }
    }
}

/// One connection to the model
pub struct ModelLink {
    model: Arc<Mutex<Model>>,
    clock: FakeClock,
    connection: u64,
}

#[derive(Clone)]
pub struct Panel {
    pub model: Arc<Mutex<Model>>,
    pub clock: FakeClock,
}

impl Panel {
    pub fn new(change: impl FnOnce(&mut Model)) -> Self {
        let mut model = Model::new();
        change(&mut model);
        Self { model: Arc::new(Mutex::new(model)), clock: FakeClock::new() }
    }

    pub fn connect(&self) -> Result<ModelLink, LcdError> {
        let mut model = self.model.lock().unwrap();
        let now = self.clock.now();
        if let Some((from, to)) = model.unplugged {
            if now >= to {
                model.present(now);
                model.unplugged = None;
            } else if now >= from {
                return Err(LcdError::NotFound(0x0b05, 0x1c83));
            }
        }
        model.connections += 1;
        Ok(ModelLink { model: self.model.clone(), clock: self.clock.clone(), connection: model.connections })
    }
}

impl ModelLink {
    fn model(&self) -> Result<MutexGuard<'_, Model>, LcdError> {
        let mut model = self.model.lock().unwrap();
        let now = self.clock.now();
        if !model.present(now) || model.connections != self.connection {
            return Err(LcdError::Usb(rusb_no_device()));
        }
        model.advance(now);
        Ok(model)
    }
}

fn rusb_no_device() -> x870e_lcd_core::UsbError {
    x870e_lcd_core::UsbError::NoDevice
}

impl ReportLink for ModelLink {
    fn write_report(&mut self, report: &Report) -> Result<(), LcdError> {
        self.clock.sleep(Duration::from_micros(300));
        let now = self.clock.now();
        self.model()?.command(now, report);
        Ok(())
    }

    fn read_report(&mut self, timeout: Duration) -> Result<Option<Report>, LcdError> {
        let end = self.clock.now() + timeout;
        loop {
            let next = {
                let mut model = self.model()?;
                // Replies come before events.
                if let Some(report) = model.replies.pop_front().or_else(|| model.event_reports.pop_front()) {
                    return Ok(Some(report));
                }
                model.next_refresh
            };
            let now = self.clock.now();
            if now >= end {
                return Ok(None);
            }
            self.clock.sleep(end.min(next) - now);
        }
    }
}

impl PanelLink for ModelLink {
    fn write_bulk(&mut self, data: &[u8], timeout: Duration) -> Result<usize, LcdError> {
        let stalls = {
            let mut model = self.model()?;
            model.transfers += 1;
            (model.stall)(model.transfers - 1)
        };
        let sent = if stalls { data.len() / 2 } else { data.len() };
        let (sent, time) = {
            let mut model = self.model()?;
            let sent = sent.min((model.link_speed * timeout.as_millis() as u64) as usize);
            let time = Duration::from_micros(sent as u64 * 1000 / model.link_speed);
            // Data comes all the time until then, so the panel does not give up.
            let frame = model.receiving.as_mut().expect("data without an accepted announcement");
            frame.last_data = self.clock.now() + time;
            (sent, time)
        };
        self.clock.sleep(time);
        let now = self.clock.now();
        let mut model = self.model()?;
        // Given up in the meantime, for example because of another screen
        let Some(mut frame) = model.receiving.take() else { return Ok(0) };
        frame.data.extend_from_slice(&data[..sent]);
        frame.last_data = now;
        assert!(frame.data.len() <= frame.length, "more data than announced");
        if frame.data.len() == frame.length {
            model.ready.push_back(frame);
        } else {
            model.receiving = Some(frame);
            drop(model);
            self.clock.sleep(timeout.saturating_sub(time));
        }
        Ok(sent)
    }

    fn read_bulk(&mut self, _: &mut [u8], _: Duration) -> Result<usize, LcdError> {
        unreachable!("a stream reads no bulk data")
    }
}
