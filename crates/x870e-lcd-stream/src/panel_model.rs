//! A model of the custom firmware for tests, written from its protocol: buffers, order,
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

    screen_from: Option<Duration>,
    receiving: Option<Frame>,
    ready: VecDeque<Frame>,
    drawing: Option<Drawing>,
    next_refresh: Duration,
    reports: VecDeque<Report>,

    pub announcements: u64,
    pub accepted: u64,
    pub transfers: u64,
    pub events: u64,
    pub connections: u64,
    /// Accepted frames without an event, and the most there ever were
    open_frames: usize,
    pub most_open_frames: usize,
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
            screen_from: None,
            receiving: None,
            ready: VecDeque::new(),
            drawing: None,
            next_refresh: ms(7),
            reports: VecDeque::new(),
            announcements: 0,
            accepted: 0,
            transfers: 0,
            events: 0,
            connections: 0,
            open_frames: 0,
            most_open_frames: 0,
            shown: Vec::new(),
            modes: Vec::new(),
        }
    }

    fn free(&self) -> usize {
        BUFFERS - usize::from(self.receiving.is_some()) - self.ready.len() - usize::from(self.drawing.is_some())
    }

    fn event(&mut self, at: Duration, frame: &Frame, status: u8, reason: u8) {
        self.open_frames -= 1;
        self.events += 1;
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
        self.reports.push_back(report);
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
        (self.receiving, self.drawing, self.screen_from, self.open_frames) = (None, None, None, 0);
        self.ready.clear();
        self.reports.clear();
    }

    fn present(&mut self, now: Duration) -> bool {
        match self.unplugged {
            Some((from, _)) if now >= from => {
                self.reset();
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
                        let bad = (self.bad)(self.accepted - 1);
                        self.drawing = Some(Drawing { frame, done: at + self.decode, bad });
                    } else {
                        self.event(at, &frame, 2, 0x20);
                    }
                }
            }
        }
        if self.receiving.as_ref().is_some_and(|f| now.saturating_sub(f.last_data) > ms(500)) {
            let frame = self.receiving.take().unwrap();
            self.event(now, &frame, 1, 0x12);
        }
    }

    fn reply(&mut self, bytes: &[u8]) {
        let mut report = [0; 65];
        report[..bytes.len()].copy_from_slice(bytes);
        // Replies come before events.
        self.reports.push_front(report);
    }

    fn command(&mut self, now: Duration, r: &Report) {
        match (r[0], r[1], r[2]) {
            (0xec, 0x51, mode) => {
                self.modes.push([r[1], r[2], r[3]]);
                self.drop_waiting(now, 0x14);
                self.screen_from = (mode == 0x20).then_some(now + ms(300));
            }
            (0xec, 0x7e, _) if self.firmware == Firmware::Stock => self.reply(&[0xec, 0x7e, 1]),
            (0xec, 0x7e, 0) => {
                let mut reply = vec![0xec, 0x7e, 0, 1, BUFFERS as u8];
                reply.extend((self.buffer_size as u32).to_le_bytes());
                reply.extend([0xd0, 2, 0, 5, 16, 3, if self.memory_ok { 0 } else { 9 }]);
                reply.extend(((1e6 / self.refresh.as_secs_f64() / 1e3) as u32).to_le_bytes());
                self.reply(&reply);
            }
            (0xec, 0x7e, 1) => {
                let mut reply = vec![0xec, 0x7e, 0, r[3]];
                if r[3] == 0 {
                    reply.extend((self.accepted as u32).to_le_bytes());
                    reply.extend((self.shown.len() as u32).to_le_bytes());
                }
                self.reply(&reply);
            }
            (0xec, 0x7e, 2) => {
                self.drop_waiting(now, 0x13);
                self.reply(&[0xec, 0x7e, 0]);
            }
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
        self.announcements += 1;
        let length = u32::from_le_bytes(r[3..7].try_into().unwrap()) as usize;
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
            self.receiving = Some(Frame { seq, announced: now, length, data: Vec::new(), last_data: now });
            self.accepted += 1;
            self.open_frames += 1;
            self.most_open_frames = self.most_open_frames.max(self.open_frames);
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
                model.unplugged = None;
                model.reset();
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
                if let Some(report) = model.reports.pop_front() {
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
        let speed = self.model()?.link_speed;
        self.clock.sleep(Duration::from_micros(sent as u64 * 1000 / speed));
        let now = self.clock.now();
        let mut model = self.model()?;
        let mut frame = model.receiving.take().expect("data without an accepted announcement");
        frame.data.extend_from_slice(&data[..sent]);
        frame.last_data = now;
        assert!(frame.data.len() <= frame.length, "more data than announced");
        if frame.data.len() == frame.length {
            model.ready.push_back(frame);
        } else {
            model.receiving = Some(frame);
            drop(model);
            self.clock.sleep(timeout);
        }
        Ok(sent)
    }

    fn read_bulk(&mut self, _: &mut [u8], _: Duration) -> Result<usize, LcdError> {
        unreachable!("a stream reads no bulk data")
    }
}
