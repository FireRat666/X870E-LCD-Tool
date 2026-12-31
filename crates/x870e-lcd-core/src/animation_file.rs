//! Checks files for the panel before they are uploaded.
//!
//! The custom firmware makes the same checks after it has loaded a file, but an upload takes
//! up to half a minute per megabyte. So this follows its rules step by step
//! (`custom/anim_core.c`, `custom/stream_jpeg.c`) and says in words what is wrong.

use std::io::Read;
use std::ops::Range;
use std::path::Path;
use std::time::Duration;

use thiserror::Error;

use crate::animation::{FileKind, Reason};
use crate::protocol::{BULK_CHUNK_SIZE, PANEL_HEIGHT, PANEL_WIDTH};

/// Smallest frame in bytes
pub const MIN_FRAME: usize = 128;
/// 60 frames per second (exactly 62.5) down to 1
const PERIOD_US: std::ops::RangeInclusive<u32> = 16_000..=1_000_000;

/// How much the panel takes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_file: usize,
    pub max_frame: usize,
}

impl Default for Limits {
    /// For a panel that was not asked: the limits of a firmware that can also stream, which
    /// has less room than one without.
    fn default() -> Self {
        Self { max_file: 13_074_432, max_frame: 2 * 1024 * 1024 }
    }
}

/// What is wrong with a file
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FileError {
    #[error("it is neither an AVI file nor a JPEG picture")]
    Unknown,
    #[error("it has {} and the panel takes at most {}", megabytes(*.size), megabytes(*.limit))]
    TooBig { size: usize, limit: usize },
    #[error("it is not an AVI file of the simple structure that the panel can read")]
    Structure,
    #[error("the end of the file is missing")]
    CutOff,
    #[error("it has sound, which the panel cannot take")]
    Sound,
    #[error("its frame rate is not between 1 and 60 per second")]
    Rate,
    #[error("it has {0} x {1} pixels instead of {w} x {h}", w = PANEL_WIDTH, h = PANEL_HEIGHT)]
    Size(u32, u32),
    #[error("it has no list of frames")]
    NoFrames,
    #[error("its index is missing or does not fit its frames")]
    Index { frame: u32 },
    #[error("there is something else than a picture where frame {frame} should be")]
    Chunk { frame: u32 },
    #[error("frame {frame} has {size} bytes; {min} to {max} are allowed", min = MIN_FRAME)]
    FrameLength { frame: u32, size: usize, max: usize },
    #[error("the video is not MJPEG")]
    NotMjpeg,
    #[error("frame {frame}: {problem}")]
    Frame { frame: u32, problem: JpegProblem },
    #[error("{0}")]
    Picture(JpegProblem),
}

impl FileError {
    /// What the firmware says about such a file: its reason and the detail
    pub fn as_reported(&self) -> (Reason, u32) {
        let detail = |frame: u32, code: u8| frame << 8 | u32::from(code);
        match self {
            Self::Unknown | Self::Structure => (Reason::STRUCTURE, 0),
            Self::TooBig { .. } => (Reason::TOO_BIG, 0),
            Self::CutOff => (Reason::CUT_OFF, 0),
            Self::Sound => (Reason::INDEX, 0),
            Self::Rate => (Reason::RATE, 0),
            Self::Size(..) => (Reason::SIZE, 0),
            Self::NoFrames => (Reason::NO_FRAMES, 0),
            Self::Index { frame } => (Reason::INDEX, detail(*frame, 0)),
            Self::Chunk { frame } | Self::FrameLength { frame, .. } => (Reason::CHUNK, detail(*frame, 0)),
            Self::NotMjpeg => (Reason::FRAME, JpegProblem::Start.code().into()),
            Self::Frame { frame, problem } => (Reason::FRAME, detail(*frame, problem.code())),
            Self::Picture(problem) => (Reason::FRAME, problem.code().into()),
        }
    }
}

