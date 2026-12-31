//! Stands in for a panel with the custom firmware's animations: in the demo mode of the window
//! and in tests. Written from the firmware's protocol. It never opens a device.

use std::collections::VecDeque;
use std::time::Duration;

use crate::animation::{FileKind, Reason, Slot, VERSION};
use crate::animation_file::{check, JpegProblem, Limits};
use crate::device::LcdError;
use crate::jpeg_stream::{PanelLink, Report, ReportLink};
use crate::protocol::{BULK_CHUNK_SIZE, CUSTOM_SLOT_COUNT, PACKET_LEN};

const SLOTS: usize = CUSTOM_SLOT_COUNT as usize;

struct Upload {
    slot: Slot,
    announced: usize,
    data: Vec<u8>,
}

#[derive(Default)]
struct Load {
    state: u8,
    file: Option<Slot>,
    reason: u8,
    detail: u32,
    data: Vec<u8>,
    loaded: usize,
    frames: u32,
    period_us: u32,
}

pub struct PanelModel {
    /// Stock firmware does not know command `7C`.
    pub custom: bool,
    /// The first builds do not count loads and refuse a picture with zeros behind it.
    pub first_build: bool,
    pub limits: Limits,
    /// The external memory did not pass its check.
    pub memory_ok: bool,
    pub total: usize,
    pub files: [[Option<Vec<u8>>; SLOTS]; 2],
    /// Bytes that are loaded between two questions about the state
    pub load_piece: usize,
    /// How long each block of an upload takes, for the demo mode
    pub block_time: Duration,
    /// How long it really waits for reports that do not come
    pub longest_wait: Duration,
    /// The decoder gives up while it plays this slot.
    pub undecodable: Option<Slot>,
    /// So many loads find the storage busy. The panel tries again by itself.
    pub busy_loads: u32,
    /// The answer to the opening of a file: an error, or `None` if it gets lost
    pub open_result: Option<u8>,
    /// This command gets no answer.
    pub silent: Option<u8>,
    /// It erases a file, but the answer gets lost.
    pub mute_erase: bool,
    /// How many questions about the state come before it changes its screen
    pub late: u32,
    /// The USB connection ends after so many blocks.
    pub unplug_after: Option<usize>,
    /// Background (on, type, slot), S0 (on, slot), S5 (on, slot), as command `7C` has them
    pub choice: [u8; 7],
    pub saved: Option<[u8; 7]>,
    /// It takes no choice that is to be saved.
    pub refuse_save: bool,
    pub blocked: bool,
    /// So many choices are taken without an answer.
    pub mute_choices: u32,
    /// The last command `51`: screen and its two arguments
    pub screen: [u8; 3],
    /// All commands that came, without zeros at the end
    pub commands: Vec<Vec<u8>>,

    selected: Option<Slot>,
    upload: Option<Upload>,
    load: Load,
    /// Starts of a load, as the state tells it
    loads: u8,
    files_changed: bool,
    /// A file to load, and the questions about the state until then
    coming: Option<(Slot, u32)>,
    blocks: usize,
    reports: VecDeque<Report>,
}

impl PanelModel {
    pub fn new(change: impl FnOnce(&mut Self)) -> Self {
        let mut model = Self {
            custom: true,
            first_build: false,
            limits: Limits::default(),
            memory_ok: true,
            total: 32_000_000,
            files: std::array::from_fn(|_| std::array::from_fn(|_| None)),
            load_piece: 2_000_000,
            block_time: Duration::ZERO,
            longest_wait: Duration::ZERO,
            undecodable: None,
            busy_loads: 0,
            open_result: Some(0),
            silent: None,
            mute_erase: false,
            late: 1,
            unplug_after: None,
            choice: [0; 7],
            saved: None,
            refuse_save: false,
            blocked: false,
            screen: [0x14, 0, 0],
            commands: Vec::new(),
            selected: None,
            upload: None,
            load: Load::default(),
            loads: 0,
            mute_choices: 0,
            files_changed: false,
            coming: None,
            blocks: 0,
            reports: VecDeque::new(),
        };
        change(&mut model);
        model
    }

    /// To change it: the panel loads it again.
    pub fn file(&mut self, slot: Slot) -> &mut Option<Vec<u8>> {
        self.files_changed = true;
        &mut self.files[slot.kind as usize][usize::from(slot.number)]
    }

    fn used(&self) -> usize {
        let stored = self.files.iter().flatten().flatten().map(Vec::len).sum::<usize>();
        stored + self.upload.as_ref().map_or(0, |u| u.data.len())
    }

    fn report(&mut self, bytes: &[u8]) {
        let mut report = [0; PACKET_LEN];
        report[..bytes.len()].copy_from_slice(bytes);
        self.reports.push_back(report);
    }

    fn slot(kind: u8, number: u8) -> Option<Slot> {
        let kind = match kind {
            0 => FileKind::Avi,
            1 => FileKind::Jpeg,
            _ => return None,
        };
        (number < CUSTOM_SLOT_COUNT).then_some(Slot { kind, number })
    }

