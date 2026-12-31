//! Makes animations for the panel out of any video, with the ffmpeg that the user has installed.

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use thiserror::Error;

use crate::animation_file::{check, megabytes, FileError, FileInfo, Limits};
use crate::image::{encode_to_jpeg, process_image, FitMode};

/// The panel shows at most 29 pictures per second.
const MAX_FPS: u32 = 30;
/// Below this rate a movement is no longer smooth, so the quality is reduced first.
const MIN_AUTO_FPS: u32 = 15;
/// ffmpeg's scale: 2 is the best, 31 the smallest.
const BEST_QUALITY: u32 = 4;
const FAIR_QUALITY: u32 = 11;
const WORST_QUALITY: u32 = 24;
const MAX_ATTEMPTS: u32 = 7;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub fit: FitMode,
    /// `None`: that of the video, or less if the file gets too large
    pub fps: Option<u32>,
    /// 2 (best) to 31. `None`: the best that fits
    pub quality: Option<u32>,
    /// Where to begin in the video
    pub start: Duration,
    /// How much of it. `None`: to its end
    pub length: Option<Duration>,
    pub limits: Limits,
    /// Replaces an output that exists. Otherwise it is kept, also when it appears during the conversion.
    pub overwrite: bool,
}

#[derive(Debug, Error)]
pub enum ConvertError {
    #[error("{0} is not installed, or not found in PATH. It converts the video: install the package \"ffmpeg\" of \
             your distribution")]
    NoFfmpeg(&'static str),
    #[error("ffmpeg cannot convert this file: {0}")]
    Ffmpeg(String),
    #[error("The file has no video of a known length. Give the length to take")]
    NoLength,
    #[error("The video does not fit into {limit} even with {fps} frames per second and low quality. About {} \
             seconds would fit", .seconds.floor())]
    TooLong { limit: String, fps: u32, seconds: f64 },
    #[error("The result cannot be used: {0}")]
    Result(#[from] FileError),
    #[error("The picture cannot be used: {0}")]
    Picture(String),
    #[error("{0} exists and was not replaced")]
    Exists(PathBuf),
    #[error("{0}: {1}")]
    Io(PathBuf, std::io::Error),
    #[error("Cancelled")]
    Cancelled,
}

/// Frame rate and quality of an attempt
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt {
    pub number: u32,
    pub fps: u32,
    pub quality: u32,
    pub percent: u32,
}

impl std::fmt::Display for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Converting, attempt {}: {} frames per second, quality {} ({} %)",
            self.number, self.fps, self.quality, self.percent
        )
    }
}

/// Gets the progress. False cancels.
pub type OnProgress<'a> = &'a mut dyn FnMut(Attempt) -> bool;

/// Converts a video, and writes `output` only when the result has passed the panel's checks.
pub fn convert_video(input: &Path, output: &Path, options: &Options, progress: OnProgress) -> Result<FileInfo, ConvertError> {
    let video = probe(input)?;
    let left = video.length.map(|l| l.saturating_sub(options.start));
    let length = match (left, options.length) {
        (Some(left), Some(wanted)) => left.min(wanted),
        (left, wanted) => left.or(wanted).ok_or(ConvertError::NoLength)?,
    };
    if length.is_zero() {
        return Err(ConvertError::Ffmpeg("it ends before the chosen start".into()));
    }
    let part = Part::next_to(output)?;
    let mut plan = Plan::new(options, video.fps);
    for number in 1..=MAX_ATTEMPTS {
        let attempt = Attempt { number, fps: plan.fps, quality: plan.quality, percent: 0 };
        // Limited blocks: what is sent is a little longer than the file.
        let limit = options.limits.max_file / 4096 * 4096;
        match encode(input, &part.0, options, attempt, length, limit, progress)? {
            Encoded::Done => {
                let data = fs::read(&part.0).map_err(|e| ConvertError::Io(part.0.clone(), e))?;
                let info = check(&data, &options.limits)?;
                part.publish(output, options.overwrite)?;
                return Ok(info);
            }
            Encoded::TooLarge { estimate } => {
                let over = estimate / limit as f64;
                if !plan.reduce(over) {
                    let seconds = length.as_secs_f64() / over;
                    return Err(ConvertError::TooLong { limit: megabytes(limit), fps: plan.fps, seconds });
                }
            }
        }
    }
    let seconds = length.as_secs_f64() / 2.0;
    Err(ConvertError::TooLong { limit: megabytes(options.limits.max_file), fps: plan.fps, seconds })
}