/// Why the panel's decoder cannot take a JPEG
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum JpegProblem {
    #[error("not a JPEG picture")]
    Start,
    #[error("the JPEG's end is missing, or something follows it")]
    End,
    #[error("damaged JPEG headers")]
    Marker,
    #[error("a part of the JPEG's headers is cut off")]
    Segment,
    #[error("the JPEG is progressive or of another special kind; only baseline is possible")]
    Process,
    #[error("the picture has {0} x {1} pixels instead of {w} x {h}", w = PANEL_WIDTH, h = PANEL_HEIGHT)]
    Size(u32, u32),
    #[error("the JPEG is not a normal colour picture (three components)")]
    Components,
    #[error("the JPEG has an unusual colour resolution; only 4:2:0 is possible")]
    Sampling,
    #[error("the JPEG's quantisation tables cannot be used")]
    Quantisation,
    #[error("the JPEG's Huffman tables cannot be used")]
    Huffman,
    #[error("the JPEG has more than one scan or an unusual one")]
    Scan,
    #[error("the JPEG lacks a header or table")]
    Missing,
    #[error("the JPEG's colours are {0}; only 4:2:0 is possible")]
    Not420(&'static str),
}

impl JpegProblem {
    /// The number in the firmware's detail
    pub fn code(self) -> u8 {
        match self {
            Self::Start => 1,
            Self::End => 2,
            Self::Marker => 3,
            Self::Segment => 4,
            Self::Process => 5,
            Self::Size(..) => 6,
            Self::Components => 7,
            Self::Sampling => 8,
            Self::Quantisation => 9,
            Self::Huffman => 10,
            Self::Scan => 11,
            Self::Missing => 12,
            Self::Not420(_) => 0xff,
        }
    }

    /// The words for a number of the firmware
    pub fn describe(code: u8) -> String {
        let known = [
            Self::Start, Self::End, Self::Marker, Self::Segment, Self::Process, Self::Components,
            Self::Sampling, Self::Quantisation, Self::Huffman, Self::Scan, Self::Missing,
        ];
        match code {
            6 => "wrong size of the picture".to_string(),
            0xff => "the JPEG's colours are not 4:2:0".to_string(),
            _ => known
                .iter()
                .find(|p| p.code() == code)
                .map_or_else(|| format!("unknown JPEG problem {code}"), ToString::to_string),
        }
    }
}

pub fn megabytes(bytes: usize) -> String {
    format!("{:.2} MB", bytes as f64 / 1e6)
}

/// A file that the panel should be able to show
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileInfo {
    pub kind: FileKind,
    /// Bytes of the file
    pub size: usize,
    /// 1 for a picture
    pub frames: u32,
    /// Whole frames per second, to which the panel rounds. 0 for a picture
    pub fps: u32,
    pub largest_frame: usize,
}

impl FileInfo {
    /// How long the panel shows each frame
    pub fn frame_time(&self) -> Duration {
        Duration::from_secs(1) / self.fps.max(1)
    }

    pub fn duration(&self) -> Duration {
        if self.fps == 0 { Duration::ZERO } else { self.frame_time() * self.frames }
    }
}

impl std::fmt::Display for FileInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            FileKind::Jpeg => write!(f, "picture, {}", megabytes(self.size)),
            FileKind::Avi => write!(
                f,
                "animation, {}, {:.1} s, {} frames at {} per second",
                megabytes(self.size), self.duration().as_secs_f64(), self.frames, self.fps
            ),
        }
    }
}

/// Tells the kind of a file from its first bytes and checks all of it.
pub fn check(data: &[u8], limits: &Limits) -> Result<FileInfo, FileError> {
    if data.starts_with(b"RIFF") {
        check_avi(data, limits)
    } else if data.starts_with(&[0xff, 0xd8]) {
        check_picture(data, limits)
    } else {
        Err(FileError::Unknown)
    }
}

/// Reads and checks a file, but reads no more of it than what tells that it is too big.
pub fn read_and_check(path: &Path, limits: &Limits) -> std::io::Result<Result<(Vec<u8>, FileInfo), FileError>> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len() as usize;
    let mut data = Vec::new();
    file.take((limits.max_file as u64).saturating_add(1)).read_to_end(&mut data)?;
    let info = check(&data, limits);
    if data.len() > limits.max_file && info != Err(FileError::Unknown) {
        return Ok(Err(FileError::TooBig { size: size.max(data.len()), limit: limits.max_file }));
    }
    Ok(info.map(|info| (data, info)))
}

fn u32_at(data: &[u8], at: usize) -> usize {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize
}

