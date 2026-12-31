//! Uploaded animations, an extension of the custom panel firmware (command `7C`, version 1).
//! The stock firmware answers it with "unknown command" and never shows an uploaded animation.
//!
//! Offsets count from the report ID, as in the byte strings of the firmware's documents.

use std::fmt;
use std::time::Duration;

use thiserror::Error;

use crate::animation_file::{self, megabytes, FileError, FileInfo, JpegProblem, Limits};
use crate::device::LcdError;
use crate::jpeg_stream::{request, u16_at, u32_at, PanelLink, ReplyStatus, Report, ReportLink};
use crate::protocol::{
    new_packet, packet_hw_layout, packet_set_mode, upload, DisplayMode, HwLayout, BULK_CHUNK_SIZE,
    CUSTOM_SLOT_COUNT, PANEL_HEIGHT, PANEL_WIDTH,
};

pub const VERSION: u8 = 1;
pub const CMD_ANIMATION: u8 = 0x7c;
const REQUEST_CAPABILITIES: u8 = 0;
const REQUEST_STATE: u8 = 1;
const REQUEST_BACKGROUND: u8 = 2;
const REQUEST_POWER: u8 = 3;
const EVENT_REPORT_ID: u8 = 0xee;
const EVENT_SCANNED: u8 = 0x12;
const EVENT_FILE: u8 = 0x13;
const EVENT_WRITTEN: u8 = 0x14;
const FILE_OPEN: u8 = 1;
const FILE_DELETE: u8 = 3;
const FILE_CLOSE: u8 = 0xff;

/// Between two looks at the state
const POLL: Duration = Duration::from_millis(200);
/// The panel changes its screen some time after the command. Until then the state is still
/// about the file before, even if that was in the same slot. A new number in `loads` shows the
/// change. Without one, as from the first builds, the state counts after so many looks.
const SETTLED: u32 = 3;
/// Looks without any progress before the tool gives up, and looks that may find the storage busy: each
/// new try of the panel counts in `loads`, but is no progress.
const PATIENCE: u32 = 40;

/// The two kinds of files, each with slots of its own
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    Avi = 0,
    /// The custom images
    Jpeg = 1,
}

impl fmt::Display for FileKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if *self == Self::Avi { "animation" } else { "image" })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Slot {
    pub kind: FileKind,
    pub number: u8,
}

impl Slot {
    pub fn avi(number: u8) -> Self {
        Self { kind: FileKind::Avi, number }
    }

    pub fn jpeg(number: u8) -> Self {
        Self { kind: FileKind::Jpeg, number }
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} slot {}", self.kind, self.number)
    }
}

/// Why the panel does not show a file
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reason(pub u8);