/// Turns any picture into a JPEG for the background, without ffmpeg.
/// Uses only `fit`, `limits` and `overwrite` of the options.
pub fn convert_picture(input: &Path, output: &Path, options: &Options) -> Result<FileInfo, ConvertError> {
    let picture = image::open(input).map_err(|e| ConvertError::Picture(e.to_string()))?;
    let data = encode_to_jpeg(&process_image(&picture, options.fit), 92).map_err(|e| ConvertError::Picture(e.to_string()))?;
    let info = check(&data, &options.limits)?;
    let part = Part::next_to(output)?;
    fs::write(&part.0, data).map_err(|e| ConvertError::Io(part.0.clone(), e))?;
    part.publish(output, options.overwrite)?;
    Ok(info)
}

/// The unfinished file, which is deleted in any case
struct Part(PathBuf);

impl Part {
    /// Creates the file. One that exists already is never used, as it is not ours to delete.
    fn next_to(output: &Path) -> Result<Self, ConvertError> {
        let mut number = 0;
        loop {
            let mut name = output.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".{}-{number}.part", std::process::id()));
            let path = output.with_file_name(name);
            match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Self(path)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists && number < 1000 => number += 1,
                Err(e) => return Err(ConvertError::Io(path, e)),
            }
        }
    }

    /// Gives the finished file its name. An output that exists is only replaced with `overwrite`.
    fn publish(&self, output: &Path, overwrite: bool) -> Result<(), ConvertError> {
        let failed = |e: std::io::Error| match e.kind() {
            ErrorKind::AlreadyExists => ConvertError::Exists(output.into()),
            _ => ConvertError::Io(output.into(), e),
        };
        if overwrite {
            return fs::rename(&self.0, output).map_err(failed);
        }
        // Unlike a rename, a link never replaces a file.
        match fs::hard_link(&self.0, output) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => self.publish_without_link(output).map_err(failed),
            linked => linked.map_err(failed),
        }
    }

    /// For file systems without hard links, such as FAT: takes the name with an empty file first.
    fn publish_without_link(&self, output: &Path) -> std::io::Result<()> {
        fs::OpenOptions::new().write(true).create_new(true).open(output)?;
        fs::rename(&self.0, output).inspect_err(|_| {
            let _ = fs::remove_file(output);
        })
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Chooses the next frame rate and quality when a file got too large.
struct Plan {
    fps: u32,
    quality: u32,
    fps_fixed: bool,
    quality_fixed: bool,
}

impl Plan {
    fn new(options: &Options, video_fps: f64) -> Self {
        Self {
            fps: options.fps.unwrap_or((video_fps.round() as u32).clamp(1, MAX_FPS)).clamp(1, 60),
            quality: options.quality.unwrap_or(BEST_QUALITY).clamp(2, 31),
            fps_fixed: options.fps.is_some(),
            quality_fixed: options.quality.is_some(),
        }
    }

    /// `over`: how many times too large it was. False if nothing is left to reduce.
    fn reduce(&mut self, over: f64) -> bool {
        // The size falls a little slower than the quality number grows.
        let wanted = |over: f64, quality: u32| ((f64::from(quality) * over.powf(1.3)).ceil() as u32).max(quality + 1);
        let quality = wanted(over, self.quality);
        if !self.quality_fixed && quality <= FAIR_QUALITY {
            self.quality = quality;
            return true;
        }
        if !self.fps_fixed && self.fps > MIN_AUTO_FPS {
            let over = over * f64::from(MIN_AUTO_FPS) / f64::from(self.fps);
            self.fps = MIN_AUTO_FPS;
            if !self.quality_fixed && over > 1.0 {
                self.quality = wanted(over, self.quality).min(WORST_QUALITY);
            }
            return true;
        }
        if !self.quality_fixed && self.quality < WORST_QUALITY {
            self.quality = quality.min(WORST_QUALITY);
            return true;
        }
        false
    }
}

struct Video {
    fps: f64,
    length: Option<Duration>,
}

fn start(program: &'static str, command: &mut Command) -> Result<Child, ConvertError> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| match e.kind() {
        ErrorKind::NotFound => ConvertError::NoFfmpeg(program),
        _ => ConvertError::Io(program.into(), e),
    })
}

