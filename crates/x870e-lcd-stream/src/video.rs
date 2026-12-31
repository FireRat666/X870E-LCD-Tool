//! Video files, decoded by ffmpeg and played in real time.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tracing::{info, warn};
use x870e_lcd_core::FRAME_RAW_SIZE;

use crate::clock::Clock;
use crate::media::{MediaConfig, Rotation, ScaleMode};
use crate::playback::{FrameDecoder, FrameTime, Interrupt, Playback, Taken};

/// Videos with more frames per second are decoded at this rate. The panel takes far fewer,
/// and each raw frame has 3.7 MB.
const MAX_DECODE_FPS: f64 = 30.0;
/// ffprobe can wait for ever, such as for a pipe or a network that is gone.
const PROBE_LIMIT: Duration = Duration::from_secs(10);

/// What ffprobe says about a video
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoInfo {
    fps: f64,
    duration: Option<Duration>,
}

impl VideoInfo {
    /// Waits for ffprobe, so not for the thread of a window. What it cannot tell gets a default.
    pub fn probe(path: &Path) -> Self {
        Self::probe_within(path, PROBE_LIMIT)
    }

    fn probe_within(path: &Path, limit: Duration) -> Self {
        let child = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "stream=avg_frame_rate:format=duration", "-of", "default=nw=1"])
            .arg("-i")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut text = Vec::new();
        if let Ok(mut child) = child {
            let start = Instant::now();
            let ended = loop {
                match child.try_wait() {
                    Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(5)),
                    state => break matches!(state, Ok(Some(_))),
                }
            };
            if !ended {
                warn!("ffprobe says nothing about {}", path.display());
                let _ = child.kill();
                let _ = child.wait();
            } else if let Some(mut output) = child.stdout.take() {
                // The two lines fit into the pipe, so it did not have to wait for this.
                let _ = output.read_to_end(&mut text);
            }
        }
        Self::parse(&String::from_utf8_lossy(&text))
    }

    fn parse(text: &str) -> Self {
        let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
        let fps = value("avg_frame_rate").and_then(|rate| {
            let (n, d) = rate.split_once('/')?;
            Some(n.parse::<f64>().ok()? / d.parse::<f64>().ok()?)
        });
        let duration = value("duration").and_then(|d| Duration::try_from_secs_f64(d.parse().ok()?).ok());
        Self {
            fps: fps.filter(|f| f.is_finite() && *f > 0.0).unwrap_or(MAX_DECODE_FPS).min(MAX_DECODE_FPS),
            duration: duration.filter(|d| !d.is_zero()),
        }
    }
}

/// Builds the ffmpeg video filter graph string based on media display settings.
fn build_filter_string(config: &MediaConfig) -> String {
    let mut filters = Vec::new();

    // 1. Rotation filter
    match config.rotation {
        Rotation::Rot0 => {}
        Rotation::Rot90 => filters.push("transpose=1".to_string()),
        Rotation::Rot180 => filters.push("hflip,vflip".to_string()),
        Rotation::Rot270 => filters.push("transpose=2".to_string()),
    }

    // 2. Scaling / cropping filter
    match config.scale_mode {
        ScaleMode::Stretch => {
            filters.push("scale=720:1280".to_string());
        }
        ScaleMode::Fit => {
            filters.push("scale=720:1280:force_original_aspect_ratio=decrease,pad=720:1280:(ow-iw)/2:(oh-ih)/2:black".to_string());
        }
        ScaleMode::Fill => {
            filters.push("scale=720:1280:force_original_aspect_ratio=increase,crop=720:1280".to_string());
        }
        ScaleMode::CustomCrop => {
            let zoom = config.zoom.clamp(0.5, 4.0);
            let pan_x = config.pan_x.clamp(-1.0, 1.0);
            let pan_y = config.pan_y.clamp(-1.0, 1.0);

            let scaled_w = (720.0 * zoom).round() as u32;
            let scaled_h = (1280.0 * zoom).round() as u32;

            // Scale first so image fills proportionally, pad to ensure at least 720x1280, then crop with offset
            let crop_filter = format!(
                "scale={}:{}:force_original_aspect_ratio=increase,pad=max(iw\\,720):max(ih\\,1280):(ow-iw)/2:(oh-ih)/2:black,crop=720:1280:(in_w-720)/2+{}*(in_w-720)/2:(in_h-1280)/2+{}*(in_h-1280)/2",
                scaled_w, scaled_h, pan_x, pan_y
            );
            filters.push(crop_filter);
        }
    }

    filters.join(",")
}