impl Reason {
    pub const NONE: Self = Self(0);
    pub const NO_FILE: Self = Self(1);
    pub const TOO_BIG: Self = Self(2);
    pub const READ: Self = Self(3);
    pub const STORAGE_BUSY: Self = Self(4);
    pub const MEMORY: Self = Self(5);
    pub const STRUCTURE: Self = Self(0x10);
    pub const CUT_OFF: Self = Self(0x11);
    pub const RATE: Self = Self(0x12);
    pub const SIZE: Self = Self(0x13);
    pub const NO_FRAMES: Self = Self(0x14);
    pub const INDEX: Self = Self(0x15);
    pub const CHUNK: Self = Self(0x16);
    pub const FRAME: Self = Self(0x17);
    pub const DECODE: Self = Self(0x18);
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self.0 {
            0x00 => "no reason given",
            0x01 => "there is no file in this slot",
            0x02 => "the file is larger than the panel's memory allows",
            0x03 => "the panel could not read the file from its flash",
            0x04 => "an upload, a deletion or formatting is in progress",
            0x05 => "the panel's external memory is too small, so it cannot play any uploaded animation",
            0x10 => "the file is not an AVI of the structure that the panel reads",
            0x11 => "the file is cut off",
            0x12 => "the frame rate is not between 1 and 60 per second",
            0x13 => "the file is not 720 x 1280",
            0x14 => "the file has no list of frames",
            0x15 => "the file's index is missing or does not fit (a file with sound also gives this)",
            0x16 => "the file has something else than frames, or a frame that is too small or too large",
            0x17 => "the panel's decoder cannot take a frame",
            0x18 => "the panel's decoder gave up three times while playing",
            other => return write!(f, "unknown reason {other:02x}"),
        };
        f.write_str(text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub version: u8,
    pub width: u16,
    pub height: u16,
    pub max_file: u32,
    pub max_frame: u32,
    /// Not [`Reason::NONE`]: nothing can be played
    pub reason: Reason,
}

impl Capabilities {
    pub fn limits(&self) -> Limits {
        Limits { max_file: self.max_file as usize, max_frame: self.max_frame as usize }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadState {
    Nothing,
    Loading,
    Checking,
    Ready,
    Failed,
    Unknown(u8),
}

/// Which uploaded files the panel uses in place of its own animations. `None`: its own
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Choice {
    /// Behind the hardware monitor
    pub background: Option<Slot>,
    /// Animation slot for the start and while the PC runs
    pub running: Option<u8>,
    /// Animation slot while the PC is off
    pub standby: Option<u8>,
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let slot = |slot: Option<Slot>| slot.map_or("built in".to_string(), |s| s.to_string());
        write!(
            f,
            "background of the monitor: {}; start-up: {}; standby: {}",
            slot(self.background),
            slot(self.running.map(Slot::avi)),
            slot(self.standby.map(Slot::avi))
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub load: LoadState,
    /// The file it is about
    pub slot: Slot,
    pub reason: Reason,
    pub detail: u32,
    pub size: u32,
    pub loaded: u32,
    pub frames: u32,
    pub period_us: u32,
    pub decoder_errors: u32,
    pub choice: Choice,
    /// The saved choice is not used because the last start ended with it.
    pub blocked: bool,
    /// One more with every load that begins, modulo 256. The first builds always send 0.
    pub loads: u8,
}

impl State {
    fn parse(r: &Report) -> Self {
        let kind = |byte: u8| if byte == 1 { FileKind::Jpeg } else { FileKind::Avi };
        Self {
            load: match r[4] {
                0 => LoadState::Nothing,
                1 => LoadState::Loading,
                2 => LoadState::Checking,
                3 => LoadState::Ready,
                4 => LoadState::Failed,
                other => LoadState::Unknown(other),
            },
            slot: Slot { kind: kind(r[5]), number: r[6] },
            reason: Reason(r[7]),
            detail: u32_at(r, 8),
            size: u32_at(r, 12),
            loaded: u32_at(r, 16),
            frames: u32_at(r, 20),
            period_us: u32_at(r, 24),
            decoder_errors: u32_at(r, 28),
            choice: Choice {
                background: (r[32] == 1).then_some(Slot { kind: kind(r[33]), number: r[34] }),
                running: (r[35] == 1).then_some(r[36]),
                standby: (r[37] == 1).then_some(r[38]),
            },
            blocked: r[39] != 0,
            loads: r[40],
        }
    }

    /// The reason with what the detail adds
    pub fn why(&self) -> String {
        let frame = self.detail >> 8;
        match self.reason {
            // Newer builds ignore the zeros that fill up the last block of an upload.
            Reason::FRAME if self.slot.kind == FileKind::Jpeg && self.detail as u8 == JpegProblem::End.code() => {
                "the JPEG's end is missing, or something follows it. The first builds of the custom firmware \
                 refuse images from \"set-image\" for this: update it, or store the image with \"animation upload\""
                    .to_string()
            }
            Reason::FRAME => {
                format!("{} (frame {frame}: {})", self.reason, JpegProblem::describe(self.detail as u8))
            }
            // The firmware's document names only reason 17, but its code tells the frame here too.
            Reason::CHUNK => format!("{} (frame {frame})", self.reason),
            reason => reason.to_string(),
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let slot = self.slot;
        match self.load {
            LoadState::Nothing => write!(f, "nothing is loaded"),
            LoadState::Loading => write!(
                f, "{slot} is loading: {} of {}", megabytes(self.loaded as usize), megabytes(self.size as usize)
            ),
            LoadState::Checking => write!(f, "{slot} is being checked"),
            LoadState::Ready => write!(f, "{slot} is ready ({})", megabytes(self.size as usize)),
            LoadState::Failed => write!(f, "{slot} cannot be shown: {}", self.why()),
            LoadState::Unknown(n) => write!(f, "{slot}: unknown state {n}"),
        }
    }
}

#[derive(Debug, Error)]
pub enum AnimationError {
    #[error(transparent)]
    Link(#[from] LcdError),
    #[error("This panel's firmware cannot show your own animations. ASUS's firmware only plays its built-in \
             ones; it takes the custom firmware, built with ANIM=1")]
    Stock,
    #[error("The panel does not answer the question about animations")]
    NoAnswer,
    #[error("The firmware has version {0} of the animation commands, but this tool knows version {VERSION}")]
    Version(u8),
    #[error("The panel cannot show it: {0}")]
    NotPossible(Reason),
    #[error("The file cannot be used: {0}")]
    File(#[from] FileError),
    #[error("The panel refused the command to {0}")]
    Refused(&'static str),
    #[error("The panel did not answer the command to {0}")]
    Silent(&'static str),
    #[error("The panel has no room: the file needs {} and {} are free. Erase a slot first", megabytes(*.needed), megabytes(*.free))]
    NoRoom { needed: usize, free: usize },
    #[error("The panel's storage is full. The incomplete file was deleted: erase a slot, then try again")]
    Full,
    #[error("The panel could not {what} the file (its file system reports error {code})")]
    Storage { what: &'static str, code: u8 },
    #[error("{0} cannot be shown: {why}", why = .1)]
    NotShown(Slot, String),
    #[error("The panel does not load {0}. It may show another screen")]
    NotLoaded(Slot),
    #[error("Slot {0} does not exist: the panel has the slots 0 to {max}", max = CUSTOM_SLOT_COUNT - 1)]
    InvalidSlot(u8),
    #[error("Cancelled")]
    Cancelled,
}

type Result<T, E = AnimationError> = std::result::Result<T, E>;

fn packet(bytes: &[u8]) -> Report {
    let mut packet = new_packet();
    packet[1..=bytes.len()].copy_from_slice(bytes);
    packet
}

pub fn packet_capabilities() -> Report {
    packet(&[CMD_ANIMATION, REQUEST_CAPABILITIES])
}

pub fn packet_state() -> Report {
    packet(&[CMD_ANIMATION, REQUEST_STATE])
}

pub fn packet_background(background: Option<Slot>, save: bool) -> Report {
    let slot = background.unwrap_or(Slot::avi(0));
    let on = background.is_some().into();
    packet(&[CMD_ANIMATION, REQUEST_BACKGROUND, save.into(), on, slot.kind as u8, slot.number])
}

pub fn packet_power(running: Option<u8>, standby: Option<u8>, save: bool) -> Report {
    let [r, s] = [running, standby].map(|slot| [slot.is_some().into(), slot.unwrap_or(0)]);
    packet(&[CMD_ANIMATION, REQUEST_POWER, save.into(), r[0], r[1], s[0], s[1]])
}

pub fn packet_show(slot: u8) -> Report {
    packet(&[0x51, 0x14, 1, slot])
}

fn packet_select(slot: Slot) -> Report {
    packet(&[0x72, 1, slot.kind as u8, slot.number])
}

fn packet_file(operation: u8) -> Report {
    packet(&[0x73, operation])
}

/// The panel's flash volume
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Storage {
    pub total_kb: u32,
    pub free_kb: u32,
    animations: u32,
    images: u32,
}

impl Storage {
    pub fn is_filled(&self, slot: Slot) -> bool {
        let mask = if slot.kind == FileKind::Avi { self.animations } else { self.images };
        mask >> slot.number & 1 == 1
    }

    pub fn next_free(&self, kind: FileKind) -> Option<Slot> {
        (0..CUSTOM_SLOT_COUNT).map(|number| Slot { kind, number }).find(|slot| !self.is_filled(*slot))
    }
}

/// What a job that takes long has done
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Uploading { done: usize, total: usize },
    /// The panel reads the file into its memory.
    Loading { done: u32, total: u32 },
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (text, done, total) = match *self {
            Self::Uploading { done, total } => ("Uploading", done, total),
            Self::Loading { done, total } => ("The panel loads it", done as usize, total as usize),
        };
        write!(f, "{text}: {} of {} ({} %)", megabytes(done), megabytes(total), done * 100 / total.max(1))
    }
}

/// Gets each step. False cancels the job.
pub type OnStep<'a> = &'a mut dyn FnMut(Step) -> bool;

/// Waits by listening, so that a model of the panel needs no time.
fn pause(link: &mut dyn ReportLink, time: Duration) -> Result<()> {
    // Late replies to other commands must not end it early.
    for _ in 0..20 {
        if link.read_report(time)?.is_none() {
            break;
        }
    }
    Ok(())
}

fn command(link: &mut dyn ReportLink, packet: &Report, what: &'static str) -> Result<Report> {
    // Replies to 7C repeat the request, except for "unknown command". A late one to another request
    // says nothing about this one.
    let fits = |r: &Report| packet[1] != CMD_ANIMATION || r[2] == 1 || r[3] == packet[2];
    let reply = request(link, packet, fits)?.ok_or(AnimationError::Silent(what))?;
    match ReplyStatus::from_byte(reply[2]) {
        ReplyStatus::Ok => Ok(reply),
        _ => Err(AnimationError::Refused(what)),
    }
}

/// Waits for an event report.
fn wait_event(link: &mut dyn ReportLink, seconds: u32, fits: impl Fn(&Report) -> bool) -> Result<Option<Report>> {
    let mut quiet = 0;
    // A bound for other reports too, because it does not look at a clock
    for _ in 0..2000 {
        match link.read_report(Duration::from_millis(100))? {
            Some(r) if r[0] == EVENT_REPORT_ID && fits(&r) => return Ok(Some(r)),
            Some(_) => {}
            None => quiet += 1,
        }
        if quiet >= seconds * 10 {
            break;
        }
    }
    Ok(None)
}

/// A panel whose firmware can show uploaded animations
pub struct Animations<'a> {
    link: &'a mut dyn PanelLink,
    pub capabilities: Capabilities,
    /// The slot whose file was changed or erased last and `loads` from before, until it was
    /// shown: what the panel has in its memory is not that file.
    changed: Option<(Slot, u8)>,
}

impl<'a> Animations<'a> {
    /// Asks what the firmware can do. Stock firmware gives [`AnimationError::Stock`].
    pub fn connect(link: &'a mut dyn PanelLink) -> Result<Self> {
        let fits = |r: &Report| r[2] != 0 || r[3] == REQUEST_CAPABILITIES;
        let Some(r) = request(link, &packet_capabilities(), fits)? else {
            return Err(AnimationError::NoAnswer);
        };
        match ReplyStatus::from_byte(r[2]) {
            ReplyStatus::Ok => {}
            ReplyStatus::Unknown => return Err(AnimationError::Stock),
            _ => return Err(AnimationError::Refused("tell what is possible")),
        }
        let capabilities = Capabilities {
            version: r[4],
            width: u16_at(&r, 5),
            height: u16_at(&r, 7),
            max_file: u32_at(&r, 9),
            max_frame: u32_at(&r, 13),
            reason: Reason(r[17]),
        };
        let size = (u32::from(capabilities.width), u32::from(capabilities.height));
        if capabilities.version != VERSION || size != (PANEL_WIDTH, PANEL_HEIGHT) {
            return Err(AnimationError::Version(capabilities.version));
        }
        Ok(Self { link, capabilities, changed: None })
    }

    /// Nothing can be played if the memory did not pass its check.
    fn check_possible(&self) -> Result<()> {
        match self.capabilities.reason {
            Reason::NONE => Ok(()),
            reason => Err(AnimationError::NotPossible(reason)),
        }
    }

    pub fn state(&mut self) -> Result<State> {
        let r = request(self.link, &packet_state(), |r| r[2] != 0 || r[3] == REQUEST_STATE)?
            .ok_or(AnimationError::Silent("tell its state"))?;
        if r[2] != 0 {
            return Err(AnimationError::Refused("tell its state"));
        }
        Ok(State::parse(&r))
    }

    pub fn storage(&mut self) -> Result<Storage> {
        let scan = upload::step1_prep();
        command(self.link, &scan, "look at its files")?;
        wait_event(self.link, 2, |r| r[1] == EVENT_SCANNED)?;
        // Byte 3 tells whether the volume is there; replies to the command before have a 0.
        let r = request(self.link, &upload::step2_sync(), |r| r[3] == 1)?
            .ok_or(AnimationError::Silent("tell what is stored"))?;
        Ok(Storage {
            total_kb: u32_at(&r, 4),
            free_kb: u32_at(&r, 8),
            animations: u32_at(&r, 13),
            images: u32_at(&r, 18),
        })
    }

    fn file_operation(&mut self, operation: u8, what: &'static str) -> Result<()> {
        self.link.write_report(&packet_file(operation))?;
        let r = wait_event(self.link, 10, |r| r[1] == EVENT_FILE && r[3] == operation)?
            .ok_or(AnimationError::Silent(what))?;
        match r[2] {
            0 => Ok(()),
            code => Err(AnimationError::Storage { what, code }),
        }
    }

    /// Stores a file in a slot and replaces what is there. Nothing is sent if the panel could
    /// not show the file. After an error or if it is cancelled the incomplete file is deleted.
    pub fn upload(&mut self, slot: Slot, data: &[u8], step: OnStep) -> Result<FileInfo> {
        check_slot(slot.number)?;
        self.check_possible()?;
        let limits = self.capabilities.limits();
        let info = animation_file::check(data, &limits)?;
        if info.kind != slot.kind {
            return Err(FileError::Unknown.into());
        }
        let data = animation_file::pad(data, info.kind);
        let storage = self.storage()?;
        let free = storage.free_kb as usize * 1024;
        // How much an old file in the slot would make free is not known.
        if data.len() > free && !storage.is_filled(slot) {
            return Err(AnimationError::NoRoom { needed: data.len(), free });
        }
        if !step(Step::Uploading { done: 0, total: data.len() }) {
            return Err(AnimationError::Cancelled);
        }
        let loads = self.state()?.loads;
        command(self.link, &packet_select(slot), "select the slot")?;
        let sent = match self.file_operation(FILE_OPEN, "open") {
            Ok(()) => self.send(&data, step),
            // The panel says no: the file that was in the slot is still there.
            Err(e @ AnimationError::Storage { .. }) => return Err(e),
            // Perhaps it is open, and then the old file is gone.
            Err(e) => Err(e),
        };
        self.changed = Some((slot, loads));
        let closed = self.file_operation(FILE_CLOSE, "close");
        if let Err(e) = sent.and(closed) {
            // Best effort: the error that came first is the interesting one.
            let _ = self.file_operation(FILE_DELETE, "delete");
            return Err(e);
        }
        Ok(info)
    }

    fn send(&mut self, data: &[u8], step: OnStep) -> Result<()> {
        command(self.link, &upload::step5_size_header(data.len() as u32), "receive a file")?;
        let mut done = 0;
        for block in data.chunks(BULK_CHUNK_SIZE) {
            let transferred = self.link.write_bulk(block, Duration::from_secs(5))?;
            if transferred != block.len() {
                return Err(LcdError::BulkTransferFailed { transferred: done + transferred, expected: data.len() }.into());
            }
            let r = wait_event(self.link, 5, |r| r[1] == EVENT_WRITTEN)?
                .ok_or(AnimationError::Silent("write a part of the file"))?;
            if r[2] != 0 {
                return Err(AnimationError::Storage { what: "write", code: r[2] });
            }
            // A full volume is no error for the panel's file system: it writes less.
            if usize::from(u16_at(&r, 3)) != block.len() {
                return Err(AnimationError::Full);
            }
            done += block.len();
            if !step(Step::Uploading { done, total: data.len() }) {
                return Err(AnimationError::Cancelled);
            }
        }
        Ok(())
    }

    pub fn erase(&mut self, slot: Slot) -> Result<()> {
        check_slot(slot.number)?;
        let loads = self.state()?.loads;
        command(self.link, &packet_select(slot), "select the slot")?;
        let deleted = self.file_operation(FILE_DELETE, "delete");
        // Not if the panel says no: then the file is as it was.
        if !matches!(deleted, Err(AnimationError::Storage { .. })) {
            self.changed = Some((slot, loads));
        }
        deleted
    }

    /// Shows an uploaded animation full screen and waits until it plays.
    pub fn show(&mut self, slot: u8, step: OnStep) -> Result<State> {
        check_slot(slot)?;
        self.check_possible()?;
        let loads = self.state()?.loads;
        command(self.link, &packet_show(slot), "show the animation")?;
        self.wait_ready(Slot::avi(slot), loads, step)
    }

    /// Shows an uploaded file behind the hardware monitor, whose screen it switches to, and
    /// waits until it is there. If that fails, the choice from before is set again. Only a
    /// file that the panel has shown can be saved.
    pub fn set_background(
        &mut self,
        slot: Slot,
        (layout, theme): (HwLayout, u8),
        save: bool,
        step: OnStep,
    ) -> Result<State> {
        check_slot(slot.number)?;
        self.check_possible()?;
        let State { choice: Choice { background: before, .. }, loads, .. } = self.state()?;
        // Also the first command can have worked although its answer is missing.
        let shown = command(self.link, &packet_background(Some(slot), false), "use this background")
            .and_then(|_| command(self.link, &packet_hw_layout(layout, theme), "set the monitor's layout"))
            .and_then(|_| command(self.link, &packet_set_mode(DisplayMode::HardwareMonitor), "show the monitor"))
            .and_then(|_| self.wait_ready(slot, loads, step));
        if shown.is_err() {
            let _ = command(self.link, &packet_background(before, false), "use the background from before");
        } else if save {
            command(self.link, &packet_background(Some(slot), true), "save this background")?;
        }
        shown
    }

    /// Back to the built-in videos of the themes
    pub fn clear_background(&mut self, save: bool) -> Result<()> {
        command(self.link, &packet_background(None, save), "use its own background").map(|_| ())
    }

    /// Chooses the animations for the start and for standby. The panel uses them at the next
    /// change of the power state or start. To save them, each one is shown before.
    pub fn set_power(&mut self, running: Option<u8>, standby: Option<u8>, save: bool, step: OnStep) -> Result<()> {
        let mut slots: Vec<u8> = running.into_iter().chain(standby).collect();
        slots.dedup();
        for &slot in &slots {
            check_slot(slot)?;
        }
        if !slots.is_empty() {
            self.check_possible()?;
        }
        if save {
            for slot in slots {
                self.show(slot, step)?;
            }
        }
        command(self.link, &packet_power(running, standby, save), "use these animations").map(|_| ())
    }

    /// Follows the state until the file is ready or refused. `loads` is from before the command.
    fn wait_ready(&mut self, slot: Slot, loads: u8, step: OnStep) -> Result<State> {
        // The panel may have loaded an uploaded file by itself before the command.
        let changed = self.changed.filter(|(file, _)| *file == slot);
        let before = changed.map_or(loads, |(_, loads)| loads);
        let mut last = None;
        let mut same = 0;
        let mut busy = 0;
        let mut looks = 0;
        loop {
            let state = self.state()?;
            let began = state.loads != before;
            let settled = looks >= SETTLED;
            looks += 1;
            // Without a counter only the time tells.
            let current = state.slot == slot && (began || (state.loads == 0 && settled));
            // A file that is still in the panel's memory is not loaded again, unless it is new.
            let kept = state.slot == slot && settled && changed.is_none();
            if current || kept {
                match state.load {
                    LoadState::Ready => {
                        self.changed = self.changed.filter(|(file, _)| *file != slot);
                        return Ok(state);
                    }
                    // The panel tries again by itself when the storage is free.
                    LoadState::Failed if current && state.reason != Reason::STORAGE_BUSY => {
                        return Err(AnimationError::NotShown(slot, state.why()));
                    }
                    _ => {}
                }
            }
            let now = (state.slot, state.load, state.loaded, state.loads);
            same = if last == Some(now) { same + 1 } else { 0 };
            last = Some(now);
            busy += u32::from(state.load == LoadState::Failed && state.reason == Reason::STORAGE_BUSY);
            if same >= PATIENCE || busy >= PATIENCE {
                return Err(AnimationError::NotLoaded(slot));
            }
            let (done, total) = if current { (state.loaded, state.size) } else { (0, 0) };
            if !step(Step::Loading { done, total }) {
                return Err(AnimationError::Cancelled);
            }
            pause(self.link, POLL)?;
        }
    }
}

fn check_slot(slot: u8) -> Result<()> {
    if slot < CUSTOM_SLOT_COUNT { Ok(()) } else { Err(AnimationError::InvalidSlot(slot)) }
}


#[cfg(test)]
mod tests;
