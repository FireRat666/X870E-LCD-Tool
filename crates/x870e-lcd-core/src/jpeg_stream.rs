//! Messages of the JPEG frame stream, an extension of the custom panel firmware (protocol
//! version 1). The stock firmware answers all of them with "unknown command".
//!
//! Offsets count from the report ID, as in the byte strings of the firmware's documents.

use std::fmt;
use std::time::Duration;

use crate::device::LcdError;
use crate::protocol::{new_packet, PACKET_LEN, REPORT_ID};

pub type Report = [u8; PACKET_LEN];

pub const VERSION: u8 = 1;
pub const CMD_STREAM: u8 = 0x7e;
pub const CMD_TRANSFER: u8 = 0x7f;
const TRANSFER_JPEG: u8 = 0x04;
const EVENT_REPORT_ID: u8 = 0xee;
const EVENT_STREAM: u8 = 0x21;

/// Smallest frame the panel accepts, in bytes
pub const MIN_LENGTH: usize = 128;

/// HID reports in both directions
pub trait ReportLink: Send {
    fn write_report(&mut self, report: &Report) -> Result<(), LcdError>;
    /// The next input report. `None` if none came within `timeout`.
    fn read_report(&mut self, timeout: Duration) -> Result<Option<Report>, LcdError>;
}

/// Reports and bulk data
pub trait PanelLink: ReportLink {
    /// Returns the number of bytes the panel took before the timeout.
    fn write_bulk(&mut self, data: &[u8], timeout: Duration) -> Result<usize, LcdError>;
    /// Returns the number of bytes that came before the timeout.
    fn read_bulk(&mut self, data: &mut [u8], timeout: Duration) -> Result<usize, LcdError>;
}

fn u16_at(report: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([report[at], report[at + 1]])
}

fn u32_at(report: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([report[at], report[at + 1], report[at + 2], report[at + 3]])
}

/// First status byte of every reply
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyStatus {
    Ok,
    /// The firmware does not have this command.
    Unknown,
    Refused,
    Busy,
}

impl ReplyStatus {
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Ok,
            1 => Self::Unknown,
            3 => Self::Busy,
            _ => Self::Refused,
        }
    }
}

/// Why the panel refused, dropped or could not decode a frame
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reason(pub u8);

impl Reason {
    pub const NONE: Self = Self(0x00);
    pub const SCREEN: Self = Self(0x01);
    pub const LENGTH: Self = Self(0x02);
    pub const RECEIVING: Self = Self(0x06);
    pub const NO_BUFFER: Self = Self(0x07);
    pub const UPLOAD: Self = Self(0x08);
    pub const MEMORY: Self = Self(0x09);
    pub const REPLACED: Self = Self(0x10);
    pub const STALLED: Self = Self(0x12);
    pub const CANCELLED: Self = Self(0x13);
    pub const SCREEN_LEFT: Self = Self(0x14);
    pub const HEADER: Self = Self(0x20);
    pub const DECODE: Self = Self(0x21);
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self.0 {
            0x00 => "no reason given",
            0x01 => "the panel is not on its stream screen",
            0x02 => "the frame is too small or too large",
            0x03 => "unknown flags",
            0x04 => "bad rectangle",
            0x05 => "a whole frame is needed first",
            0x06 => "it is still receiving a frame",
            0x07 => "no buffer is free",
            0x08 => "a file upload is running",
            0x09 => "its external memory did not pass the check at start",
            0x10 => "replaced by a newer frame",
            0x11 => "an earlier frame was lost",
            0x12 => "the data stopped",
            0x13 => "cancelled",
            0x14 => "the screen changed",
            0x15 => "USB was reset",
            0x16 => "more data than announced",
            0x20 => "JPEG header not acceptable",
            0x21 => "decoding failed",
            other => return write!(f, "unknown reason {other:02x}"),
        };
        f.write_str(text)
    }
}

/// What the firmware's JPEG stream can do
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub version: u8,
    pub buffers: u8,
    /// Largest JPEG in bytes
    pub buffer_size: u32,
    pub width: u16,
    pub height: u16,
    pub align: u8,
    pub features: u8,
    /// Not [`Reason::NONE`]: the stream cannot work
    pub reason: Reason,
    /// Refresh rate of the display in mHz. 0: not measured yet
    pub refresh_mhz: u32,
}

pub fn packet_capabilities() -> Report {
    stream_request(0, 0)
}