fn is(data: &[u8], at: usize, name: &[u8; 4]) -> bool {
    data.get(at..at + 4) == Some(name)
}

/// Most zeros behind a picture that the panel ignores
const MAX_PADDING: usize = BULK_CHUNK_SIZE - 1;

/// `WithoutPadding` of the firmware: a picture without the zeros that fill up its last block,
/// as `set-image` stores it. With more zeros or anything else behind it, it stays as it is.
fn without_padding(jpeg: &[u8]) -> &[u8] {
    let zeros = jpeg.iter().rev().take(MAX_PADDING).take_while(|b| **b == 0).count();
    let picture = &jpeg[..jpeg.len() - zeros];
    if picture.ends_with(&[0xff, 0xd9]) { picture } else { jpeg }
}

/// A JPEG for the background of the monitor. Up to 4095 zeros may follow it.
pub fn check_picture(data: &[u8], limits: &Limits) -> Result<FileInfo, FileError> {
    let data = without_padding(data);
    let size = padded_picture_length(data.len());
    let limit = limits.max_frame.min(limits.max_file.saturating_sub(4096 + 32));
    if size > limit {
        return Err(FileError::TooBig { size: data.len(), limit });
    }
    check_jpeg(data).map_err(FileError::Picture)?;
    if data.len() < MIN_FRAME {
        return Err(FileError::FrameLength { frame: 0, size: data.len(), max: limits.max_frame });
    }
    Ok(FileInfo { kind: FileKind::Jpeg, size: data.len(), frames: 1, fps: 0, largest_frame: data.len() })
}

/// The steps of `AnimAvi_Begin` and `AnimAvi_Frame`
pub fn check_avi(data: &[u8], limits: &Limits) -> Result<FileInfo, FileError> {
    let stored = data.len().next_multiple_of(BULK_CHUNK_SIZE);
    if stored > limits.max_file {
        return Err(FileError::TooBig { size: data.len(), limit: limits.max_file });
    }
    if data.len() < 12 || !is(data, 0, b"RIFF") || !is(data, 8, b"AVI ") {
        return Err(FileError::Structure);
    }
    if u32_at(data, 4) > data.len() - 8 {
        return Err(FileError::CutOff);
    }
    let end = u32_at(data, 4) + 8;
    if end < 88 || !is(data, 12, b"LIST") || !is(data, 20, b"hdrl") || !is(data, 24, b"avih") {
        return Err(FileError::Structure);
    }
    let header = u32_at(data, 16);
    if header < 68 || header > end - 20 || header % 2 != 0 || u32_at(data, 28) < 40 {
        return Err(FileError::Structure);
    }
    // The firmware notices sound only by an index that does not fit.
    if has_sound(&data[20..20 + header]) {
        return Err(FileError::Sound);
    }
    let period = u32_at(data, 32) as u32;
    let frames = u32_at(data, 48);
    if !PERIOD_US.contains(&period) {
        return Err(FileError::Rate);
    }
    let (width, height) = (u32_at(data, 64) as u32, u32_at(data, 68) as u32);
    if (width, height) != (PANEL_WIDTH, PANEL_HEIGHT) {
        return Err(FileError::Size(width, height));
    }

    let mut at = 20 + header;
    let list_length = loop {
        if end - at < 12 {
            return Err(FileError::NoFrames);
        }
        let length = u32_at(data, at + 4);
        if length > end - at - 8 || length % 2 != 0 {
            return Err(FileError::NoFrames);
        }
        if is(data, at + 8, b"movi") {
            break length;
        }
        at += 8 + length;
    };
    if !is(data, at, b"LIST") || list_length < 4 {
        return Err(FileError::NoFrames);
    }
    let movi = at + 8;
    let index = at + 8 + list_length;
    if end - index < 8 || !is(data, index, b"idx1") {
        return Err(FileError::Index { frame: 0 });
    }
    let length = u32_at(data, index + 4);
    if length > end - index - 8 || length == 0 || length % 16 != 0 || length / 16 != frames {
        return Err(FileError::Index { frame: 0 });
    }

    let mut pos = movi + 4;
    let mut largest_frame = 0;
    for number in 0..frames {
        let frame = number as u32;
        let left = index - pos;
        if left < 8 || !is(data, pos, b"00dc") {
            return Err(FileError::Chunk { frame });
        }
        let size = u32_at(data, pos + 4);
        if size < MIN_FRAME || size > limits.max_frame {
            return Err(FileError::FrameLength { frame, size, max: limits.max_frame });
        }
        if size.next_multiple_of(2) > left - 8 {
            return Err(FileError::Chunk { frame });
        }
        let entry = index + 8 + 16 * number;
        if !is(data, entry, b"00dc") || u32_at(data, entry + 8) != pos - movi || u32_at(data, entry + 12) != size {
            return Err(FileError::Index { frame });
        }
        check_jpeg(&data[pos + 8..pos + 8 + size]).map_err(|problem| match problem {
            JpegProblem::Start if frame == 0 => FileError::NotMjpeg,
            _ => FileError::Frame { frame, problem },
        })?;
        largest_frame = largest_frame.max(size);
        pos += 8 + size.next_multiple_of(2);
    }
    if pos != index {
        return Err(FileError::Index { frame: frames as u32 });
    }
    Ok(FileInfo {
        kind: FileKind::Avi,
        size: data.len(),
        frames: frames as u32,
        fps: (1_000_000 + period / 2) / period,
        largest_frame,
    })
}

