//! Real-time playback: a thread decodes frames, waits until each is due and puts it in a
//! slot that only holds the newest one. A slow reader of the slot misses frames; it never
//! slows the playback down.

use std::io::{ErrorKind, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use anyhow::Result;

use crate::clock::Clock;

/// Longest sleep of the thread, so that it soon notices a pause, a seek or the end
const STEP: Duration = Duration::from_millis(20);
/// A decoder that is this late jumps ahead instead of decoding every frame.
const MAX_LAG: Duration = Duration::from_secs(1);
/// Time a jump may take: it goes this much further than the clock.
const JUMP_AHEAD: Duration = Duration::from_millis(300);

/// When to show a frame
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameTime {
    /// At this position of the source
    At(Duration),
    /// As soon as it arrives
    Live,
}

pub trait FrameDecoder: Send {
    /// Decodes the next frame into `frame`. `None` at the end.
    fn read(&mut self, frame: &mut [u8]) -> Result<Option<FrameTime>>;
    /// Continues at `position`. `false` if the source cannot do this.
    fn seek(&mut self, position: Duration) -> Result<bool>;
    /// Makes a `read` that is waiting in another thread return soon. The decoder can only go on
    /// with a seek after that. `None` if this is not possible.
    fn interrupter(&self) -> Option<Interrupt> {
        None
    }
}

pub type Interrupt = Box<dyn Fn() + Send + Sync>;

struct Slot {
    frame: Vec<u8>,
    /// Not taken yet
    fresh: bool,
    position: Duration,
    dropped: u64,
    ended: bool,
    error: Option<anyhow::Error>,
}

struct Shared {
    slot: Mutex<Slot>,
    stop: AtomicBool,
    paused: AtomicBool,
    seek: Mutex<Option<Duration>>,
}

impl Shared {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn requested_seek(&self) -> MutexGuard<'_, Option<Duration>> {
        self.seek.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stop_with(&self, error: Option<anyhow::Error>) {
        let mut slot = self.slot();
        slot.ended = true;
        slot.error = error;
    }
}

/// The result of [`Playback::take`]
#[derive(Debug, PartialEq, Eq)]
pub enum Taken {
    Frame,
    /// No newer frame yet
    Nothing,
    End,
}

/// A playing source. Dropping it ends the thread.
pub struct Playback {
    shared: Arc<Shared>,
    interrupt: Option<Interrupt>,
}

impl Playback {
    pub fn start(decoder: impl FrameDecoder + 'static, frame_size: usize, clock: &dyn Clock) -> Self {
        Self::start_at(Duration::ZERO, decoder, frame_size, clock)
    }

    /// `position`: that of the decoder's first frame, so that it is known before the frame is there
    pub fn start_at(
        position: Duration,
        decoder: impl FrameDecoder + 'static,
        frame_size: usize,
        clock: &dyn Clock,
    ) -> Self {
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot {
                frame: vec![0; frame_size],
                fresh: false,
                position,
                dropped: 0,
                ended: false,
                error: None,
            }),
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            seek: Mutex::new(None),
        });
        let interrupt = decoder.interrupter();
        let (thread_shared, thread_clock) = (shared.clone(), clock.for_thread());
        // Never joined: a read from a pipe can block for as long as nothing is written to it.
        thread::spawn(move || play(decoder, frame_size, &thread_shared, &*thread_clock));
        Self { shared, interrupt }
    }

    /// Exchanges `frame` for the newest frame, if there is one that was not taken yet.
    pub fn take(&self, frame: &mut Vec<u8>) -> Result<Taken> {
        let mut slot = self.shared.slot();
        if slot.fresh {
            slot.fresh = false;
            std::mem::swap(&mut slot.frame, frame);
            return Ok(Taken::Frame);
        }
        if let Some(error) = slot.error.take() {
            return Err(error);
        }
        Ok(if slot.ended { Taken::End } else { Taken::Nothing })
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
    }

    /// Continues at `position`, also after the end. Shows one frame if it is paused.
    pub fn seek(&self, position: Duration) {
        // The thread takes the request only after the interruption, or that would hit the
        // decoder at its new position.
        let mut request = self.shared.requested_seek();
        *request = Some(position);
        if let Some(interrupt) = &self.interrupt {
            interrupt();
        }
    }

    /// Position of the newest frame
    pub fn position(&self) -> Duration {
        self.shared.requested_seek().unwrap_or(self.shared.slot().position)
    }

    pub fn ended(&self) -> bool {
        self.shared.requested_seek().is_none() && self.shared.slot().ended
    }

    /// Frames that were due but never taken
    pub fn dropped(&self) -> u64 {
        self.shared.slot().dropped
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(interrupt) = &self.interrupt {
            interrupt();
        }
    }
}

