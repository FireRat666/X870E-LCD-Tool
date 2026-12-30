//! Sends the newest frame of a source to the panel as fast as the connection and the panel
//! allow.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::Result;
use tracing::{error, info};
use x870e_lcd_core::FRAME_RAW_SIZE;

use crate::clock::{Clock, SystemClock};
use crate::playback::{Playback, Taken};
use crate::transport::{self, Delivery, FrameTransport, Method, Mode};

/// Shortest wait after a frame that is known not to tear with the patched firmware
pub const SAFE_PACING_MS: u64 = 200;
pub const DEFAULT_PACING_MS: u64 = 250;

pub const PACING_WARNING: &str = "The panel does not say when it has drawn a frame. With less than 200 ms \
    between frames, the next one can overwrite the picture while it is being drawn, and it tears.";

/// Wait before the source is asked again when it has no new frame
const POLL: Duration = Duration::from_millis(5);
/// The same when it only has the frame that is already on the panel
const POLL_UNCHANGED: Duration = Duration::from_millis(50);
/// An unchanged frame is sent again after this time, in case the panel lost it.
const REFRESH: Duration = Duration::from_secs(30);
/// Longest wait at the end of the source until the panel shows the last picture. Longer than
/// it needs for its stream screen.
const FLUSH: Duration = Duration::from_secs(4);
/// The frame rate is the average over this time.
const FPS_WINDOW: Duration = Duration::from_secs(4);

/// How the user wants the frames to be sent
#[derive(Debug, Clone, Copy, Default)]
pub struct Sending {
    pub method: Method,
    /// Wait after each raw frame
    pub pacing_ms: u64,
    /// Most frames per second. 0: no limit
    pub max_fps: u32,
}

#[derive(Clone)]
pub struct StreamerStats {
    pub running: Arc<AtomicBool>,
    pub frames_sent: Arc<AtomicU32>,
    /// Frames of the source that were due but not sent, because a newer one was there
    pub dropped: Arc<AtomicU64>,
    /// Frames not sent because the panel already shows the same picture
    pub unchanged: Arc<AtomicU64>,
    fps: Arc<Mutex<f32>>,
    /// Average time to send a frame, without the wait after it
    transfer: Arc<Mutex<Duration>>,
    /// Wait after a frame, in milliseconds. May be changed while streaming.
    pub pacing_ms: Arc<AtomicU64>,
    /// Most frames per second, 0 for no limit. May be changed while streaming.
    pub max_fps: Arc<AtomicU32>,
    /// Why the stream ended, if something failed
    error: Arc<Mutex<Option<String>>>,
    /// Numbers of a panel that reports what it shows
    panel: Arc<Mutex<Option<String>>>,
    mode: Arc<Mutex<Option<Mode>>>,
}

