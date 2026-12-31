//! JPEG frames, for the custom firmware. The panel says when it shows each frame, so there
//! is no fixed wait, and quality and frame rate follow what the connection and the panel
//! can do.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tracing::{debug, warn};
use x870e_lcd_core::jpeg_stream::{
    self, cancel_and_get_state, is_after, packet_announce, packet_cancel, packet_state, query_screen, query_support,
    AnnounceReply, Capabilities, FrameEvent, Ledger, Message, Outcome, PanelLink, Reason, ReplyStatus, State,
    Support,
};
use x870e_lcd_core::{protocol, DisplayMode, LcdError, FRAME_HEIGHT, FRAME_WIDTH};

use crate::clock::Clock;
use crate::transport::{Delivery, FrameTransport};

/// Frames sent but not yet shown: the one being drawn and the one after it
const MAX_IN_FLIGHT: usize = 2;
/// Refresh rate used until the panel has measured its own, in mHz
const USUAL_REFRESH_MHZ: u32 = 29_780;
const REPLY_TIMEOUT: Duration = Duration::from_millis(100);
/// The panel itself gives a frame up when its data stops for 500 ms.
const DATA_TIMEOUT: Duration = Duration::from_millis(600);
/// A frame is open for this long and no event came: ask the panel for its state.
const EVENT_TIMEOUT: Duration = Duration::from_secs(1);
/// Events that the panel made before its state may come this much later.
const LATE_EVENTS: Duration = Duration::from_millis(50);
/// The panel needs a moment to show its stream screen.
const SCREEN_TIMEOUT: Duration = Duration::from_secs(3);
/// Wait after a frame the panel did not take
const RETRY: Duration = Duration::from_millis(20);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// This many bad frames, missing replies, broken transfers, or states with the same open
/// frame in a row are no accident.
const MAX_FAILURES: u32 = 10;
const MAX_SILENCE: u32 = 5;
const MAX_BROKEN: u32 = 5;
const MAX_STUCK: u32 = 5;

/// Encodes a BGRA frame with a quality from 1 to 100.
pub type Encode = Box<dyn FnMut(&[u8], u8, &mut Vec<u8>) -> Result<()> + Send>;
pub type Connect<L> = Box<dyn FnMut() -> Result<L, LcdError> + Send>;

pub fn encode_frame(frame: &[u8], quality: u8, jpeg: &mut Vec<u8>) -> Result<()> {
    let size = (FRAME_WIDTH as u16, FRAME_HEIGHT as u16);
    x870e_lcd_core::encode_bgra_frame(frame, size, quality, jpeg).context("Could not encode a frame")
}

/// Chooses quality and frame rate. On a slow link less quality comes first, then fewer frames;
/// back in the opposite order. A slow panel gets fewer frames only: it needs the same time for a
/// picture of any quality (44 ms on an X870E Extreme, from 50 to 130 KB).
#[derive(Debug)]
struct Rate {
    quality: u8,
    /// Each frame stays for this many refreshes of the display.
    divisor: u32,
    window_start: Duration,
    sent: u32,
    /// Frames that had to wait for the panel
    waited: u32,
    ended: u32,
    transfer: Duration,
    good_windows: u32,
    /// Good windows before the next try to do more. Doubles when a try fails.
    patience: u32,
    /// Windows since the last such try, and whether it was for more frames
    since_raise: Option<(u32, bool)>,
    /// Windows in a row in which the panel was too slow, but not the link
    slow_windows: u32,
    /// More frames were tried and were too much for the panel, not for the link.
    slow_panel: bool,
}

impl Rate {
    const WINDOW: Duration = Duration::from_secs(1);
    const START: u8 = 85;
    const BEST: u8 = 92;
    const WORST: u8 = 40;
    const MAX_DIVISOR: u32 = 6;
    const MAX_PATIENCE: u32 = 64;
    /// So many `slow_windows` are no hiccup
    const SLOW: u32 = 3;

    fn new(now: Duration) -> Self {
        Self {
            quality: Self::START,
            divisor: 1,
            window_start: now,
            sent: 0,
            waited: 0,
            ended: 0,
            transfer: Duration::ZERO,
            good_windows: 0,
            patience: 2,
            since_raise: None,
            slow_windows: 0,
            slow_panel: false,
        }
    }