/// Whether a stream header in the list `hdrl` is one of sound
fn has_sound(list: &[u8]) -> bool {
    let mut at = 4;
    while at < list.len().saturating_sub(11) {
        // The header is in a list for each stream: step into that, and over everything else.
        if is(list, at, b"LIST") && is(list, at + 8, b"strl") {
            at += 12;
            continue;
        }
        if is(list, at, b"strh") && is(list, at + 8, b"auds") {
            return true;
        }
        at = u32_at(list, at + 4).checked_next_multiple_of(2).map_or(usize::MAX, |n| n.saturating_add(at + 8));
    }
    false
}

fn be16(data: &[u8], at: usize) -> usize {
    usize::from(data[at]) << 8 | usize::from(data[at + 1])
}

/// DC tables have at most 12 symbols, AC tables 162.
fn check_huffman(mut table: &[u8], tables: &mut u8) -> Option<()> {
    while !table.is_empty() {
        if table.len() < 17 || table[0] & 0xee != 0 {
            return None;
        }
        let (mut symbols, mut code) = (0, 0u32);
        for length in 1..=16 {
            let count = table[length];
            symbols += usize::from(count);
            code = (code + u32::from(count)) << 1;
            if code > 0x20000 >> (16 - length) {
                return None;
            }
        }
        let most = if table[0] & 0x10 != 0 { 162 } else { 12 };
        if symbols == 0 || symbols > most || table.len() < 17 + symbols {
            return None;
        }
        *tables |= 1 << ((table[0] >> 4) * 2 + (table[0] & 1));
        table = &table[17 + symbols..];
    }
    Some(())
}

fn check_quantisation(table: &[u8], tables: &mut u8) -> Option<()> {
    for table in table.chunks(65) {
        if table.len() < 65 || table[0] > 3 {
            return None;
        }
        *tables |= 1 << table[0];
    }
    Some(())
}

