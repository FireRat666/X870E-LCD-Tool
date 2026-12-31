//! Animations: an AVI file with MJPEG frames (what the panel plays), a GIF, or a
//! directory of numbered images.

use std::path::{Path, PathBuf};
use std::time::Duration;

use image::{AnimationDecoder, RgbImage};

use crate::{decode_image, read_open, AssetError, Result};

const MAX_FRAMES: usize = 20_000;
/// All frames of a GIF are kept decoded, so their total size is limited.
const MAX_GIF_PIXELS: u64 = 96 * 1024 * 1024;
const MAX_FRAME_FILE: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Animation {
    /// Time of each frame, unless `ends` says otherwise.
    pub frame_time: Duration,
    /// When each frame ends, for a GIF: its frames can have different times.
    ends: Vec<Duration>,
    source: Source,
}

#[derive(Debug, Clone)]
enum Source {
    /// The file and the position of each JPEG in it.
    Mjpeg(Vec<u8>, Vec<std::ops::Range<usize>>),
    /// Each file with what it was when the animation was opened
    Files(Vec<(PathBuf, FileId)>),
    Decoded(Vec<RgbImage>),
}

/// Tells whether a path still leads to the same file. Its content can change.
pub(crate) type FileId = (u64, u64, Option<std::time::SystemTime>);

#[cfg(unix)]
pub(crate) fn file_id(meta: &std::fs::Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    // The numbers of a deleted file are used again, but not with its time of creation.
    (meta.dev(), meta.ino(), meta.created().ok())
}

#[cfg(not(unix))]
pub(crate) fn file_id(meta: &std::fs::Metadata) -> FileId {
    (0, 0, meta.created().ok())
}

/// Reads a frame, but not a file that has taken its place: a link could lead out of the pack.
fn read_frame(path: &Path, id: &FileId) -> Result<Vec<u8>> {
    let io = |source| AssetError::Io { path: path.to_path_buf(), source };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Without waiting, in case that it is a pipe now
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(io)?;
    let meta = file.metadata().map_err(io)?;
    if !meta.is_file() || file_id(&meta) != *id {
        return error(format!("{} was replaced since the animation was opened", path.display()));
    }
    read_open(file, path, MAX_FRAME_FILE)
}