    /// Forgets the measurements, not the settings.
    fn restart(&mut self, now: Duration) {
        (self.window_start, self.sent, self.waited, self.ended) = (now, 0, 0, 0);
        self.transfer = Duration::ZERO;
    }

    fn update(&mut self, now: Duration, refresh: Duration) {
        let time = now.saturating_sub(self.window_start);
        if time < Self::WINDOW {
            return;
        }
        // Too few to tell anything, as from an image or with a low limit of the frame rate, unless
        // sending them took most of the time.
        if self.sent < 4 && self.transfer < time.mul_f32(0.7) {
            return self.restart(now);
        }
        let interval = refresh * self.divisor;
        let transfer = self.transfer / self.sent;
        let expected = time.as_secs_f32() / interval.as_secs_f32();
        let slow_link = transfer > interval.mul_f32(0.7);
        let busy = self.waited * 2 > self.sent || transfer > interval.mul_f32(0.9);
        let too_few = busy && (self.ended as f32) < 0.85 * expected;
        self.since_raise = self.since_raise.map(|(n, frames)| (n + 1, frames));
        if too_few || slow_link && self.quality > Self::WORST {
            self.good_windows = 0;
            let failed_raise = self.since_raise.take().filter(|(n, _)| *n <= 3);
            if failed_raise.is_some() {
                self.patience = (self.patience * 2).min(Self::MAX_PATIENCE);
            }
            self.slow_windows = if slow_link { 0 } else { self.slow_windows + 1 };
            // What was raised last goes down again. Otherwise the link decides.
            let less_quality = failed_raise.map_or(slow_link, |(_, frames)| !frames);
            if less_quality && self.quality > Self::WORST {
                self.quality = self.quality.saturating_sub(12).max(Self::WORST);
            } else if slow_link || failed_raise.is_some() || self.slow_windows >= Self::SLOW {
                self.divisor = (self.divisor + 1).min(Self::MAX_DIVISOR);
                self.slow_panel = !slow_link && failed_raise.is_some();
                self.slow_windows = 0;
            }
            debug!("less: quality {}, every {} refreshes", self.quality, self.divisor);
        } else {
            self.good_windows += 1;
            self.slow_windows = 0;
            // Better quality costs time to send. With a slow link more frames come first.
            let better = self.quality < Self::BEST && transfer < interval.mul_f32(0.45);
            let more_frames = self.divisor > 1 && !(self.slow_panel && better);
            if (more_frames || better) && self.good_windows >= self.patience {
                self.good_windows = 0;
                self.since_raise = Some((0, more_frames));
                if more_frames {
                    self.divisor -= 1;
                } else {
                    self.quality = (self.quality + 4).min(Self::BEST);
                }
                debug!("more: quality {}, every {} refreshes", self.quality, self.divisor);
            }
        }
        self.restart(now);
    }
}

/// A frame the panel has accepted and not ended yet
struct InFlight {
    seq: u16,
    accepted: Duration,
}

/// What one read gave. Events are handled by the read itself.
enum Input {
    Nothing,
    Announced(AnnounceReply),
    State(State),
    Other,
}

/// What became of the newest picture
#[derive(PartialEq)]
enum Newest {
    Unknown,
    Shown,
    Lost,
}

pub struct JpegTransport<L> {
    /// `None` while the panel is unplugged
    link: Option<L>,
    connect: Connect<L>,
    encode: Encode,
    clock: Box<dyn Clock>,
    capabilities: Capabilities,
    refresh: Duration,
    jpeg: Vec<u8>,
    next_seq: u16,
    in_flight: VecDeque<InFlight>,
    newest: Newest,
    /// Number of the newest picture. `None`: the panel did not take it, so an event of an earlier
    /// frame says nothing about it.
    newest_seq: Option<u16>,
    /// Number of the newest event. Those up to it are old or came twice.
    last_event: u16,
    /// When the panel last said something about its frames, or was asked in vain
    last_news: Duration,
    rate: Rate,
    last_start: Duration,
    /// The stream screen was there already, or so the panel said: it was not asked for.
    screen_found: bool,
    /// When the stream screen was asked for
    screen_requested: Duration,
    /// No frame was accepted since then.
    screen_pending: bool,
    screen_left: bool,
    unplugged: Option<Duration>,
    last_attempt: Duration,
    /// Consecutive
    errors: u32,
    silences: u32,
    broken: u32,
    stuck: u32,
    /// Moments when the last frames were shown
    recent: VecDeque<Duration>,
    pub shown: u64,
    pub dropped: u64,
    pub failed: u64,
    pub lost_events: u64,
}