/// `StreamJpeg_Check` of the firmware, and that the colours are 4:2:0
pub fn check_jpeg(data: &[u8]) -> Result<(), JpegProblem> {
    use JpegProblem as P;

    if data.len() < 4 || !data.starts_with(&[0xff, 0xd8]) {
        return Err(P::Start);
    }
    if !data.ends_with(&[0xff, 0xd9]) {
        return Err(P::End);
    }
    let mut pos = 2;
    let (mut quant, mut huffman, mut quant_used) = (0u8, 0u8, 0u8);
    let mut frame: Option<([u8; 3], u8)> = None;
    loop {
        if data.len() - pos < 4 {
            return Err(P::Segment);
        }
        if data[pos] != 0xff {
            return Err(P::Marker);
        }
        let marker = data[pos + 1];
        if marker == 0xff {
            pos += 1;
            continue;
        }
        let length = be16(data, pos + 2);
        if length < 2 || length > data.len() - pos - 2 {
            return Err(P::Segment);
        }
        let body = &data[pos + 4..pos + 2 + length];
        match marker {
            0xc4 => check_huffman(body, &mut huffman).ok_or(P::Huffman)?,
            0xdb => check_quantisation(body, &mut quant).ok_or(P::Quantisation)?,
            0xc0 => {
                if frame.is_some() || body.len() < 6 || body[0] != 8 {
                    return Err(P::Process);
                }
                let (height, width) = (be16(body, 1) as u32, be16(body, 3) as u32);
                if (width, height) != (PANEL_WIDTH, PANEL_HEIGHT) {
                    return Err(P::Size(width, height));
                }
                if body[5] != 3 || body.len() != 15 {
                    return Err(P::Components);
                }
                let id = [body[6], body[9], body[12]];
                for table in [body[8], body[11], body[14]] {
                    if table > 3 {
                        return Err(P::Quantisation);
                    }
                    quant_used |= 1 << table;
                }
                if id[0] == id[1] || id[0] == id[2] || id[1] == id[2] {
                    return Err(P::Components);
                }
                if body[10] != 0x11 || body[13] != 0x11 || !matches!(body[7], 0x22 | 0x21 | 0x11) {
                    return Err(P::Sampling);
                }
                frame = Some((id, body[7]));
            }
            0xda => {
                let Some((id, sampling)) = frame else { return Err(P::Missing) };
                if body.len() != 10 || body[0] != 3 || body[7..] != [0, 63, 0] {
                    return Err(P::Scan);
                }
                let mut used = 0;
                for (i, id) in id.into_iter().enumerate() {
                    let table = body[2 + 2 * i];
                    if body[1 + 2 * i] != id || table & 0xee != 0 {
                        return Err(P::Scan);
                    }
                    used |= 1 << (table >> 4) | 4 << (table & 1);
                }
                if used & !huffman != 0 || quant_used & !quant != 0 {
                    return Err(P::Missing);
                }
                return match sampling {
                    0x22 => Ok(()),
                    0x21 => Err(P::Not420("4:2:2")),
                    _ => Err(P::Not420("4:4:4")),
                };
            }
            0xdd if body.len() != 2 => return Err(P::Segment),
            0xdd | 0xe0..=0xef | 0xfe => {}
            0xc1..=0xcf => return Err(P::Process),
            _ => return Err(P::Marker),
        }
        pos += 2 + length;
    }
}

/// The file as it is sent: whole blocks.
///
/// The panel stores what it gets, also what fills up the last block. That does no harm behind
/// an AVI, whose header has its length. Behind a JPEG the first builds of the custom firmware
/// refuse zeros, so a picture gets a comment of the right length in its headers instead.
pub fn pad(data: &[u8], kind: FileKind) -> Vec<u8> {
    let data = if kind == FileKind::Jpeg { without_padding(data) } else { data };
    let mut padded = data.to_vec();
    match kind {
        FileKind::Avi => padded.resize(data.len().next_multiple_of(BULK_CHUNK_SIZE), 0),
        FileKind::Jpeg => {
            let missing = padded_picture_length(data.len()) - data.len();
            if missing > 0 {
                let mut comment = vec![0; missing];
                comment[..2].copy_from_slice(&[0xff, 0xfe]);
                comment[2..4].copy_from_slice(&(missing as u16 - 2).to_be_bytes());
                let at = comment_place(data);
                padded.splice(at..at, comment);
            }
        }
    }
    padded
}

/// A comment has at least 4 bytes.
fn padded_picture_length(length: usize) -> usize {
    let padded = length.next_multiple_of(BULK_CHUNK_SIZE);
    if matches!(padded - length, 1..=3) { padded + BULK_CHUNK_SIZE } else { padded }
}

/// Behind the JFIF header, which some readers want to be the first
fn comment_place(jpeg: &[u8]) -> usize {
    match jpeg {
        [0xff, 0xd8, 0xff, 0xe0, high, low, ..] => 4 + (usize::from(*high) << 8 | usize::from(*low)),
        _ => 2,
    }
}

/// Where the pictures of an AVI that passed [`check_avi`] are
pub fn frame_ranges(data: &[u8]) -> Vec<Range<usize>> {
    let mut at = 12;
    while !is(data, at + 8, b"movi") {
        at += 8 + u32_at(data, at + 4);
    }
    let end = at + 8 + u32_at(data, at + 4);
    let mut pos = at + 12;
    let mut frames = Vec::new();
    while pos < end {
        let size = u32_at(data, pos + 4);
        frames.push(pos + 8..pos + 8 + size);
        pos += 8 + size.next_multiple_of(2);
    }
    frames
}