/// A path that cannot be taken for an option or a protocol of ffmpeg
fn file_argument(path: &Path) -> OsString {
    let mut argument = OsString::from("file:");
    argument.push(path);
    argument
}

fn probe(input: &Path) -> Result<Video, ConvertError> {
    let child = start(
        "ffprobe",
        Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
            .args(["stream=avg_frame_rate:format=duration", "-of", "default=nw=1", "-i"])
            .arg(file_argument(input)),
    )?;
    let output = child.wait_with_output().map_err(|e| ConvertError::Io("ffprobe".into(), e))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
    let Some(rate) = value("avg_frame_rate") else {
        let error = last_line(&output.stderr);
        return Err(ConvertError::Ffmpeg(if error.is_empty() { "it has no video".into() } else { error }));
    };
    let fps = rate
        .split_once('/')
        .and_then(|(n, d)| Some(n.parse::<f64>().ok()? / d.parse::<f64>().ok()?))
        .filter(|f| f.is_finite() && *f > 0.0);
    Ok(Video {
        fps: fps.unwrap_or(24.0),
        length: value("duration").and_then(|d| Duration::try_from_secs_f64(d.parse().ok()?).ok()),
    })
}

fn last_line(text: &[u8]) -> String {
    String::from_utf8_lossy(text).lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default().trim().to_string()
}

fn filter(fit: FitMode, fps: u32) -> String {
    let scale = match fit {
        FitMode::Cover => "scale=720:1280:force_original_aspect_ratio=increase:out_range=full,crop=720:1280",
        FitMode::Fit => {
            "scale=720:1280:force_original_aspect_ratio=decrease:out_range=full,pad=720:1280:(ow-iw)/2:(oh-ih)/2:black"
        }
        FitMode::Stretch => "scale=720:1280:out_range=full",
    };
    format!("fps={fps},{scale},setsar=1,format=yuvj420p")
}

/// The arguments of ffmpeg, one by one: no shell sees them.
fn arguments(input: &Path, output: &Path, options: &Options, fps: u32, quality: u32, length: Duration) -> Vec<OsString> {
    let seconds = |d: Duration| format!("{:.3}", d.as_secs_f64());
    let mut args: Vec<OsString> = ["-nostdin", "-y", "-v", "error", "-progress", "pipe:1"].map(Into::into).into();
    if !options.start.is_zero() {
        args.extend(["-ss".into(), seconds(options.start).into()]);
    }
    args.extend(["-i".into(), file_argument(input)]);
    args.extend(["-t".into(), seconds(length).into()]);
    args.extend(["-map", "0:v:0", "-an", "-sn", "-dn", "-map_metadata", "-1"].map(Into::into));
    args.extend(["-vf".into(), filter(options.fit, fps).into()]);
    args.extend(["-c:v", "mjpeg", "-pix_fmt", "yuvj420p", "-q:v"].map(Into::into));
    args.extend([quality.to_string().into(), "-f".into(), "avi".into(), file_argument(output)]);
    args
}

enum Encoded {
    Done,
    /// The size that the whole file would have had, in bytes
    TooLarge { estimate: f64 },
}