impl<L: PanelLink> JpegTransport<L> {
    /// `link` is a panel that has answered with `capabilities`.
    pub fn new(
        link: L,
        capabilities: Capabilities,
        connect: Connect<L>,
        encode: Encode,
        clock: Box<dyn Clock>,
    ) -> Result<Self> {
        let now = clock.now();
        let mut transport = Self {
            link: None,
            connect,
            encode,
            clock,
            capabilities,
            refresh: Duration::ZERO,
            jpeg: Vec::new(),
            next_seq: 0,
            in_flight: VecDeque::new(),
            newest: Newest::Unknown,
            newest_seq: None,
            last_event: 0,
            last_news: now,
            rate: Rate::new(now),
            last_start: now,
            screen_found: false,
            screen_requested: now,
            screen_pending: true,
            screen_left: false,
            unplugged: None,
            last_attempt: now,
            errors: 0,
            silences: 0,
            broken: 0,
            stuck: 0,
            recent: VecDeque::new(),
            shown: 0,
            dropped: 0,
            failed: 0,
            lost_events: 0,
        };
        transport.begin(link, capabilities).context("Could not start the JPEG stream")?;
        transport.wait_for_screen()?;
        Ok(transport)
    }

    /// Waits until the panel shows its stream screen, so that a video that starts afterwards misses
    /// nothing. The panel refuses a frame without data in any case, but tells whether that is because
    /// of the screen. If the time is not enough, the first frame gives the error.
    fn wait_for_screen(&mut self) -> Result<()> {
        while self.link.is_some() && self.clock.now() - self.screen_requested < SCREEN_TIMEOUT {
            let seq = self.next_seq;
            self.next_seq = seq.wrapping_add(1);
            self.write(&packet_announce(0, seq));
            let reason = self.wait_for(REPLY_TIMEOUT, |_, input| match input {
                Input::Announced(reply) if reply.seq == seq => Some(reply.reason),
                _ => None,
            })?;
            match reason {
                Some(Reason::SCREEN) => {
                    self.ask_for_screen();
                    self.clock.sleep(RETRY);
                }
                Some(_) => break,
                None => {}
            }
        }
        Ok(())
    }

    /// Shows the stream screen of a panel that was just opened.
    fn begin(&mut self, mut link: L, capabilities: Capabilities) -> Result<(), LcdError> {
        let refresh_mhz = match capabilities.refresh_mhz {
            // Outside this range it is not a refresh rate.
            mhz @ 10_000..=200_000 => mhz,
            _ => USUAL_REFRESH_MHZ,
        };
        // Events up to this number belong to an earlier stream, and so do the frames that
        // are still open. Their numbers are not used here, so their events fit no frame.
        let ledger = cancel_and_get_state(&mut link)?.ledger;
        link.write_report(&protocol::packet_sync())?;
        // The command builds the screen again when it is shown already: the picture turns black
        // and frames announced just after it are lost. All frames sent here are whole ones, so
        // the first one is good in both cases.
        let stream_screen = protocol::packet_set_mode(DisplayMode::FrameStream);
        let found = query_screen(&mut link)? == Some(stream_screen[2]);
        if !found {
            link.write_report(&stream_screen)?;
        }
        let now = self.clock.now();
        self.capabilities = capabilities;
        self.refresh = Duration::from_secs_f64(1e3 / f64::from(refresh_mhz));
        self.in_flight.clear();
        self.last_event = ledger.number;
        self.last_news = now;
        self.next_seq = ledger.last.wrapping_add(1);
        self.rate.restart(now);
        self.screen_found = found;
        self.screen_requested = now;
        self.screen_pending = true;
        (self.errors, self.silences, self.broken, self.stuck) = (0, 0, 0, 0);
        self.unplugged = None;
        self.link = Some(link);
        Ok(())
    }