/// Forgets the frame being received and those that wait.
pub fn packet_cancel() -> Report {
    stream_request(2, 0)
}

pub fn packet_reset_statistics() -> Report {
    stream_request(3, 0)
}

fn stream_request(request: u8, page: u8) -> Report {
    let mut packet = new_packet();
    packet[1] = CMD_STREAM;
    packet[2] = request;
    packet[3] = page;
    packet
}

/// Announces a whole frame of `length` bytes.
pub fn packet_announce(length: u32, seq: u16) -> Report {
    let mut packet = new_packet();
    packet[1] = CMD_TRANSFER;
    packet[2] = TRANSFER_JPEG;
    packet[3..7].copy_from_slice(&length.to_le_bytes());
    packet[7..9].copy_from_slice(&seq.to_le_bytes());
    packet
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnnounceReply {
    pub status: ReplyStatus,
    pub seq: u16,
    pub free: u8,
    pub reason: Reason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The display has begun to show a picture with this frame.
    Shown,
    Dropped,
    Error,
}

/// The end of an accepted frame
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameEvent {
    pub seq: u16,
    pub outcome: Outcome,
    pub free: u8,
    pub reason: Reason,
    /// Since the announcement
    pub time: Duration,
}

/// An input report that belongs to the stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    Announced(AnnounceReply),
    Event(FrameEvent),
}

impl Message {
    pub fn parse(report: &Report) -> Option<Self> {
        match (report[0], report[1]) {
            (REPORT_ID, CMD_TRANSFER) => Some(Self::Announced(AnnounceReply {
                status: ReplyStatus::from_byte(report[2]),
                seq: u16_at(report, 7),
                free: report[9],
                reason: Reason(report[10]),
            })),
            (EVENT_REPORT_ID, EVENT_STREAM) => Some(Self::Event(FrameEvent {
                seq: u16_at(report, 2),
                outcome: match report[4] {
                    0 => Outcome::Shown,
                    1 => Outcome::Dropped,
                    _ => Outcome::Error,
                },
                free: report[5],
                reason: Reason(report[6]),
                time: Duration::from_micros(u32_at(report, 8).into()),
            })),
            _ => None,
        }
    }
}

/// Reads and discards the reports that are already there.
pub fn drain_reports(link: &mut dyn ReportLink) -> Result<(), LcdError> {
    // A bound, because a streaming panel sends reports all the time
    for _ in 0..64 {
        if link.read_report(Duration::from_millis(2))?.is_none() {
            break;
        }
    }
    Ok(())
}

/// Sends a request and waits for the reply to its command, up to three times.
///
/// Stock keeps only one reply, so one can get lost. `None`: no answer at all.
pub fn request(
    link: &mut dyn ReportLink,
    packet: &Report,
    fits: impl Fn(&Report) -> bool,
) -> Result<Option<Report>, LcdError> {
    // Replies to 7E do not repeat the request. An old one must not be taken for the new.
    drain_reports(link)?;
    for _ in 0..3 {
        link.write_report(packet)?;
        // Counted in reports and time-outs, so that it needs no clock
        for _ in 0..64 {
            match link.read_report(Duration::from_millis(200))? {
                Some(r) if r[0] == REPORT_ID && r[1] == packet[1] && fits(&r) => return Ok(Some(r)),
                Some(_) => {}
                None => break,
            }
        }
    }
    Ok(None)
}

/// The answer to the question whether this firmware has the JPEG stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Yes(Capabilities),
    /// Stock or patched firmware, or a custom one built without the stream
    No,
    NoAnswer,
}

pub fn query_support(link: &mut dyn ReportLink) -> Result<Support, LcdError> {
    let Some(r) = request(link, &packet_capabilities(), |r| r[2] != 0 || r[3] != 0)? else {
        return Ok(Support::NoAnswer);
    };
    if ReplyStatus::from_byte(r[2]) != ReplyStatus::Ok {
        return Ok(Support::No);
    }
    Ok(Support::Yes(Capabilities {
        version: r[3],
        buffers: r[4],
        buffer_size: u32_at(&r, 5),
        width: u16_at(&r, 9),
        height: u16_at(&r, 11),
        align: r[13],
        features: r[14],
        reason: Reason(r[15]),
        refresh_mhz: u32_at(&r, 16),
    }))
}

pub const DIAGNOSTIC_PAGES: u8 = 6;