fn error<T>(text: impl Into<String>) -> Result<T> {
    Err(AssetError::Animation(text.into()))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

impl Animation {
    /// Parses an AVI file with one MJPEG stream.
    pub fn from_avi(data: Vec<u8>) -> Result<Self> {
        if data.get(0..4) != Some(b"RIFF") || data.get(8..12) != Some(b"AVI ") {
            return error("not an AVI file");
        }
        let mut frames = Vec::new();
        let mut frame_time = 0;
        // Chunks: 4-byte name, length, contents padded to an even length. A LIST is a
        // chunk whose contents are a name and more chunks, so just step into it.
        let mut at = 12;
        while let (Some(name), Some(len)) = (data.get(at..at + 4), u32_at(&data, at + 4)) {
            let start = at + 8;
            if name == b"LIST" {
                at = start + 4;
                continue;
            }
            let Some(end) = start.checked_add(len as usize).filter(|&e| e <= data.len()) else {
                break; // cut-off file: keep the frames before the cut
            };
            if name == b"avih" {
                frame_time = u32_at(&data, start).unwrap_or(0);
            } else if matches!(&name[2..], b"dc" | b"db") && data[start..end].starts_with(&[0xFF, 0xD8]) {
                if frames.len() == MAX_FRAMES {
                    return error(format!("more than {MAX_FRAMES} frames"));
                }
                frames.push(start..end);
            }
            at = end + (len as usize & 1);
        }
        if frames.is_empty() {
            return error("no MJPEG frames in the AVI file");
        }
        Ok(Self { frame_time: frame_duration(frame_time), ends: Vec::new(), source: Source::Mjpeg(data, frames) })
    }

    pub fn from_gif(data: &[u8]) -> Result<Self> {
        let failed = |e: image::ImageError| AssetError::Animation(e.to_string());
        let mut decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(data)).map_err(failed)?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(4096);
        limits.max_image_height = Some(4096);
        image::ImageDecoder::set_limits(&mut decoder, limits).map_err(failed)?;
        let mut frames = Vec::new();
        let (mut ends, mut end, mut pixels) = (Vec::new(), Duration::ZERO, 0u64);
        for frame in decoder.into_frames() {
            let frame = frame.map_err(failed)?;
            let (n, d) = frame.delay().numer_denom_ms();
            end += frame_duration((u64::from(n) * 1000 / u64::from(d.max(1))).try_into().unwrap_or(u32::MAX));
            ends.push(end);
            let rgba = frame.into_buffer();
            pixels += u64::from(rgba.width()) * u64::from(rgba.height());
            if pixels > MAX_GIF_PIXELS || frames.len() == MAX_FRAMES {
                return error("the GIF is too long; use an AVI file or single frames");
            }
            frames.push(image::DynamicImage::ImageRgba8(rgba).to_rgb8());
        }
        if frames.is_empty() {
            return error("the GIF has no frames");
        }
        Ok(Self { frame_time: end / frames.len() as u32, ends, source: Source::Decoded(frames) })
    }

    /// Takes the PNG and JPEG files of a directory in the order of their names.
    pub fn from_dir(dir: &Path, fps: f32) -> Result<Self> {
        Self::from_listing(dir, dir, fps)
    }

    /// The same for a directory that is open: `listing` leads to the open one.
    pub(crate) fn from_listing(listing: &Path, dir: &Path, fps: f32) -> Result<Self> {
        if !(0.1..=240.0).contains(&fps) {
            return error(format!("{fps} frames per second"));
        }
        let io = |source| AssetError::Io { path: dir.to_path_buf(), source };
        let mut files = Vec::new();
        for entry in std::fs::read_dir(listing).map_err(io)? {
            let entry = entry.map_err(io)?;
            let path = dir.join(entry.file_name());
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            // metadata() does not follow links: a link could leave the pack.
            let meta = entry.metadata().map_err(io)?;
            if meta.is_file() && matches!(ext.as_str(), "png" | "jpg" | "jpeg") {
                files.push((path, file_id(&meta)));
            }
        }
        if files.is_empty() || files.len() > MAX_FRAMES {
            return error(format!("{} frames in {}", files.len(), dir.display()));
        }
        files.sort();
        Ok(Self { frame_time: Duration::from_secs_f32(1.0 / fps), ends: Vec::new(), source: Source::Files(files) })
    }

    pub fn len(&self) -> usize {
        match &self.source {
            Source::Mjpeg(_, frames) => frames.len(),
            Source::Files(files) => files.len(),
            Source::Decoded(frames) => frames.len(),
        }
    }

    /// Bytes that it keeps in memory
    pub fn memory(&self) -> u64 {
        match &self.source {
            Source::Mjpeg(data, _) => data.len() as u64,
            Source::Files(_) => 0,
            Source::Decoded(frames) => frames.iter().map(|f| f.len() as u64).sum(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The frame shown `elapsed` after the start; the animation repeats.
    pub fn index_at(&self, elapsed: Duration) -> usize {
        match self.ends.last() {
            Some(total) => {
                let at = elapsed.as_micros() % total.as_micros().max(1);
                self.ends.partition_point(|end| end.as_micros() <= at)
            }
            None => (elapsed.as_micros() / self.frame_time.as_micros().max(1)) as usize % self.len().max(1),
        }
    }

    /// Time from `elapsed` until the next frame is due.
    pub fn until_next(&self, elapsed: Duration) -> Duration {
        let (at, end) = match self.ends.last() {
            Some(total) => {
                let at = elapsed.as_micros() % total.as_micros().max(1);
                (at, self.ends[self.index_at(elapsed)].as_micros())
            }
            None => {
                let time = self.frame_time.as_micros().max(1);
                (elapsed.as_micros() % time, time)
            }
        };
        Duration::from_micros((end - at) as u64)
    }

    pub fn frame(&self, index: usize) -> Result<RgbImage> {
        match &self.source {
            Source::Mjpeg(data, frames) => match frames.get(index) {
                Some(range) => Ok(decode_image(&data[range.clone()])?.to_rgb8()),
                None => error("no such frame"),
            },
            Source::Files(files) => match files.get(index) {
                Some((path, id)) => Ok(decode_image(&read_frame(path, id)?)?.to_rgb8()),
                None => error("no such frame"),
            },
            Source::Decoded(frames) => match frames.get(index) {
                Some(frame) => Ok(frame.clone()),
                None => error("no such frame"),
            },
        }
    }
}

/// Microseconds per frame, with a sensible value for files that do not say.
fn frame_duration(us: u32) -> Duration {
    Duration::from_micros(if us == 0 { 40_000 } else { u64::from(us).clamp(4_000, 10_000_000) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = name.to_vec();
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        if data.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    /// A small AVI with one plain-coloured JPEG per entry of `levels`.
    fn avi(levels: &[u8]) -> Vec<u8> {
        let mut movi = b"movi".to_vec();
        for &level in levels {
            let mut jpeg = Vec::new();
            RgbImage::from_pixel(16, 16, image::Rgb([level; 3]))
                .write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
                .unwrap();
            movi.extend(chunk(b"00dc", &jpeg));
        }
        let mut body = b"AVI ".to_vec();
        let mut hdrl = b"hdrl".to_vec();
        hdrl.extend(chunk(b"avih", &50_000u32.to_le_bytes()));
        body.extend(chunk(b"LIST", &hdrl));
        body.extend(chunk(b"LIST", &movi));
        chunk(b"RIFF", &body)
    }

    #[test]
    fn avi_frames_and_timing() {
        let a = Animation::from_avi(avi(&[10, 200, 90])).unwrap();
        assert_eq!((a.len(), a.frame_time.as_millis()), (3, 50));
        assert_eq!(a.index_at(Duration::from_millis(170)), 0);
        assert!(a.frame(1).unwrap().get_pixel(8, 8)[0].abs_diff(200) < 4);
        assert!(a.frame(3).is_err());
    }

    #[test]
    fn gif_frames_keep_their_own_times() {
        let mut data = Vec::new();
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut data);
        for (level, ms) in [(0, 100), (120, 500), (250, 200)] {
            let picture = image::RgbaImage::from_pixel(4, 4, image::Rgba([level, level, level, 255]));
            let delay = image::Delay::from_numer_denom_ms(ms, 1);
            encoder.encode_frame(image::Frame::from_parts(picture, 0, 0, delay)).unwrap();
        }
        drop(encoder);
        let a = Animation::from_gif(&data).unwrap();
        let at = |ms| a.index_at(Duration::from_millis(ms));
        assert_eq!([0, 99, 100, 599, 600, 799, 800, 900].map(at), [0, 0, 1, 1, 2, 2, 0, 1]);
        let next = |ms| a.until_next(Duration::from_millis(ms)).as_millis();
        assert_eq!([0, 100, 599, 600, 850].map(next), [100, 500, 1, 200, 50]);
    }

    #[cfg(unix)]
    #[test]
    fn a_frame_that_was_replaced_is_not_read() {
        let base = std::env::temp_dir().join(format!("x870e-frames-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (dir, other) = (base.join("in"), base.join("out"));
        for (dir, level) in [(&dir, 10), (&other, 200)] {
            std::fs::create_dir_all(dir).unwrap();
            for name in ["0.png", "1.png"] {
                RgbImage::from_pixel(4, 4, image::Rgb([level; 3])).save(dir.join(name)).unwrap();
            }
        }
        let a = Animation::from_dir(&dir, 10.0).unwrap();
        // The same file with another content is fine.
        RgbImage::from_pixel(4, 4, image::Rgb([20; 3])).save(dir.join("0.png")).unwrap();
        assert_eq!(a.frame(0).unwrap().get_pixel(0, 0)[0], 20);
        std::fs::remove_file(dir.join("0.png")).unwrap();
        std::os::unix::fs::symlink(other.join("0.png"), dir.join("0.png")).unwrap();
        assert!(a.frame(0).is_err());
        assert_eq!(a.frame(1).unwrap().get_pixel(0, 0)[0], 10);
        // The whole directory
        std::fs::rename(&dir, base.join("before")).unwrap();
        std::os::unix::fs::symlink(&other, &dir).unwrap();
        assert!(a.frame(1).unwrap_err().to_string().contains("replaced"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn damaged_avi_never_panics() {
        let good = avi(&[10, 200]);
        for cut in 0..good.len() {
            if let Ok(a) = Animation::from_avi(good[..cut].to_vec()) {
                let _ = a.frame(0);
            }
        }
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] = 0xFF;
            if let Ok(a) = Animation::from_avi(bad) {
                let _ = a.frame(0);
            }
        }
    }
}