    /// Asks for the stream screen after all if it was only the rest of an earlier stream: the panel
    /// tells the old screen for a moment after it was told to show another one.
    fn ask_for_screen(&mut self) {
        let Some(link) = self.link.as_mut().filter(|_| self.screen_found) else { return };
        let packet = protocol::packet_set_mode(DisplayMode::FrameStream);
        let result = match query_screen(link) {
            Ok(Some(screen)) if screen != packet[2] => link.write_report(&packet),
            Ok(_) => return,
            Err(e) => Err(e),
        };
        self.screen_found = false;
        self.screen_requested = self.clock.now();
        if let Err(e) = result {
            self.disconnected(e);
        }
    }

    /// Forgets the link after an error. The next frames try to connect again.
    fn disconnected(&mut self, error: LcdError) {
        warn!("Lost the panel: {error}. Trying to connect again");
        let now = self.clock.now();
        self.link = None;
        self.in_flight.clear();
        self.recent.clear();
        self.newest = Newest::Lost;
        self.unplugged = Some(now);
        self.last_attempt = now;
    }

    /// Returns whether the panel is there again.
    fn reconnect(&mut self) -> Result<bool> {
        let now = self.clock.now();
        if now - self.last_attempt < RECONNECT_INTERVAL {
            return Ok(false);
        }
        self.last_attempt = now;
        let result = (self.connect)().and_then(|mut link| Ok((query_support(&mut link)?, link)));
        match result {
            Ok((Support::Yes(capabilities), link)) => {
                check_capabilities(&capabilities).map_err(anyhow::Error::msg)?;
                match self.begin(link, capabilities) {
                    Ok(()) => return Ok(true),
                    Err(e) => debug!("Not yet: {e}"),
                }
            }
            Ok((Support::No, _)) => bail!("The panel came back with a firmware that has no JPEG stream"),
            Ok((Support::NoAnswer, _)) => debug!("The panel does not answer yet"),
            Err(e) => debug!("Not yet: {e}"),
        }
        if self.unplugged.is_some_and(|since| self.clock.now() - since > RECONNECT_TIMEOUT) {
            bail!("The panel was unplugged and did not come back at the same USB port");
        }
        Ok(false)
    }

    /// Reads one report if one comes in time.
    fn read(&mut self, timeout: Duration) -> Result<Input> {
        let Some(link) = &mut self.link else { return Ok(Input::Nothing) };
        Ok(match link.read_report(timeout) {
            Ok(None) => Input::Nothing,
            Ok(Some(report)) => match Message::parse(&report) {
                Some(Message::Announced(reply)) => Input::Announced(reply),
                Some(Message::State(state)) => Input::State(state),
                Some(Message::Event(event)) => {
                    self.on_event(event)?;
                    Input::Other
                }
                None => Input::Other,
            },
            Err(e) => {
                self.disconnected(e);
                Input::Nothing
            }
        })
    }

    /// Handles the reports that are already there.
    fn drain(&mut self) -> Result<()> {
        // Enough to catch up, and no endless loop with a panel that talks all the time
        for _ in 0..64 {
            if let Input::Nothing = self.read(Duration::ZERO)? {
                break;
            }
        }
        Ok(())
    }