/// What the thread waits for
#[derive(Clone, Copy)]
enum Next {
    /// The decoded frame
    Frame(FrameTime),
    /// The end of the last frame, at this position
    End(Duration),
}

fn play(mut decoder: impl FrameDecoder, frame_size: usize, shared: &Shared, clock: &dyn Clock) {
    let mut frame = vec![0; frame_size];
    let mut waiting: Option<Next> = None;
    // A moment and the position shown then. Not known at the start and after a pause.
    let mut anchor: Option<(Duration, Duration)> = None;
    let mut previous: Option<Duration> = None;
    // Time of one frame, and whether frames were left out since the previous one
    let (mut interval, mut jumped) = (Duration::ZERO, false);
    // The first frame after a seek is shown even if the playback is paused.
    let mut show_one = true;
    let mut ended = false;

    while !shared.stop.load(Ordering::Relaxed) {
        let request = shared.requested_seek().take();
        if let Some(position) = request {
            match decoder.seek(position) {
                Ok(true) => {
                    (waiting, anchor, previous) = (None, None, None);
                    (show_one, ended) = (true, false);
                    let mut slot = shared.slot();
                    (slot.ended, slot.fresh, slot.position) = (false, false, position);
                    slot.error = None;
                }
                Ok(false) => {}
                Err(e) => {
                    ended = true;
                    shared.stop_with(Some(e));
                }
            }
            // A stop or another seek during this one had nothing to interrupt.
            continue;
        }
        if ended || shared.paused.load(Ordering::Relaxed) && !show_one {
            anchor = None;
            clock.sleep(STEP);
            continue;
        }

        let next = match waiting {
            Some(next) => next,
            None => match decoder.read(&mut frame) {
                Ok(Some(time)) => Next::Frame(time),
                // Interrupted: this is not the end of the source.
                _ if shared.stop.load(Ordering::Relaxed) || shared.requested_seek().is_some() => continue,
                Ok(None) => match previous {
                    Some(position) => Next::End(position + interval),
                    None => {
                        ended = true;
                        shared.stop_with(None);
                        continue;
                    }
                },
                Err(e) => {
                    ended = true;
                    shared.stop_with(Some(e));
                    continue;
                }
            },
        };
        waiting = Some(next);

        let mut lag = Duration::ZERO;
        if let Next::Frame(FrameTime::At(position)) | Next::End(position) = next {
            let now = clock.now();
            let (then, start) = *anchor.get_or_insert((now, position));
            let due = then + position.saturating_sub(start);
            if now < due {
                clock.sleep((due - now).min(STEP));
                continue;
            }
            lag = now - due;
        }
        let Next::Frame(time) = next else {
            waiting = None;
            ended = true;
            shared.stop_with(None);
            continue;
        };

        {
            let mut slot = shared.slot();
            std::mem::swap(&mut slot.frame, &mut frame);
            slot.dropped += u64::from(slot.fresh);
            slot.fresh = true;
            if let FrameTime::At(position) = time {
                slot.position = position;
            }
        }
        waiting = None;
        show_one = false;

        if let FrameTime::At(position) = time {
            if let (Some(previous), false) = (previous, jumped) {
                interval = position.saturating_sub(previous);
            }
            jumped = false;
            if lag > MAX_LAG {
                let target = position + lag + JUMP_AHEAD;
                match decoder.seek(target) {
                    Ok(done) => {
                        jumped = done;
                        if done && !interval.is_zero() {
                            // The frames between this one and the one at the target
                            let steps = (target - position).as_secs_f64() / interval.as_secs_f64();
                            shared.slot().dropped += (steps.round() as u64).saturating_sub(1);
                        }
                    }
                    Err(e) => {
                        ended = true;
                        shared.stop_with(Some(e));
                    }
                }
            }
            previous = Some(position);
        }
    }
}