/// One page of diagnostics: 15 values, the unused ones 0
pub fn query_diagnostics(link: &mut dyn ReportLink, page: u8) -> Result<[u32; 15], LcdError> {
    let fits = |r: &Report| r[2] != 0 || r[3] == page;
    let Some(r) = request(link, &stream_request(1, page), fits)? else {
        return Err(LcdError::Panel(format!("no answer to the request for diagnostics page {page}")));
    };
    if r[2] != 0 {
        return Err(LcdError::Panel(format!("the firmware has no diagnostics page {page}")));
    }
    Ok(std::array::from_fn(|i| u32_at(&r, 4 + 4 * i)))
}

fn microseconds(us: u32) -> String {
    match us {
        0..=999 => format!("{us} us"),
        _ => format!("{:.1} ms", us as f64 / 1e3),
    }
}

fn megahertz(hz: u32) -> String {
    format!("{:.2} MHz", hz as f64 / 1e6)
}

/// The diagnostics pages as text
pub fn describe_diagnostics(pages: &[[u32; 15]; DIAGNOSTIC_PAGES as usize]) -> String {
    let [counters, times @ .., clocks, registers] = pages;
    let mut lines = vec!["Frames".to_string()];
    let mut line = |name: &str, value: String| lines.push(format!("  {name:<28}{value}"));
    let c = counters;
    for (name, value) in [
        ("received", c[0]),
        ("shown", c[1]),
        ("dropped", c[2]),
        ("refused", c[3]),
        ("errors", c[4]),
    ] {
        line(name, value.to_string());
    }
    line("data (counter wraps at 4 GB)", format!("{:.1} MB", c[5] as f64 / 1e6));
    line("JPEG decoder restarts", c[6].to_string());
    line("last bad JPEG header", if c[7] == 0 { "none".into() } else { format!("code {}", c[7]) });
    line("late swaps", format!("{} (each repeats a picture)", c[8]));
    line("forced swaps", format!("{}{}", c[9], if c[9] == 0 { "" } else { " (should be 0: these can tear)" }));
    line("lost events", c[10].to_string());

    lines.push(format!("\nTimes{:<25}{:>8}{:>12}{:>12}{:>12}", "", "count", "min", "average", "max"));
    let names = [
        ["receive", "decode", "convert"],
        ["draw", "wait for the display", "announcement to display"],
        ["queue", "refresh period", "restore"],
    ];
    for (names, page) in names.iter().zip(times) {
        for (name, t) in names.iter().zip(page.chunks(4)) {
            let [min, average, max] = [t[1], t[2], t[3]].map(microseconds);
            lines.push(format!("  {name:<28}{:>8}{min:>12}{average:>12}{max:>12}", t[0]));
        }
    }
    if times[0][0] > 0 && times[0][2] > 0 {
        // Only right as long as the byte counter has not wrapped
        let rate = c[5] as f64 / times[0][0] as f64 / times[0][2] as f64;
        lines.push(format!("  {:<28}{rate:.1} MB/s", "average transfer rate"));
    }

    lines.push("\nClocks".to_string());
    let mut line = |name: &str, value: String| lines.push(format!("  {name:<28}{value}"));
    let names = ["core", "AXI", "APB5 (display, JPEG)", "external RAM kernel", "external RAM", "pixel"];
    for (name, hz) in names.iter().zip(clocks) {
        line(name, megahertz(*hz));
    }
    line("USB", if clocks[6] == 0 { "high speed".into() } else { "FULL SPEED: too slow for a stream".into() });
    let refresh = clocks[7];
    line("refresh rate", if refresh == 0 { "not measured yet".into() } else { format!("{:.2} Hz", refresh as f64 / 1e3) });

    lines.push("\nRegisters".to_string());
    let names = [
        "XSPI1 CR", "XSPI1 DCR1", "XSPI1 DCR2", "XSPI1 DCR3", "XSPI1 CCR", "XSPI1 WCCR", "XSPI1 TCR",
        "RCC CCIPR1", "RCC PLL1DIVR1", "RCC PLL2DIVR1", "RCC PLL2DIVR2", "RCC PLLCKSELR", "LTDC LIPCR",
        "OTG_HS DSTS",
    ];
    for (name, value) in names.iter().zip(registers) {
        lines.push(format!("  {name:<28}{value:08x}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Gives fixed answers to each request.
    struct Script {
        answers: VecDeque<Option<Vec<u8>>>,
        waiting: Option<Vec<u8>>,
        requests: Vec<Report>,
    }

    impl Script {
        fn new(answers: impl IntoIterator<Item = Option<Vec<u8>>>) -> Self {
            Self { answers: answers.into_iter().collect(), waiting: None, requests: Vec::new() }
        }
    }

    impl ReportLink for Script {
        fn write_report(&mut self, report: &Report) -> Result<(), LcdError> {
            self.requests.push(*report);
            self.waiting = self.answers.pop_front().flatten();
            Ok(())
        }

        fn read_report(&mut self, _: Duration) -> Result<Option<Report>, LcdError> {
            Ok(self.waiting.take().map(|bytes| {
                let mut report = [0; PACKET_LEN];
                report[..bytes.len()].copy_from_slice(&bytes);
                report
            }))
        }
    }

    #[test]
    fn capabilities_are_read() {
        let mut answer = vec![0xec, 0x7e, 0, 1, 4, 0, 0, 8, 0, 0xd0, 2, 0, 5, 16, 3, 0];
        answer.extend(29_780u32.to_le_bytes());
        let mut link = Script::new([None, Some(answer)]);
        let Support::Yes(c) = query_support(&mut link).unwrap() else { panic!() };
        assert_eq!((c.version, c.buffers, c.buffer_size), (1, 4, 524_288));
        assert_eq!((c.width, c.height, c.align, c.features), (720, 1280, 16, 3));
        assert_eq!((c.reason, c.refresh_mhz), (Reason::NONE, 29_780));
        assert_eq!(link.requests.len(), 2, "asked again after a lost reply");
        assert_eq!(link.requests[0][..4], [0xec, 0x7e, 0, 0]);
    }

    #[test]
    fn stock_firmware_is_recognised() {
        let mut link = Script::new([Some(vec![0xec, 0x7e, 1])]);
        assert_eq!(query_support(&mut link).unwrap(), Support::No);
        assert_eq!(query_support(&mut Script::new([])).unwrap(), Support::NoAnswer);
    }

    #[test]
    fn frame_messages() {
        let packet = packet_announce(0x0001_2345, 0xfffe);
        assert_eq!(packet[..10], [0xec, 0x7f, 4, 0x45, 0x23, 1, 0, 0xfe, 0xff, 0]);
        assert!(packet[10..].iter().all(|b| *b == 0));

        let mut report = [0; PACKET_LEN];
        report[..11].copy_from_slice(&[0xec, 0x7f, 3, 0, 0, 0, 0, 0xfe, 0xff, 1, 7]);
        let expected = AnnounceReply { status: ReplyStatus::Busy, seq: 0xfffe, free: 1, reason: Reason::NO_BUFFER };
        assert_eq!(Message::parse(&report), Some(Message::Announced(expected)));

        report[..12].copy_from_slice(&[0xee, 0x21, 5, 1, 1, 4, 0x10, 0, 0x10, 0x27, 0, 0]);
        let expected = FrameEvent {
            seq: 0x105,
            outcome: Outcome::Dropped,
            free: 4,
            reason: Reason::REPLACED,
            time: Duration::from_millis(10),
        };
        assert_eq!(Message::parse(&report), Some(Message::Event(expected)));
        assert_eq!(Message::parse(&[0xec; PACKET_LEN]), None);
    }

    #[test]
    fn diagnostics_are_readable() {
        let mut pages = [[0; 15]; 6];
        pages[0][0] = 100;
        pages[0][5] = 20_000_000;
        pages[1][..8].copy_from_slice(&[100, 8_000, 10_000, 12_000, 100, 900, 9_500, 20_000]);
        pages[4][..8].copy_from_slice(&[600_000_000, 300_000_000, 0, 0, 0, 0, 0, 29_780]);
        let text = describe_diagnostics(&pages);
        for part in ["20.0 MB", "900 us", "9.5 ms", "20.0 MB/s", "600.00 MHz", "high speed", "29.78 Hz"] {
            assert!(text.contains(part), "{part} is not in\n{text}");
        }

        let mut answer = vec![0xec, 0x7e, 0, 4];
        answer.extend(600_000_000u32.to_le_bytes());
        let old = Some(vec![0xec, 0x7e, 0, 0]);
        let values = query_diagnostics(&mut Script::new([old, Some(answer)]), 4).unwrap();
        assert_eq!(values[..2], [600_000_000, 0]);
    }
}