    /// `AnimCore_Begin`
    fn begin(&mut self, slot: Slot) {
        if self.load.state == 3 && self.load.file == Some(slot) && !self.files_changed {
            return;
        }
        self.load = Load { file: Some(slot), ..Load::default() };
        self.loads = self.loads.wrapping_add(1);
        let fail = if !self.memory_ok {
            Some(Reason::MEMORY)
        } else if self.upload.is_some() || self.busy_loads > 0 {
            self.busy_loads = self.busy_loads.saturating_sub(1);
            Some(Reason::STORAGE_BUSY)
        } else {
            self.files_changed = false;
            match self.files[slot.kind as usize][usize::from(slot.number)].clone() {
                None => Some(Reason::NO_FILE),
                Some(data) => {
                    self.load.data = data;
                    let most = if slot.kind == FileKind::Avi { self.limits.max_file } else { self.limits.max_frame };
                    (self.load.data.len() > most).then_some(Reason::TOO_BIG)
                }
            }
        };
        self.load.state = if fail.is_some() { 4 } else { 1 };
        self.load.reason = fail.unwrap_or(Reason::NONE).0;
    }

    /// `AnimCore_Step`
    fn step(&mut self) {
        if let Some((slot, questions)) = self.coming.take() {
            if questions > 0 {
                self.coming = Some((slot, questions - 1));
                return;
            }
            return self.begin(slot);
        }
        if let (4, Some(slot), None) = (self.load.state, self.load.file, &self.upload) {
            if self.load.reason == Reason::STORAGE_BUSY.0 {
                return self.begin(slot);
            }
        }
        let load = &mut self.load;
        match load.state {
            1 if load.loaded < load.data.len() => {
                load.loaded = (load.loaded + self.load_piece).min(load.data.len());
            }
            1 => load.state = 2,
            2 if self.first_build && load.data.starts_with(&[0xff, 0xd8]) && load.data.ends_with(&[0]) => {
                (load.state, load.reason, load.detail) = (4, Reason::FRAME.0, JpegProblem::End.code().into());
            }
            2 => match check(&load.data, &self.limits) {
                Ok(info) => {
                    load.state = 3;
                    load.frames = info.frames;
                    load.period_us = 1_000_000 / info.fps.max(1);
                    if self.undecodable == load.file {
                        (load.state, load.reason) = (4, Reason::DECODE.0);
                    }
                }
                Err(e) => {
                    let (reason, detail) = e.as_reported();
                    (load.state, load.reason, load.detail) = (4, reason.0, detail);
                }
            },
            _ => {}
        }
    }

    fn show_background(&mut self) {
        if self.screen[0] == 0x21 && self.choice[0] == 1 {
            if let Some(slot) = Self::slot(self.choice[1], self.choice[2]) {
                self.coming = Some((slot, self.late));
            }
        }
    }

    fn animation_command(&mut self, r: &Report) {
        if !self.custom {
            return self.report(&[0xec, 0x7c, 1]);
        }
        let choose = |choice: &mut [u8; 7], at: usize, values: &[u8]| {
            choice[at..at + values.len()].copy_from_slice(values);
            choice[0] <= 1 && choice[1] <= 1 && choice[3] <= 1 && choice[5] <= 1
                && [2, 4, 6].iter().all(|&at| choice[at] < CUSTOM_SLOT_COUNT)
        };
        let mut choice = self.choice;
        let good = match r[2] {
            0 => {
                let mut reply = vec![0xec, 0x7c, 0, 0, VERSION, 0xd0, 2, 0, 5];
                reply.extend((self.limits.max_file as u32).to_le_bytes());
                reply.extend((self.limits.max_frame as u32).to_le_bytes());
                reply.push(if self.memory_ok { 0 } else { Reason::MEMORY.0 });
                return self.report(&reply);
            }
            1 => {
                self.step();
                let load = &self.load;
                let file = load.file.unwrap_or(Slot::avi(0));
                let mut reply = vec![0xec, 0x7c, 0, 1, load.state, file.kind as u8, file.number, load.reason];
                let words = [load.detail, load.data.len() as u32, load.loaded as u32, load.frames, load.period_us, 0];
                reply.extend(words.iter().flat_map(|w| w.to_le_bytes()));
                reply.extend(self.choice);
                reply.push(self.blocked.into());
                reply.push(if self.first_build { 0 } else { self.loads });
                return self.report(&reply);
            }
            2 => choose(&mut choice, 0, &r[4..7]),
            3 => choose(&mut choice, 3, &r[4..8]),
            _ => false,
        };
        if !good || r[3] > 1 || (r[3] == 1 && self.refuse_save) {
            return self.report(&[0xec, 0x7c, 2, r[2]]);
        }
        self.choice = choice;
        self.blocked = false;
        if r[3] == 1 {
            self.saved = Some(choice);
        }
        if r[2] == 2 {
            self.show_background();
        }
        if self.mute_choices > 0 {
            self.mute_choices -= 1;
            return;
        }
        self.report(&[0xec, 0x7c, 0, r[2]]);
    }