/// Ends ffmpeg with this program's job, also after an error.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn encode(
    input: &Path,
    output: &Path,
    options: &Options,
    mut attempt: Attempt,
    length: Duration,
    limit: usize,
    progress: OnProgress,
) -> Result<Encoded, ConvertError> {
    if !progress(attempt) {
        return Err(ConvertError::Cancelled);
    }
    let args = arguments(input, output, options, attempt.fps, attempt.quality, length);
    let mut child = Running(start("ffmpeg", Command::new("ffmpeg").args(args))?);
    // Read on its own, so that many messages cannot block ffmpeg
    let mut errors = child.0.stderr.take().expect("it is a pipe");
    let errors = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = errors.read_to_end(&mut text);
        text
    });
    let total = length.as_secs_f64() * f64::from(attempt.fps);
    let (mut frames, mut size) = (0.0, 0.0);
    let lines = BufReader::new(child.0.stdout.take().expect("it is a pipe")).lines();
    for line in lines.map_while(Result::ok) {
        match line.split_once('=').map(|(key, value)| (key, value.trim())) {
            Some(("frame", value)) => frames = value.parse().unwrap_or(frames),
            Some(("total_size", value)) => size = value.parse().unwrap_or(size),
            // The last line of each report
            Some(("progress", _)) => {
                let done = (frames / total.max(1.0)).clamp(0.0, 1.0);
                attempt.percent = (done * 100.0) as u32;
                if !progress(attempt) {
                    return Err(ConvertError::Cancelled);
                }
                if size > limit as f64 {
                    return Ok(Encoded::TooLarge { estimate: size / done.max(0.01) });
                }
            }
            _ => {}
        }
    }
    let status = child.0.wait().map_err(|e| ConvertError::Io("ffmpeg".into(), e))?;
    if !status.success() {
        return Err(ConvertError::Ffmpeg(last_line(&errors.join().unwrap_or_default())));
    }
    let size = fs::metadata(output).map_err(|e| ConvertError::Io(output.into(), e))?.len();
    // The panel's blocks count, not the bytes.
    if size.next_multiple_of(4096) > limit as u64 {
        return Ok(Encoded::TooLarge { estimate: size as f64 * 1.02 });
    }
    Ok(Encoded::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unfinished_file_is_always_a_new_one() {
        let output = std::env::temp_dir().join(format!("x870e-part-{}.avi", std::process::id()));
        let first = Part::next_to(&output).unwrap();
        fs::write(&first.0, "the user's").unwrap();
        let second = Part::next_to(&output).unwrap();
        assert_ne!(first.0, second.0);
        drop(second);
        assert_eq!(fs::read(&first.0).unwrap(), b"the user's");
        let path = first.0.clone();
        drop(first);
        assert!(!path.exists());
    }

    #[test]
    fn a_picture_replaces_the_output_only_when_it_is_complete() {
        let dir = std::env::temp_dir().join(format!("x870e-picture-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (input, output) = (dir.join("in.png"), dir.join("out.jpg"));
        image::RgbImage::from_pixel(90, 160, image::Rgb([200, 40, 90])).save(&input).unwrap();
        // A hard link shows that the old file itself is not written to.
        fs::write(&output, "old").unwrap();
        fs::hard_link(&output, dir.join("old")).unwrap();
        let none = Limits { max_frame: 100, ..Limits::default() };
        assert!(convert_picture(&input, &output, &Options { limits: none, ..Options::default() }).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"old");
        convert_picture(&input, &output, &Options { overwrite: true, ..Options::default() }).unwrap();
        assert!(check(&fs::read(&output).unwrap(), &Limits::default()).is_ok());
        assert_eq!(fs::read(dir.join("old")).unwrap(), b"old");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3, "nothing unfinished is left");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn paths_are_single_arguments_and_never_options() {
        let input = Path::new("-i $(touch x); a b.mp4");
        let args = arguments(input, Path::new("out.avi"), &Options::default(), 24, 5, Duration::from_secs(3));
        assert!(args.contains(&"file:-i $(touch x); a b.mp4".into()));
        assert_eq!(args.last().unwrap(), "file:out.avi");
        assert!(args.contains(&"-an".into()) && !args.contains(&"-ss".into()));
    }

    #[test]
    fn quality_falls_first_then_the_frame_rate() {
        let mut plan = Plan::new(&Options::default(), 29.97);
        assert_eq!((plan.fps, plan.quality), (30, BEST_QUALITY));
        assert!(plan.reduce(1.5));
        assert_eq!((plan.fps, plan.quality), (30, 7));
        assert!(plan.reduce(3.0));
        assert_eq!(plan.fps, MIN_AUTO_FPS);
        assert!(plan.reduce(9.0));
        assert_eq!(plan.quality, WORST_QUALITY);
        assert!(!plan.reduce(1.1));
        let fixed = Options { fps: Some(25), quality: Some(5), ..Options::default() };
        assert!(!Plan::new(&fixed, 60.0).reduce(1.1));
    }

    #[test]
    fn only_overwrite_replaces_a_file() {
        let dir = std::env::temp_dir().join(format!("x870e-lcd-publish-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let output = dir.join("out.jpg");
        let part = |text: &str| {
            let part = Part::next_to(&output).unwrap();
            fs::write(&part.0, text).unwrap();
            part
        };
        part("first").publish(&output, false).unwrap();
        assert!(matches!(part("second").publish(&output, false), Err(ConvertError::Exists(_))));
        let error = part("second").publish_without_link(&output).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&output).unwrap(), b"first");
        part("third").publish(&output, true).unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"third");
        fs::remove_file(&output).unwrap();
        part("fourth").publish_without_link(&output).unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"fourth");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no unfinished files");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Makes a video with sound and converts it, if ffmpeg is there.
    #[test]
    fn a_video_is_made_to_fit() {
        let dir = std::env::temp_dir().join(format!("x870e-lcd-convert-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (input, output) = (dir.join("in put.mkv"), dir.join("out.avi"));
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=640x360:r=30:d=2"])
            .args(["-f", "lavfi", "-i", "sine=d=2", "-c:v", "mjpeg", "-c:a", "pcm_s16le", "-shortest"])
            .arg(&input)
            .status();
        match made {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipped: no ffmpeg");
                fs::remove_dir_all(&dir).unwrap();
                return;
            }
            made => assert!(made.unwrap().success(), "ffmpeg could not make the video"),
        }
        // The output appears during the conversion.
        let mut other_program = |_| fs::write(&output, "other").is_ok();
        let error = convert_video(&input, &output, &Options::default(), &mut other_program).unwrap_err();
        assert!(matches!(error, ConvertError::Exists(_)), "{error}");
        assert_eq!(fs::read(&output).unwrap(), b"other");
        let replace = Options { overwrite: true, ..Options::default() };
        let whole = convert_video(&input, &output, &replace, &mut |_| true).unwrap();
        let limits = Limits { max_file: whole.size * 2 / 3, ..Limits::default() };
        let options = Options { limits, ..replace };
        let mut last = None;
        let info = convert_video(&input, &output, &options, &mut |a| { last = Some(a); true }).unwrap();
        assert!(info.size <= limits.max_file && info.duration().abs_diff(Duration::from_secs(2)).as_millis() < 100);
        assert!(last.unwrap().number > 1, "{last:?}");

        let small = Options { limits: Limits { max_file: 100_000, ..limits }, ..Options::default() };
        let other = dir.join("other.avi");
        let error = convert_video(&input, &other, &small, &mut |_| true).unwrap_err();
        assert!(matches!(error, ConvertError::TooLong { .. }), "{error}");
        let error = convert_video(&input, &other, &options, &mut |a| a.percent == 0 && a.number < 2).unwrap_err();
        assert!(matches!(error, ConvertError::Cancelled), "{error}");
        fs::write(dir.join("text.mp4"), "no video").unwrap();
        let error = convert_video(&dir.join("text.mp4"), &other, &options, &mut |_| true).unwrap_err();
        assert!(matches!(error, ConvertError::Ffmpeg(_)), "{error}");
        let mut left: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["in put.mkv", "out.avi", "text.mp4"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