/// Builds an AVI of the structure that the panel reads, for the demo mode and tests.
pub fn build_avi(frames: &[Vec<u8>], period_us: u32) -> Vec<u8> {
    fn chunk(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = name.to_vec();
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        out.resize(out.len().next_multiple_of(2), 0);
        out
    }
    let mut avih = [0u32; 14];
    avih[0] = period_us;
    (avih[4], avih[6]) = (frames.len() as u32, 1);
    (avih[8], avih[9]) = (PANEL_WIDTH, PANEL_HEIGHT);
    let avih: Vec<u8> = avih.iter().flat_map(|v| v.to_le_bytes()).collect();
    let (mut movi, mut index) = (b"movi".to_vec(), Vec::new());
    for frame in frames {
        index.extend(b"00dc");
        for value in [0x10, movi.len() as u32, frame.len() as u32] {
            index.extend(value.to_le_bytes());
        }
        movi.extend(chunk(b"00dc", frame));
    }
    let mut body = b"AVI ".to_vec();
    body.extend(chunk(b"LIST", &[b"hdrl".to_vec(), chunk(b"avih", &avih)].concat()));
    body.extend(chunk(b"LIST", &movi));
    body.extend(chunk(b"idx1", &index));
    chunk(b"RIFF", &body)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    pub fn jpeg(level: u8) -> Vec<u8> {
        let image = RgbImage::from_fn(PANEL_WIDTH, PANEL_HEIGHT, |x, y| Rgb([level, x as u8, y as u8]));
        crate::encode_to_jpeg(&image, 60).unwrap()
    }

    pub fn avi() -> Vec<u8> {
        build_avi(&[jpeg(0), jpeg(90), jpeg(200)], 41_667)
    }

    fn fails(data: &[u8]) -> FileError {
        check(data, &Limits::default()).unwrap_err()
    }

    #[test]
    fn good_files_pass() {
        let info = check(&avi(), &Limits::default()).unwrap();
        assert_eq!((info.kind, info.frames, info.fps), (FileKind::Avi, 3, 24));
        assert_eq!(info.duration().as_millis(), 124); // 3 times 41.67, rounded down
        assert_eq!(frame_ranges(&avi()).len(), 3);
        let info = check(&jpeg(1), &Limits::default()).unwrap();
        assert_eq!((info.kind, info.duration()), (FileKind::Jpeg, Duration::ZERO));
    }

    #[test]
    fn errors_say_what_is_wrong() {
        let good = avi();
        let changed = |at: usize, value: u32| {
            let mut data = good.clone();
            data[at..at + 4].copy_from_slice(&value.to_le_bytes());
            data
        };
        assert_eq!(fails(b"\x89PNG and more"), FileError::Unknown);
        assert_eq!(fails(&good[..good.len() - 1]), FileError::CutOff);
        assert_eq!(fails(&changed(32, 10_000)), FileError::Rate);
        assert_eq!(fails(&changed(64, 1280)).to_string(), "it has 1280 x 1280 pixels instead of 720 x 1280");
        assert_eq!(fails(&changed(48, 4)), FileError::Index { frame: 0 });
        let first = frame_ranges(&good)[0].clone();
        assert_eq!(fails(&changed(first.start, 0)), FileError::NotMjpeg);
        assert_eq!(fails(&changed(first.start - 4, 100)).as_reported(), (Reason::CHUNK, 0));
        let second = frame_ranges(&good)[1].clone();
        let cut = changed(second.end - 4, 0);
        assert_eq!(fails(&cut).as_reported(), (Reason::FRAME, 0x102));
        assert_eq!(fails(&cut).to_string(), "frame 1: the JPEG's end is missing, or something follows it");
        let limits = Limits { max_file: 4096, ..Limits::default() };
        assert!(matches!(check(&good, &limits), Err(FileError::TooBig { limit: 4096, .. })));
    }

    #[test]
    fn sound_is_named() {
        let chunk = |name: &[u8], body: &[u8]| [name, &(body.len() as u32).to_le_bytes(), body].concat();
        // Puts this into the list of headers
        let with = |header: &[u8]| {
            let mut data = avi();
            data.splice(88..88, header.iter().copied());
            for at in [4, 16] {
                let length = (u32_at(&data, at) + header.len()) as u32;
                data[at..at + 4].copy_from_slice(&length.to_le_bytes());
            }
            data
        };
        let sound = chunk(b"strh", b"auds\0\0\0\0");
        let stream = chunk(b"LIST", &[b"strl", &sound[..]].concat());
        for header in [&sound, &stream, &[chunk(b"JUNK", &[0; 6]), stream.clone()].concat()] {
            assert_eq!(fails(&with(header)), FileError::Sound);
        }
        // The same bytes inside of another chunk are no header.
        assert!(check(&with(&chunk(b"JUNK", &sound)), &Limits::default()).is_ok());
        assert!(check(&with(&chunk(b"JUNK", &stream)), &Limits::default()).is_ok());
    }

    #[test]
    fn jpeg_kinds_are_named() {
        let good = jpeg(3);
        let sof = good.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
        let changed = |at: usize, value: u8| {
            let mut data = good.clone();
            data[sof + at] = value;
            check_jpeg(&data).unwrap_err()
        };
        assert_eq!(changed(1, 0xc2), JpegProblem::Process);
        assert_eq!(changed(11, 0x21), JpegProblem::Not420("4:2:2"));
        assert_eq!(changed(11, 0x11), JpegProblem::Not420("4:4:4"));
        assert_eq!(changed(6, 1), JpegProblem::Size(720, 1281));
        assert_eq!(changed(9, 1), JpegProblem::Components);
        for problem in [JpegProblem::End, JpegProblem::Not420("x"), JpegProblem::Size(0, 0)] {
            assert!(!JpegProblem::describe(problem.code()).contains("unknown"));
        }
    }

    #[test]
    fn padded_files_are_whole_blocks_and_still_pass() {
        let good = jpeg(3);
        for extra in 0..9 {
            // Another length each time, by fill bytes in front of the first marker
            let mut picture = good.clone();
            picture.splice(2..2, vec![0xff; (4096 - good.len() % 4096 + 4096 - extra) % 4096]);
            let padded = pad(&picture, FileKind::Jpeg);
            assert_eq!(padded.len() % BULK_CHUNK_SIZE, 0);
            assert_eq!(check_jpeg(&padded), Ok(()), "{extra}");
            assert!(image::load_from_memory(&padded).is_ok());
        }
        let padded = pad(&avi(), FileKind::Avi);
        assert_eq!(padded.len() % BULK_CHUNK_SIZE, 0);
        assert_eq!(check(&padded, &Limits::default()).unwrap().frames, 3);
    }

    #[test]
    fn zeros_behind_a_picture_are_ignored() {
        let limits = Limits::default();
        let good = jpeg(3);
        let with = |zeros: usize| [&good[..], &vec![0; zeros]].concat();
        for zeros in [0, 1, 2, 4094, 4095] {
            assert_eq!(check(&with(zeros), &limits), check(&good, &limits), "{zeros}");
            assert_eq!(pad(&with(zeros), FileKind::Jpeg), pad(&good, FileKind::Jpeg));
        }
        let end = Err(FileError::Picture(JpegProblem::End));
        assert_eq!(check(&with(4096), &limits), end);
        let mut other = with(100);
        other[good.len() + 50] = 1;
        assert_eq!(check(&other, &limits), end);
        assert!(check(&[0; 5000], &limits).is_err() && without_padding(&[]).is_empty());
        // Only behind a whole picture, not behind a frame of a video
        assert_eq!(fails(&build_avi(&[with(1)], 66_667)), FileError::Frame { frame: 0, problem: JpegProblem::End });
    }

    #[test]
    fn damaged_files_never_panic() {
        let mut data = avi();
        for cut in (0..600).chain(data.len() - 60..data.len()) {
            let _ = check(&data[..cut], &Limits::default());
        }
        for at in (0..700).chain(data.len() - 60..data.len()) {
            let before = std::mem::replace(&mut data[at], 0xff);
            let _ = check(&data, &Limits::default());
            data[at] = before;
        }
    }
}