    fn file_operation(&mut self, operation: u8) {
        self.report(&[0xec, 0x73, 0]);
        let Some(slot) = self.selected else { return self.report(&[0xee, 0x13, 6, operation]) };
        let result = match operation {
            1 if self.open_result.is_some_and(|r| r != 0) => self.open_result.unwrap_or(0),
            1 => {
                *self.file(slot) = None;
                self.upload = Some(Upload { slot, announced: 0, data: Vec::new() });
                0
            }
            3 => if self.file(slot).take().is_some() { 0 } else { 4 },
            0xff => {
                if let Some(upload) = self.upload.take() {
                    *self.file(upload.slot) = Some(upload.data);
                }
                0
            }
            _ => 7,
        };
        if operation == 1 && self.open_result.is_none() || operation == 3 && self.mute_erase {
            return;
        }
        self.report(&[0xee, 0x13, result, operation]);
    }

    fn command(&mut self, r: &Report) {
        let length = r.iter().rposition(|b| *b != 0).map_or(0, |last| last + 1);
        self.commands.push(r[1..length.max(1)].to_vec());
        if self.silent == Some(r[1]) {
            return;
        }
        match r[1] {
            0x51 => {
                let uploaded = r[2] == 0x14 && r[3] == 1;
                if uploaded && !self.custom {
                    return self.report(&[0xec, 0x51, 2]);
                }
                self.screen = [r[2], r[3], r[4]];
                if uploaded {
                    self.coming = Some((Slot::avi(r[4]), self.late));
                } else {
                    self.show_background();
                }
                self.report(&[0xec, 0x51, 0]);
            }
            0x52 => self.report(&[0xec, 0x52, 0]),
            0x71 => {
                self.report(&[0xec, 0x71, 0]);
                self.report(&[0xee, 0x12, 0]);
            }
            0xf1 => {
                let mask = |files: &[Option<Vec<u8>>; SLOTS]| {
                    files.iter().enumerate().fold(0u32, |mask, (i, file)| mask | u32::from(file.is_some()) << i)
                };
                let kilobytes = |bytes: usize| ((bytes / 1024) as u32).to_le_bytes();
                let mut reply = vec![0xec, 0x71, 0, 1];
                reply.extend(kilobytes(self.total));
                reply.extend(kilobytes(self.total.saturating_sub(self.used())));
                for files in &self.files {
                    reply.push(CUSTOM_SLOT_COUNT);
                    reply.extend(mask(files).to_le_bytes());
                }
                self.report(&reply);
            }
            0x72 => {
                let slot = Self::slot(r[3], r[4]).filter(|_| r[2] == 1);
                self.selected = slot.or(self.selected);
                self.report(&[0xec, 0x72, if slot.is_some() { 0 } else { 2 }]);
            }
            0x73 => self.file_operation(r[2]),
            0x7c => self.animation_command(r),
            0x7f => {
                let length = u32::from_le_bytes([r[3], r[4], r[5], r[6]]) as usize;
                let ready = match &mut self.upload {
                    Some(upload) if r[2] == 2 && length > 0 && upload.data.is_empty() => {
                        upload.announced = length;
                        true
                    }
                    _ => false,
                };
                self.report(&[0xec, 0x7f, if ready { 0 } else { 2 }]);
            }
            _ => {}
        }
    }
}

impl ReportLink for PanelModel {
    fn write_report(&mut self, report: &Report) -> Result<(), LcdError> {
        self.command(report);
        Ok(())
    }

    fn read_report(&mut self, timeout: Duration) -> Result<Option<Report>, LcdError> {
        let report = self.reports.pop_front();
        if report.is_none() {
            std::thread::sleep(timeout.min(self.longest_wait));
        }
        Ok(report)
    }
}

impl PanelLink for PanelModel {
    fn write_bulk(&mut self, data: &[u8], _: Duration) -> Result<usize, LcdError> {
        std::thread::sleep(self.block_time);
        if self.unplug_after == Some(self.blocks) {
            return Err(LcdError::Usb(rusb::Error::NoDevice));
        }
        self.blocks += 1;
        let room = self.total.saturating_sub(self.used());
        let Some(upload) = &mut self.upload else { return Ok(0) };
        let whole = data.len() == BULK_CHUNK_SIZE && upload.data.len() + data.len() <= upload.announced;
        assert!(whole, "the panel gets whole blocks and not more than announced");
        let written = data.len().min(room);
        upload.data.extend_from_slice(&data[..written]);
        let [low, high] = (written as u16).to_le_bytes();
        self.report(&[0xee, 0x14, 0, low, high]);
        Ok(data.len())
    }

    fn read_bulk(&mut self, _: &mut [u8], _: Duration) -> Result<usize, LcdError> {
        Ok(0)
    }
}