impl StreamerStats {
    pub fn new(pacing_ms: u64) -> Self {
        Self {
            running: Arc::new(AtomicBool::new(true)),
            frames_sent: Arc::default(),
            dropped: Arc::default(),
            unchanged: Arc::default(),
            fps: Arc::default(),
            transfer: Arc::default(),
            pacing_ms: Arc::new(AtomicU64::new(pacing_ms)),
            max_fps: Arc::default(),
            error: Arc::default(),
            panel: Arc::default(),
            mode: Arc::default(),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Frames per second that were really sent
    pub fn fps(&self) -> f32 {
        self.fps.lock().map(|g| *g).unwrap_or(0.0)
    }

    pub fn transfer(&self) -> Duration {
        self.transfer.lock().map(|g| *g).unwrap_or_default()
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().ok()?.clone()
    }

    /// How the frames are sent. `None` before a stream was started
    pub fn mode(&self) -> Option<Mode> {
        self.mode.lock().ok()?.clone()
    }

    /// Whether the wait after each frame matters
    pub fn needs_pacing(&self) -> bool {
        self.mode() != Some(Mode::Jpeg)
    }

    fn settle(&self) -> Duration {
        Duration::from_millis(self.pacing_ms.load(Ordering::Relaxed))
    }

    /// Shortest time from one frame to the next
    fn interval(&self) -> Duration {
        match self.max_fps.load(Ordering::Relaxed) {
            0 => Duration::ZERO,
            fps => Duration::from_secs(1) / fps,
        }
    }

    /// The most frames per second that the measured transfer and the wait allow
    pub fn max_fps(&self) -> Option<f32> {
        let transfer = self.transfer();
        (!transfer.is_zero()).then(|| 1.0 / (transfer + self.settle()).max(self.interval()).as_secs_f32())
    }

    pub fn summary(&self) -> String {
        if let Some(panel) = self.panel.lock().ok().and_then(|g| g.clone()) {
            return format!(
                "{panel} | {} sent, {} skipped before sending, {} unchanged | transfer {} ms",
                self.frames_sent.load(Ordering::Relaxed),
                self.dropped.load(Ordering::Relaxed),
                self.unchanged.load(Ordering::Relaxed),
                self.transfer().as_millis(),
            );
        }
        let limit = self.max_fps().map_or(String::new(), |fps| format!(" of at most {fps:.1}"));
        format!(
            "{:.1} fps{limit} | {} sent, {} skipped before sending, {} unchanged | transfer {} ms + wait {} ms",
            self.fps(),
            self.frames_sent.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
            self.unchanged.load(Ordering::Relaxed),
            self.transfer().as_millis(),
            self.pacing_ms.load(Ordering::Relaxed),
        )
    }

    fn sent(&self, transfer: Duration) {
        self.frames_sent.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut average) = self.transfer.lock() {
            *average = if average.is_zero() { transfer } else { average.mul_f32(0.8) + transfer.mul_f32(0.2) };
        }
    }
}

/// Where the frames come from. Asked for the newest one whenever the panel is ready.
pub trait FrameSource: Send {
    fn newest(&mut self, frame: &mut Vec<u8>, stats: &StreamerStats) -> Result<Taken>;
}

/// Frames drawn when they are needed
impl<F: FnMut(&mut Vec<u8>, &StreamerStats) -> Result<Taken> + Send> FrameSource for F {
    fn newest(&mut self, frame: &mut Vec<u8>, stats: &StreamerStats) -> Result<Taken> {
        self(frame, stats)
    }
}

impl FrameSource for Playback {
    fn newest(&mut self, frame: &mut Vec<u8>, stats: &StreamerStats) -> Result<Taken> {
        let taken = self.take(frame)?;
        stats.dropped.store(self.dropped(), Ordering::Relaxed);
        Ok(taken)
    }
}

/// Frames per second, from the moments when the last frames were sent
fn frame_rate(sent: &VecDeque<Duration>, now: Duration) -> f32 {
    let (Some(first), Some(last)) = (sent.front(), sent.back()) else { return 0.0 };
    let intervals = sent.len() as f32 - 1.0;
    let mut time = (*last - *first).as_secs_f32();
    // No frame for much longer than usual: the rate goes down.
    if (now - *last).as_secs_f32() * intervals > 2.0 * time {
        time = (now - *first).as_secs_f32();
    }
    if time > 0.0 { intervals / time } else { 0.0 }
}

/// Streams until the source ends, `stats.running` becomes false or something fails.
/// `on_sent` gets each frame after it was sent.
pub fn stream(
    source: &mut dyn FrameSource,
    transport: &mut dyn FrameTransport,
    clock: &dyn Clock,
    stats: &StreamerStats,
    frame_size: usize,
    mut on_sent: impl FnMut(&[u8]),
) -> Result<()> {
    let mut frame = vec![0; frame_size];
    let mut shown = vec![0; frame_size];
    let mut last_sent: Option<Duration> = None;
    let mut recent: VecDeque<Duration> = VecDeque::new();

    while stats.is_running() {
        let taken = source.newest(&mut frame, stats)?;
        let now = clock.now();
        while recent.front().is_some_and(|t| now - *t >= FPS_WINDOW) {
            recent.pop_front();
        }
        if let Ok(mut fps) = stats.fps.lock() {
            *fps = frame_rate(&recent, now);
        }

        let refresh = match last_sent {
            Some(t) => now - t >= REFRESH || transport.picture_lost()?,
            None => false,
        };
        match taken {
            Taken::End => {
                if last_sent.is_some() {
                    flush(transport, clock, stats, &shown, &mut on_sent)?;
                }
                break;
            }
            Taken::Nothing if refresh => {}
            Taken::Nothing => {
                clock.sleep(POLL);
                continue;
            }
            Taken::Frame if last_sent.is_some() && !refresh && frame == shown => {
                stats.unchanged.fetch_add(1, Ordering::Relaxed);
                clock.sleep(POLL_UNCHANGED);
                continue;
            }
            Taken::Frame => std::mem::swap(&mut frame, &mut shown),
        }

        let delivery = transport.send(&shown)?;
        last_sent = Some(now);
        if delivery == Delivery::Sent {
            stats.sent(clock.now() - now);
            recent.push_back(now);
            on_sent(&shown);
        }
        transport.wait_ready(clock, stats.settle())?;
        clock.sleep((now + stats.interval()).saturating_sub(clock.now()));
        if let Ok(mut panel) = stats.panel.lock() {
            *panel = transport.status();
        }
    }
    Ok(())
}

/// Waits until the panel shows the last picture, and sends it again if it was lost.
fn flush(
    transport: &mut dyn FrameTransport,
    clock: &dyn Clock,
    stats: &StreamerStats,
    picture: &[u8],
    on_sent: &mut impl FnMut(&[u8]),
) -> Result<()> {
    let end = clock.now() + FLUSH;
    while stats.is_running() && clock.now() < end {
        // In this order: a report that comes between the two is seen by the second one.
        let pending = transport.picture_pending()?;
        if transport.picture_lost()? {
            let start = clock.now();
            if transport.send(picture)? == Delivery::Sent {
                stats.sent(clock.now() - start);
                on_sent(picture);
            }
            transport.wait_ready(clock, stats.settle())?;
            clock.sleep((start + stats.interval()).min(end).saturating_sub(clock.now()));
        } else if pending {
            clock.sleep(POLL);
        } else {
            break;
        }
    }
    Ok(())
}

pub struct StreamerHandle {
    stats: StreamerStats,
    join_handle: Option<JoinHandle<()>>,
}

impl StreamerHandle {
    /// Ends the stream and waits for its thread.
    pub fn stop(&mut self) {
        self.stats.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }

    pub fn stats(&self) -> &StreamerStats {
        &self.stats
    }
}

impl Drop for StreamerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Opens the panel and streams `source` to it in a thread of its own.
pub fn start_stream(
    source: impl FrameSource + 'static,
    sending: Sending,
    on_sent: impl FnMut(&[u8]) + Send + 'static,
) -> Result<StreamerHandle> {
    let (transport, mode) = transport::open(sending.method)?;
    Ok(start_stream_to(transport, mode, source, sending, on_sent))
}

/// Opens the panel, and only then starts a source that plays in real time: nothing of it is
/// missed while the panel gets ready.
pub fn start_playback(play: impl FnOnce() -> Result<Playback>, sending: Sending) -> Result<StreamerHandle> {
    let (transport, mode) = transport::open(sending.method)?;
    start_playback_to(transport, mode, play, sending)
}

fn start_playback_to(
    mut transport: Box<dyn FrameTransport>,
    mode: Mode,
    play: impl FnOnce() -> Result<Playback>,
    sending: Sending,
) -> Result<StreamerHandle> {
    match play() {
        Ok(playback) => Ok(start_stream_to(transport, mode, playback, sending, |_| {})),
        Err(e) => {
            transport.finish();
            Err(e)
        }
    }
}

pub fn start_stream_to(
    mut transport: Box<dyn FrameTransport>,
    mode: Mode,
    mut source: impl FrameSource + 'static,
    sending: Sending,
    on_sent: impl FnMut(&[u8]) + Send + 'static,
) -> StreamerHandle {
    let stats = StreamerStats::new(sending.pacing_ms);
    stats.max_fps.store(sending.max_fps, Ordering::Relaxed);
    info!("{}", mode.message());
    if let Ok(mut m) = stats.mode.lock() {
        *m = Some(mode);
    }
    let thread_stats = stats.clone();
    let join_handle = thread::spawn(move || {
        info!("Streaming started");
        let clock = SystemClock::new();
        if let Err(e) = stream(&mut source, &mut *transport, &clock, &thread_stats, FRAME_RAW_SIZE, on_sent) {
            error!("Streaming failed: {e:#}");
            if let Ok(mut error) = thread_stats.error.lock() {
                *error = Some(format!("{e:#}"));
            }
        }
        info!("Streaming ended, showing the default wallpaper again");
        transport.finish();
        thread_stats.running.store(false, Ordering::SeqCst);
    });
    StreamerHandle { stats, join_handle: Some(join_handle) }
}

#[cfg(test)]
mod tests;