/// Frames of a video file at a constant rate. ffmpeg repeats or leaves out frames where the
/// file has another one, so frame n belongs to n / fps seconds.
struct FfmpegDecoder {
    path: PathBuf,
    config: MediaConfig,
    info: VideoInfo,
    /// Shared with the interrupter, which only kills it. This decoder waits for its end.
    child: Arc<Mutex<Option<Child>>>,
    output: ChildStdout,
    /// Position of the first frame of this ffmpeg. Goes on over the repetitions of a loop.
    start: Duration,
    frames: u64,
}

impl FfmpegDecoder {
    fn open(path: &Path, config: &MediaConfig, info: VideoInfo, start: Duration) -> Result<Self> {
        let (child, output) = Self::spawn(path, config, info, start)?;
        let child = Arc::new(Mutex::new(Some(child)));
        Ok(Self { path: path.into(), config: config.clone(), info, child, output, start, frames: 0 })
    }

    fn spawn(path: &Path, config: &MediaConfig, info: VideoInfo, start: Duration) -> Result<(Child, ChildStdout)> {
        let filter = format!("fps={},{}", info.fps, build_filter_string(config));
        let in_file = file_position(start, info.duration, config.loop_media);
        info!("Starting ffmpeg for {} at {:.1} s (filters: {filter})", path.display(), in_file.as_secs_f64());

        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-nostdin", "-loglevel", "error"]);
        if !in_file.is_zero() {
            cmd.arg("-ss").arg(format!("{:.3}", in_file.as_secs_f64()));
        }
        if config.loop_media {
            cmd.args(["-stream_loop", "-1"]);
        }
        let mut child = cmd
            .arg("-i")
            .arg(path)
            .args(["-an", "-sn", "-vf", &filter, "-f", "rawvideo", "-pix_fmt", "bgra", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to start ffmpeg. Is it installed?")?;
        let output = child.stdout.take().context("Failed to read from ffmpeg")?;
        Ok((child, output))
    }

    fn kill(&mut self) {
        // Not locked while it waits, or the interrupter would wait too.
        let child = lock(&self.child).take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn lock(child: &Mutex<Option<Child>>) -> MutexGuard<'_, Option<Child>> {
    child.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where in the file a position is. A loop plays the file again and again.
fn file_position(position: Duration, duration: Option<Duration>, looping: bool) -> Duration {
    match duration {
        Some(duration) if looping => Duration::from_nanos((position.as_nanos() % duration.as_nanos()) as u64),
        _ => position,
    }
}

impl FrameDecoder for FfmpegDecoder {
    fn read(&mut self, frame: &mut [u8]) -> Result<Option<FrameTime>> {
        match self.output.read_exact(frame) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                if self.frames == 0 && self.start.is_zero() {
                    bail!("ffmpeg found no video in {}", self.path.display());
                }
                return Ok(None);
            }
            Err(e) => return Err(e).context("Failed to read from ffmpeg"),
        }
        let position = self.start + Duration::from_secs_f64(self.frames as f64 / self.info.fps);
        self.frames += 1;
        Ok(Some(FrameTime::At(position)))
    }

    fn seek(&mut self, position: Duration) -> Result<bool> {
        self.kill();
        let (child, output) = Self::spawn(&self.path, &self.config, self.info, position)?;
        *lock(&self.child) = Some(child);
        (self.output, self.start, self.frames) = (output, position, 0);
        Ok(true)
    }

    /// Without ffmpeg its pipe ends, and with that a read that waits for it.
    fn interrupter(&self) -> Option<Interrupt> {
        let child = self.child.clone();
        Some(Box::new(move || {
            if let Some(child) = lock(&child).as_mut() {
                let _ = child.kill();
            }
        }))
    }
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Plays a file from the beginning.
pub fn play_file(path: &Path, config: &MediaConfig, clock: &dyn Clock) -> Result<Playback> {
    let decoder = FfmpegDecoder::open(path, config, VideoInfo::probe(path), Duration::ZERO)?;
    Ok(Playback::start(decoder, FRAME_RAW_SIZE, clock))
}

struct Loaded {
    path: PathBuf,
    config: MediaConfig,
    info: VideoInfo,
    playback: Playback,
}

/// A video with the controls of a player. Never blocks on ffmpeg.
pub struct VideoPlayer {
    clock: Box<dyn Clock>,
    video: Option<Loaded>,
    /// Counts the playbacks: each file and each change of the settings has a new one.
    playbacks: u64,
    playing: bool,
    visible: bool,
}

impl VideoPlayer {
    pub fn new(clock: &dyn Clock) -> Self {
        Self { clock: clock.for_thread(), video: None, playbacks: 0, playing: true, visible: true }
    }

    /// Plays a file from the beginning. `info` is what [`VideoInfo::probe`] says about it.
    pub fn load(&mut self, path: &Path, info: VideoInfo, config: MediaConfig) -> Result<()> {
        self.video = None;
        self.playing = true;
        self.open(path.into(), config, info, Duration::ZERO)
    }

    fn open(&mut self, path: PathBuf, config: MediaConfig, info: VideoInfo, start: Duration) -> Result<()> {
        let decoder = FfmpegDecoder::open(&path, &config, info, start)?;
        let playback = Playback::start_at(start, decoder, FRAME_RAW_SIZE, &*self.clock);
        self.video = Some(Loaded { path, config, info, playback });
        self.playbacks += 1;
        self.update_paused();
        Ok(())
    }

    /// Uses other display settings and continues at the same position.
    pub fn set_config(&mut self, config: MediaConfig) -> Result<()> {
        match self.video.take() {
            Some(v) if v.config != config => {
                let position = file_position(v.playback.position(), v.info.duration, v.config.loop_media);
                self.open(v.path, config, v.info, position)
            }
            video => {
                self.video = video;
                Ok(())
            }
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.video.is_some()
    }

    pub fn is_playing(&self) -> bool {
        self.playing && self.video.as_ref().is_some_and(|v| !v.playback.ended())
    }

    /// Pauses or continues. After the end it starts again.
    pub fn set_playing(&mut self, playing: bool) {
        self.playing = playing;
        if let Some(v) = self.video.as_ref().filter(|v| playing && v.playback.ended()) {
            v.playback.seek(Duration::ZERO);
        }
        self.update_paused();
    }

    /// A video that nobody sees is not decoded.
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        self.update_paused();
    }

    fn update_paused(&self) {
        if let Some(v) = &self.video {
            v.playback.set_paused(!self.playing || !self.visible);
        }
    }

    pub fn seek(&mut self, position: Duration) {
        if let Some(v) = &self.video {
            v.playback.seek(position);
        }
    }

    /// Position in the file and its length, if known
    pub fn position(&self) -> Option<(Duration, Duration)> {
        let v = self.video.as_ref()?;
        let duration = v.info.duration?;
        Some((file_position(v.playback.position(), Some(duration), v.config.loop_media).min(duration), duration))
    }

    /// Gives the current frame of a video that stands still once more.
    pub fn show_again(&mut self) {
        if let Some(v) = self.video.as_ref().filter(|_| !self.is_playing()) {
            v.playback.seek(v.playback.position());
        }
    }

    /// Exchanges `frame` for the newest frame, if there is a new one.
    pub fn take(&self, frame: &mut Vec<u8>) -> Result<Taken> {
        self.video.as_ref().map_or(Ok(Taken::Nothing), |v| v.playback.take(frame))
    }

    /// Number of the playback that [`Self::dropped`] is about
    pub fn playback_number(&self) -> u64 {
        self.playbacks
    }

    pub fn dropped(&self) -> u64 {
        self.video.as_ref().map_or(0, |v| v.playback.dropped())
    }

    pub fn close(&mut self) {
        self.video = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_info_is_read() {
        let info = VideoInfo::parse("avg_frame_rate=24000/1001\nduration=12.500000\n");
        assert!((info.fps - 23.976).abs() < 0.001);
        assert_eq!(info.duration, Some(Duration::from_millis(12_500)));
        assert_eq!(VideoInfo::parse("avg_frame_rate=60/1\n"), VideoInfo { fps: MAX_DECODE_FPS, duration: None });
        for unknown in ["", "avg_frame_rate=0/0\nduration=N/A\n"] {
            assert_eq!(VideoInfo::parse(unknown), VideoInfo { fps: MAX_DECODE_FPS, duration: None });
        }
    }

    #[test]
    fn only_a_loop_starts_again() {
        let s = Duration::from_secs;
        assert_eq!(file_position(s(25), Some(s(10)), true), s(5));
        assert_eq!(file_position(s(25), Some(s(10)), false), s(25));
        assert_eq!(file_position(s(25), None, true), s(25));
    }

    /// Needs ffmpeg: `cargo test -- --ignored`. ffmpeg waits for a pipe that nobody writes to.
    #[test]
    #[ignore]
    fn an_ffmpeg_that_waits_is_ended_with_the_playback() {
        let pipe = std::env::temp_dir().join(format!("x870e-lcd-stream-{}.fifo", std::process::id()));
        assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        let info = VideoInfo { fps: 30.0, duration: None };
        let decoder = FfmpegDecoder::open(&pipe, &MediaConfig::default(), info, Duration::ZERO).unwrap();
        let child = decoder.child.clone();
        let playback = Playback::start(decoder, FRAME_RAW_SIZE, &crate::clock::SystemClock::new());
        std::thread::sleep(Duration::from_millis(300));
        assert!(lock(&child).is_some());
        drop(playback);
        std::thread::sleep(Duration::from_millis(500));
        std::fs::remove_file(pipe).unwrap();
        assert!(lock(&child).is_none(), "ended and waited for");
    }

    /// Needs ffmpeg: `cargo test -- --ignored`. ffprobe waits for a pipe that nobody writes to.
    #[test]
    #[ignore]
    fn an_ffprobe_that_waits_is_ended() {
        let pipe = std::env::temp_dir().join(format!("x870e-lcd-probe-{}.fifo", std::process::id()));
        assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        let start = Instant::now();
        let info = VideoInfo::probe_within(&pipe, Duration::from_millis(300));
        std::fs::remove_file(&pipe).unwrap();
        assert_eq!(info, VideoInfo::parse(""));
        assert!((300..2000).contains(&start.elapsed().as_millis()));
        // Neither running nor waiting to be reaped
        let left = Command::new("pgrep").arg("-f").arg(&pipe).output().unwrap();
        assert!(left.stdout.is_empty(), "{}", String::from_utf8_lossy(&left.stdout));
    }

    /// Needs ffmpeg, so it is not part of the normal run: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn ffmpeg_plays_in_real_time_and_seeks() {
        let clock = crate::clock::SystemClock::new();
        let file = std::env::temp_dir().join(format!("x870e-lcd-stream-{}.mp4", std::process::id()));
        let made = Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=60:duration=2"])
            .arg(&file)
            .status();
        assert!(made.unwrap().success());

        let mut player = VideoPlayer::new(&clock);
        player.load(&file, VideoInfo::probe(&file), MediaConfig::default()).unwrap();
        let mut frame = vec![0; FRAME_RAW_SIZE];
        while player.take(&mut frame).unwrap() != Taken::Frame {
            clock.sleep(Duration::from_millis(1));
        }
        let start = clock.now();
        clock.sleep(Duration::from_millis(1500));
        let position = player.position().unwrap().0;
        assert!((clock.now() - start).abs_diff(position) < Duration::from_millis(150), "{position:?}");

        // Over the end of the loop
        clock.sleep(Duration::from_millis(1000));
        assert!(player.position().unwrap().0 < Duration::from_secs(1));
        assert!(player.dropped() > 50);

        player.set_playing(false);
        player.seek(Duration::from_millis(1200));
        clock.sleep(Duration::from_millis(700));
        assert_eq!(player.position().unwrap().0, Duration::from_millis(1200));
        assert_eq!(player.take(&mut frame).unwrap(), Taken::Frame);

        // Changes that come faster than the frames, as from a slider, keep the position.
        for n in 1..=5u8 {
            let config = MediaConfig { zoom: 1.0 + f32::from(n) / 10.0, ..MediaConfig::default() };
            player.set_config(config).unwrap();
            assert_eq!(player.position().unwrap().0, Duration::from_millis(1200));
            clock.sleep(Duration::from_millis(16));
        }
        std::fs::remove_file(file).unwrap();
    }
}