    /// Reads until `pick` finds what it looks for.
    fn wait_for<T>(&mut self, timeout: Duration, pick: impl Fn(&Self, Input) -> Option<T>) -> Result<Option<T>> {
        let end = self.clock.now() + timeout;
        while self.link.is_some() {
            let left = end.saturating_sub(self.clock.now());
            if left.is_zero() {
                break;
            }
            let input = self.read(left)?;
            if let Some(found) = pick(self, input) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    fn write(&mut self, packet: &jpeg_stream::Report) {
        if let Some(Err(e)) = self.link.as_mut().map(|link| link.write_report(packet)) {
            self.disconnected(e);
        }
    }

    /// Asks which frames are open and ends the others. `None`: no answer, or no panel.
    fn ask_state(&mut self) -> Result<Option<Ledger>> {
        // An answer to an earlier question would be out of date.
        self.drain()?;
        let mut answer = None;
        for _ in 0..2 {
            self.write(&packet_state());
            answer = self.wait_for(REPLY_TIMEOUT, |_, input| match input {
                Input::State(state) => Some(state.ledger),
                _ => None,
            })?;
            if answer.is_some() {
                break;
            }
        }
        self.last_news = self.clock.now();
        let Some(ledger) = answer else {
            self.silences += 1;
            if self.link.is_some() && self.silences >= MAX_SILENCE {
                self.disconnected(LcdError::Panel("it does not answer".into()));
            }
            return Ok(None);
        };
        self.silences = 0;
        // Replies overtake events, and an event tells more.
        if is_after(ledger.number, self.last_event) {
            self.wait_for(LATE_EVENTS, |this, _| (!is_after(ledger.number, this.last_event)).then_some(()))?;
        }
        self.end_unreported(&ledger);
        Ok(Some(ledger))
    }

    /// Asks for the state when a frame is open for too long: the event of the newest frame
    /// may be lost, and no other event would show that.
    fn check_open(&mut self) -> Result<()> {
        let now = self.clock.now();
        let Some(frame) = self.in_flight.front() else { return Ok(()) };
        let seq = frame.seq;
        if self.link.is_none() || now.saturating_sub(frame.accepted.max(self.last_news)) < EVENT_TIMEOUT {
            return Ok(());
        }
        if self.ask_state()?.is_some_and(|ledger| ledger.open().contains(&seq)) {
            self.stuck += 1;
            if self.stuck >= MAX_STUCK {
                bail!("The panel accepted a frame but does not finish it");
            }
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<()> {
        self.drain()?;
        self.check_open()
    }

    /// Frames that ended without an event. How they ended is not known.
    fn end_unreported(&mut self, ledger: &Ledger) {
        let before = self.in_flight.len();
        let next = self.next_seq;
        self.in_flight.retain(|f| !ledger.has_ended(f.seq, next));
        let lost = before - self.in_flight.len();
        if lost > 0 {
            self.stuck = 0;
        }
        self.lost_events += lost as u64;
        self.rate.ended += lost as u32;
        if self.newest == Newest::Unknown && self.newest_seq.is_some_and(|seq| ledger.has_ended(seq, next)) {
            // Perhaps it was shown, but sending it once more does no harm.
            self.newest = Newest::Lost;
        }
    }

    fn on_event(&mut self, event: FrameEvent) -> Result<()> {
        if !is_after(event.ledger.number, self.last_event) {
            return Ok(());
        }
        self.last_event = event.ledger.number;
        self.last_news = self.clock.now();
        // Another number belongs to an earlier stream, or to a frame that was given up.
        if let Some(at) = self.in_flight.iter().position(|f| f.seq == event.seq) {
            self.in_flight.remove(at);
            self.stuck = 0;
            self.on_end(event)?;
        }
        self.end_unreported(&event.ledger);
        Ok(())
    }

    fn on_end(&mut self, event: FrameEvent) -> Result<()> {
        self.rate.ended += 1;
        let newest = self.newest_seq == Some(event.seq);
        match event.outcome {
            Outcome::Shown => {
                self.shown += 1;
                self.errors = 0;
                self.recent.push_back(self.clock.now());
                if newest {
                    self.newest = Newest::Shown;
                }
            }
            Outcome::Dropped => {
                self.dropped += 1;
                debug!("Frame {} dropped: {}", event.seq, event.reason);
                if newest {
                    self.newest = Newest::Lost;
                }
                if event.reason == Reason::SCREEN_LEFT {
                    // The stream screen of an earlier stream can take a frame before the
                    // panel changes to the one asked for.
                    if self.clock.now() - self.screen_requested < SCREEN_TIMEOUT {
                        self.screen_pending = true;
                    } else {
                        self.screen_left = true;
                        bail!("The panel left its stream screen: another program changed what it shows");
                    }
                }
            }
            Outcome::Error => {
                self.failed += 1;
                self.errors += 1;
                debug!("Frame {}: {}", event.seq, event.reason);
                if newest {
                    self.newest = Newest::Lost;
                }
                if self.errors >= MAX_FAILURES {
                    bail!("The panel could not decode {MAX_FAILURES} frames in a row: {}", event.reason);
                }
            }
        }
        Ok(())
    }

    /// Encodes `frame` to a size that fits in a buffer of the panel.
    fn encode(&mut self, frame: &[u8]) -> Result<()> {
        let limit = self.capabilities.buffer_size as usize;
        loop {
            (self.encode)(frame, self.rate.quality, &mut self.jpeg)?;
            if self.jpeg.len() <= limit {
                break;
            }
            if self.rate.quality <= 5 {
                bail!("A frame needs {} KB even with the lowest quality", self.jpeg.len() / 1024);
            }
            // The size grows faster than the quality at the upper end.
            self.rate.quality = (self.rate.quality - self.rate.quality / 5).max(5);
        }
        // The panel refuses anything shorter. Bytes after the end marker would be refused too,
        // but no 720x1280 frame is this small.
        debug_assert!(self.jpeg.len() >= jpeg_stream::MIN_LENGTH);
        Ok(())
    }

    /// Whether the panel takes the frame. If so, its data must follow.
    fn announce(&mut self, seq: u16) -> Result<bool> {
        self.write(&packet_announce(self.jpeg.len() as u32, seq));
        let reply = self.wait_for(REPLY_TIMEOUT, |_, input| match input {
            Input::Announced(reply) if reply.seq == seq => Some(reply),
            _ => None,
        })?;
        let Some(reply) = reply else {
            // Only the list tells: `last` is 0 both for frame 0 and for none.
            let ledger = self.ask_state()?;
            if ledger.is_none() {
                // If it was accepted, the panel must not wait for its data.
                self.write(&packet_cancel());
            }
            return Ok(ledger.is_some_and(|l| l.open().contains(&seq)) && self.link.is_some());
        };
        self.silences = 0;
        match (reply.status, reply.reason) {
            (ReplyStatus::Ok, _) => return Ok(true),
            (ReplyStatus::Unknown, _) => bail!("The firmware does not know the JPEG stream any more"),
            (ReplyStatus::Refused, Reason::SCREEN) => {
                if !self.screen_pending {
                    self.screen_left = true;
                    bail!("The panel left its stream screen: another program changed what it shows");
                }
                if self.clock.now() - self.screen_requested >= SCREEN_TIMEOUT {
                    bail!("The panel does not show its stream screen");
                }
                self.ask_for_screen();
            }
            (ReplyStatus::Refused | ReplyStatus::NotStarted, reason) => bail!("The panel refused a frame: {reason}"),
            // It accepted a frame, but neither that nor the cancellation came through.
            (ReplyStatus::Busy, Reason::RECEIVING) => self.write(&packet_cancel()),
            (ReplyStatus::Busy, reason) => debug!("Busy: {reason}"),
        }
        Ok(false)
    }

    fn try_send(&mut self, frame: &[u8]) -> Result<bool> {
        if self.link.is_none() && !self.reconnect()? {
            return Ok(false);
        }
        self.encode(frame)?;
        self.poll()?;
        let start = self.clock.now();
        self.last_start = start;
        // Never used twice, also when the frame is not accepted
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);
        if !self.announce(seq)? {
            return Ok(false);
        }
        if std::mem::take(&mut self.screen_pending) {
            self.rate.restart(self.clock.now());
        }
        self.in_flight.push_back(InFlight { seq, accepted: self.clock.now() });
        self.newest_seq = Some(seq);
        self.newest = Newest::Unknown;
        let Some(link) = &mut self.link else { return Ok(false) };
        match link.write_bulk(&self.jpeg, DATA_TIMEOUT) {
            Ok(written) if written == self.jpeg.len() => {}
            Ok(written) => {
                warn!("The panel took only {written} of {} bytes", self.jpeg.len());
                self.end_broken_transfer(seq)?;
                return Ok(false);
            }
            Err(e) => {
                self.disconnected(e);
                return Ok(false);
            }
        }
        self.broken = 0;
        self.rate.sent += 1;
        self.rate.transfer += self.clock.now() - start;
        Ok(true)
    }

    /// Makes sure that the panel does not wait for the rest of frame `seq` any more: it
    /// would take the next frame's data for it.
    fn end_broken_transfer(&mut self, seq: u16) -> Result<()> {
        self.broken += 1;
        if self.broken > 1 {
            // No accident: perhaps the link is too slow for this size.
            self.rate.quality = (self.rate.quality / 2).max(5);
        }
        self.write(&packet_cancel());
        self.ask_state()?;
        let open = self.in_flight.iter().any(|f| f.seq == seq);
        if self.link.is_some() && (open || self.broken >= MAX_BROKEN) {
            self.disconnected(LcdError::Panel("it does not take data".into()));
        }
        Ok(())
    }

    fn shown_fps(&self) -> f32 {
        let (Some(first), Some(last)) = (self.recent.front(), self.recent.back()) else { return 0.0 };
        let time = (*last - *first).as_secs_f32();
        if time > 0.0 { (self.recent.len() - 1) as f32 / time } else { 0.0 }
    }
}

/// Whether this program can use the stream, or why not
pub fn check_capabilities(c: &Capabilities) -> Result<(), String> {
    if c.version != jpeg_stream::VERSION {
        return Err(format!("its JPEG stream has version {}, this program knows version {} (update the older of the two)", c.version, jpeg_stream::VERSION));
    }
    if c.reason != Reason::NONE {
        return Err(format!("its JPEG stream cannot work: {}", c.reason));
    }
    if (u32::from(c.width), u32::from(c.height)) != (FRAME_WIDTH, FRAME_HEIGHT) || c.buffer_size < 0x4000 {
        return Err(format!("it wants {}x{} frames of at most {} bytes", c.width, c.height, c.buffer_size));
    }
    Ok(())
}

impl<L: PanelLink> FrameTransport for JpegTransport<L> {
    fn send(&mut self, frame: &[u8]) -> Result<Delivery> {
        if self.try_send(frame)? {
            return Ok(Delivery::Sent);
        }
        (self.newest, self.newest_seq) = (Newest::Lost, None);
        Ok(Delivery::Skipped)
    }

    /// Waits until the panel has a place for another frame. `settle` is not needed.
    fn wait_ready(&mut self, clock: &dyn Clock, _settle: Duration) -> Result<()> {
        if self.link.is_none() || self.newest == Newest::Lost {
            clock.sleep(RETRY);
        }
        let mut waited = false;
        while self.link.is_some() && self.in_flight.len() >= MAX_IN_FLIGHT {
            waited = true;
            self.read(Duration::from_millis(50))?;
            self.check_open()?;
        }
        self.rate.waited += u32::from(waited);
        if self.link.is_some() && self.rate.divisor > 1 {
            // A little less, so that the frame is there before the refresh and not after it
            let end = self.last_start + (self.refresh * self.rate.divisor).mul_f32(0.95);
            loop {
                let left = end.saturating_sub(self.clock.now());
                if left.is_zero() || self.link.is_none() {
                    break;
                }
                self.read(left.min(Duration::from_millis(50)))?;
            }
        }
        let now = self.clock.now();
        self.rate.update(now, self.refresh);
        while self.recent.front().is_some_and(|t| now - *t > Duration::from_secs(4)) {
            self.recent.pop_front();
        }
        Ok(())
    }

    fn picture_lost(&mut self) -> Result<bool> {
        self.poll()?;
        Ok(self.newest == Newest::Lost)
    }

    fn picture_pending(&mut self) -> Result<bool> {
        self.poll()?;
        Ok(self.newest == Newest::Unknown && self.newest_seq.is_some())
    }

    fn status(&self) -> Option<String> {
        if self.link.is_none() {
            return Some("panel unplugged, waiting for it".into());
        }
        Some(format!(
            "{:.1} fps on the panel | JPEG quality {}, {} KB | {} not shown, {} errors",
            self.shown_fps(),
            self.rate.quality,
            self.jpeg.len() / 1024,
            self.dropped,
            self.failed,
        ))
    }

    fn finish(&mut self) {
        self.write(&packet_cancel());
        // Leave alone what another program shows.
        if let (Some(link), false) = (&mut self.link, self.screen_left) {
            // No frame tells of a change after the last one, so ask. Before the first one the
            // panel may still be on its way to the stream screen.
            let own = protocol::packet_set_mode(DisplayMode::FrameStream)[2];
            if !self.screen_pending && matches!(query_screen(link), Ok(Some(screen)) if screen != own) {
                return;
            }
            let _ = link.write_report(&protocol::packet_sync());
            let _ = link.write_report(&protocol::packet_set_mode(DisplayMode::DefaultWallpaper(0)));
        }
    }
}

#[cfg(test)]
mod tests;