/// Raw frames from a pipe
pub struct RawPipe<R> {
    pub input: R,
    /// Frames per second. `None`: the program that writes the pipe keeps the time, and each
    /// frame is shown when it arrives.
    pub fps: Option<f64>,
    pub frames: u64,
}

impl<R: Read + Send> FrameDecoder for RawPipe<R> {
    fn read(&mut self, frame: &mut [u8]) -> Result<Option<FrameTime>> {
        match self.input.read_exact(frame) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let time = match self.fps {
            Some(fps) => FrameTime::At(Duration::from_secs_f64(self.frames as f64 / fps)),
            None => FrameTime::Live,
        };
        self.frames += 1;
        Ok(Some(time))
    }

    fn seek(&mut self, _position: Duration) -> Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::SystemClock;
    use std::sync::mpsc::{channel, Receiver, Sender};

    /// Fails or blocks in `read` until it is told to go on at another position.
    struct Stuck {
        blocks: bool,
        wake: (Arc<Mutex<Sender<()>>>, Receiver<()>),
        /// Tells the test when it is dropped
        _alive: Sender<()>,
        sought: bool,
    }

    fn stuck(blocks: bool) -> (Stuck, Receiver<()>) {
        let ((wake, woken), (alive, dropped)) = (channel(), channel());
        (Stuck { blocks, wake: (Arc::new(Mutex::new(wake)), woken), _alive: alive, sought: false }, dropped)
    }

    impl FrameDecoder for Stuck {
        fn read(&mut self, frame: &mut [u8]) -> Result<Option<FrameTime>> {
            if self.sought {
                frame.fill(7);
                return Ok(Some(FrameTime::At(Duration::ZERO)));
            }
            if self.blocks {
                self.wake.1.recv()?;
                return Ok(None);
            }
            anyhow::bail!("broken")
        }
        fn seek(&mut self, _: Duration) -> Result<bool> {
            self.sought = true;
            Ok(true)
        }
        fn interrupter(&self) -> Option<Interrupt> {
            let wake = self.wake.0.clone();
            Some(Box::new(move || {
                let _ = wake.lock().unwrap().send(());
            }))
        }
    }

    fn wait(mut done: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(10), "it does not go on");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_blocked_decoder_is_interrupted() {
        let mut frame = vec![0; 4];
        let (decoder, _) = stuck(true);
        let playback = Playback::start(decoder, 4, &SystemClock::new());
        thread::sleep(Duration::from_millis(20));
        playback.seek(Duration::ZERO);
        wait(|| match playback.take(&mut frame).unwrap() {
            Taken::End => panic!("the interruption is not the end"),
            taken => taken == Taken::Frame,
        });
        assert_eq!(frame, [7; 4]);

        let (decoder, dropped) = stuck(true);
        let playback = Playback::start(decoder, 4, &SystemClock::new());
        thread::sleep(Duration::from_millis(20));
        drop(playback);
        let gone = dropped.recv_timeout(Duration::from_secs(10));
        assert_eq!(gone, Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
    }

    #[test]
    fn an_error_is_forgotten_after_a_seek_that_works() {
        let playback = Playback::start(stuck(false).0, 4, &SystemClock::new());
        wait(|| playback.ended());
        playback.seek(Duration::ZERO);
        let mut frame = vec![0; 4];
        wait(|| playback.shared.slot().fresh);
        assert!(playback.shared.slot().error.is_none());
        assert_eq!(playback.take(&mut frame).unwrap(), Taken::Frame);
    }
}
