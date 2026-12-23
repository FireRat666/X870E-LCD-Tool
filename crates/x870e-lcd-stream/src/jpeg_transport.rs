//! JPEG frames, for the custom firmware. The panel says when it shows each frame, so there
//! is no fixed wait, and quality and frame rate follow what the connection and the panel
//! can do.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tracing::{debug, warn};
use x870e_lcd_core::jpeg_stream::{
    self, packet_announce, packet_cancel, query_support, AnnounceReply, Capabilities, FrameEvent, Message,
    Outcome, PanelLink, Reason, ReplyStatus, Support,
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
/// A frame without an event after this time: the event was lost.
const EVENT_TIMEOUT: Duration = Duration::from_secs(1);
/// The panel needs a moment to show its stream screen.
const SCREEN_TIMEOUT: Duration = Duration::from_secs(3);
/// Wait after a frame the panel did not take
const RETRY: Duration = Duration::from_millis(20);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// This many bad frames or missing replies in a row are no accident.
const MAX_FAILURES: u32 = 10;
const MAX_SILENCE: u32 = 5;

/// Encodes a BGRA frame with a quality from 1 to 100.
pub type Encode = Box<dyn FnMut(&[u8], u8, &mut Vec<u8>) -> Result<()> + Send>;
pub type Connect<L> = Box<dyn FnMut() -> Result<L, LcdError> + Send>;

pub fn encode_frame(frame: &[u8], quality: u8, jpeg: &mut Vec<u8>) -> Result<()> {
    let size = (FRAME_WIDTH as u16, FRAME_HEIGHT as u16);
    x870e_lcd_core::encode_bgra_frame(frame, size, quality, jpeg).context("Could not encode a frame")
}

/// Chooses quality and frame rate: less quality first, then fewer frames; back in the
/// opposite order.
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
    /// Quality and frames per second before the quality went down because of the panel
    before: Option<(u8, f32)>,
}

impl Rate {
    const WINDOW: Duration = Duration::from_secs(1);
    const START: u8 = 85;
    const BEST: u8 = 92;
    const WORST: u8 = 40;
    const MAX_DIVISOR: u32 = 6;
    const MAX_PATIENCE: u32 = 64;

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
            before: None,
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
        if self.sent < 4 {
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
            let rate = self.ended as f32 / time.as_secs_f32();
            let (quality, old_rate) = *self.before.get_or_insert((self.quality, rate));
            // A link with time to spare is not the reason, and smaller frames may not help.
            let no_help = !slow_link && quality >= self.quality.saturating_add(20) && rate < 1.1 * old_rate;
            if no_help || failed_raise.is_some_and(|(_, frames)| frames) {
                self.divisor = (self.divisor + 1).min(Self::MAX_DIVISOR);
                self.quality = quality.max(self.quality);
                self.before = None;
            } else if self.quality > Self::WORST {
                self.quality = self.quality.saturating_sub(12).max(Self::WORST);
            } else {
                self.divisor = (self.divisor + 1).min(Self::MAX_DIVISOR);
                self.before = None;
            }
            debug!("less: quality {}, every {} refreshes", self.quality, self.divisor);
        } else {
            self.good_windows += 1;
            self.before = None;
            // Better quality costs time to send; fewer frames are only needed at the lowest.
            let room = self.divisor > 1 || self.quality < Self::BEST && transfer < interval.mul_f32(0.45);
            if room && self.good_windows >= self.patience {
                self.good_windows = 0;
                self.since_raise = Some((0, self.divisor > 1));
                if self.divisor > 1 {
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

struct InFlight {
    seq: u16,
    sent: Duration,
}

/// What became of the newest picture
#[derive(PartialEq)]
enum Newest {
    Unknown,
    Shown,
    Lost,
}

enum Announced {
    Accepted,
    /// Not taken now
    Skipped,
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
    newest_seq: u16,
    rate: Rate,
    last_start: Duration,
    /// When the stream screen was asked for, until the first frame is accepted
    screen_requested: Option<Duration>,
    screen_left: bool,
    unplugged: Option<Duration>,
    last_attempt: Duration,
    /// Consecutive
    errors: u32,
    silences: u32,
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
        first_seq: u16,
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
            next_seq: first_seq,
            in_flight: VecDeque::new(),
            newest: Newest::Unknown,
            newest_seq: first_seq,
            rate: Rate::new(now),
            last_start: now,
            screen_requested: None,
            screen_left: false,
            unplugged: None,
            last_attempt: now,
            errors: 0,
            silences: 0,
            recent: VecDeque::new(),
            shown: 0,
            dropped: 0,
            failed: 0,
            lost_events: 0,
        };
        transport.begin(link, capabilities).context("Could not start the JPEG stream")?;
        Ok(transport)
    }

    /// Shows the stream screen of a panel that was just opened.
    fn begin(&mut self, mut link: L, capabilities: Capabilities) -> Result<(), LcdError> {
        let refresh_mhz = match capabilities.refresh_mhz {
            // Outside this range it is not a refresh rate.
            mhz @ 10_000..=200_000 => mhz,
            _ => USUAL_REFRESH_MHZ,
        };
        // Frames of an earlier stream
        link.write_report(&packet_cancel())?;
        link.write_report(&protocol::packet_sync())?;
        link.write_report(&protocol::packet_set_mode(DisplayMode::FrameStream))?;
        let now = self.clock.now();
        self.capabilities = capabilities;
        self.refresh = Duration::from_secs_f64(1e3 / f64::from(refresh_mhz));
        self.in_flight.clear();
        self.rate.restart(now);
        self.screen_requested = Some(now);
        (self.errors, self.silences) = (0, 0);
        self.unplugged = None;
        self.link = Some(link);
        Ok(())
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
            bail!("The panel was unplugged and did not come back");
        }
        Ok(false)
    }

    /// Reads one report if one comes in time. Returns the reply to an announcement, if it
    /// was one. Events are handled here.
    fn read(&mut self, timeout: Duration) -> Result<Option<AnnounceReply>> {
        let Some(link) = &mut self.link else { return Ok(None) };
        match link.read_report(timeout) {
            Ok(None) => {}
            Ok(Some(report)) => match Message::parse(&report) {
                Some(Message::Announced(reply)) => return Ok(Some(reply)),
                Some(Message::Event(event)) => self.on_event(event)?,
                Some(Message::State(_)) | None => {}
            },
            Err(e) => self.disconnected(e),
        }
        self.expire();
        Ok(None)
    }

    /// Handles the reports that are already there.
    fn poll(&mut self) -> Result<()> {
        // Enough to catch up, and no endless loop with a panel that talks all the time
        for _ in 0..16 {
            let (before, link) = (self.in_flight.len(), self.link.is_some());
            if before == 0 || !link {
                break;
            }
            self.read(Duration::ZERO)?;
            if self.in_flight.len() == before {
                break;
            }
        }
        Ok(())
    }

    fn on_event(&mut self, event: FrameEvent) -> Result<()> {
        // Other numbers belong to a frame that was given up, or to an earlier stream.
        let Some(at) = self.in_flight.iter().position(|f| f.seq == event.seq) else { return Ok(()) };
        self.in_flight.remove(at);
        self.rate.ended += 1;
        let newest = event.seq == self.newest_seq;
        match event.outcome {
            Outcome::Shown => {
                // The panel shows whole frames in order, so the ones before are done too.
                self.lost_events += at as u64;
                self.rate.ended += at as u32;
                self.in_flight.drain(..at);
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
                if event.reason == Reason::SCREEN_LEFT && self.screen_requested.is_none() {
                    self.screen_left = true;
                    bail!("The panel left its stream screen: another program changed what it shows");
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

    /// Gives up waiting for events that must have been lost.
    fn expire(&mut self) {
        let now = self.clock.now();
        while self.in_flight.front().is_some_and(|f| now - f.sent > EVENT_TIMEOUT) {
            let frame = self.in_flight.pop_front().unwrap();
            self.lost_events += 1;
            if frame.seq == self.newest_seq {
                // Perhaps it was shown, but sending it once more does no harm.
                self.newest = Newest::Lost;
            }
        }
    }

    fn cancel(&mut self) {
        if let Some(Err(e)) = self.link.as_mut().map(|link| link.write_report(&packet_cancel())) {
            self.disconnected(e);
        }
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

    fn announce(&mut self, seq: u16) -> Result<Announced> {
        let packet = packet_announce(self.jpeg.len() as u32, seq);
        let Some(link) = &mut self.link else { return Ok(Announced::Skipped) };
        if let Err(e) = link.write_report(&packet) {
            self.disconnected(e);
            return Ok(Announced::Skipped);
        }
        let end = self.clock.now() + REPLY_TIMEOUT;
        let reply = loop {
            let left = end.saturating_sub(self.clock.now());
            if left.is_zero() {
                break None;
            }
            match self.read(left)? {
                Some(reply) if reply.seq == seq => break Some(reply),
                _ if self.link.is_none() => return Ok(Announced::Skipped),
                _ => {}
            }
        };
        let Some(reply) = reply else {
            self.silences += 1;
            self.cancel();
            if self.silences >= MAX_SILENCE {
                self.disconnected(LcdError::Panel("it does not answer".into()));
            }
            return Ok(Announced::Skipped);
        };
        self.silences = 0;
        match (reply.status, reply.reason) {
            (ReplyStatus::Ok, _) => {
                if self.screen_requested.take().is_some() {
                    self.rate.restart(self.clock.now());
                }
                return Ok(Announced::Accepted);
            }
            (ReplyStatus::Unknown, _) => bail!("The firmware does not know the JPEG stream any more"),
            (ReplyStatus::Refused, Reason::SCREEN) => match self.screen_requested {
                Some(since) if self.clock.now() - since < SCREEN_TIMEOUT => {}
                Some(_) => bail!("The panel does not show its stream screen"),
                None => {
                    self.screen_left = true;
                    bail!("The panel left its stream screen: another program changed what it shows");
                }
            },
            (ReplyStatus::Refused | ReplyStatus::NotStarted, reason) => bail!("The panel refused a frame: {reason}"),
            // Only after a frame whose data did not arrive completely
            (ReplyStatus::Busy, Reason::RECEIVING) => self.cancel(),
            (ReplyStatus::Busy, reason) => debug!("Busy: {reason}"),
        }
        Ok(Announced::Skipped)
    }

    fn try_send(&mut self, frame: &[u8]) -> Result<bool> {
        if self.link.is_none() && !self.reconnect()? {
            return Ok(false);
        }
        self.encode(frame)?;
        self.poll()?;
        let start = self.clock.now();
        self.last_start = start;
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);
        if let Announced::Skipped = self.announce(seq)? {
            return Ok(false);
        }
        let Some(link) = &mut self.link else { return Ok(false) };
        match link.write_bulk(&self.jpeg, DATA_TIMEOUT) {
            Ok(written) if written == self.jpeg.len() => {}
            Ok(written) => {
                warn!("The panel took only {written} of {} bytes", self.jpeg.len());
                self.silences += 1;
                self.cancel();
                if self.silences >= MAX_SILENCE {
                    self.disconnected(LcdError::Panel("it does not take data".into()));
                }
                return Ok(false);
            }
            Err(e) => {
                self.disconnected(e);
                return Ok(false);
            }
        }
        let now = self.clock.now();
        self.in_flight.push_back(InFlight { seq, sent: now });
        self.newest_seq = seq;
        self.newest = Newest::Unknown;
        self.rate.sent += 1;
        self.rate.transfer += now - start;
        Ok(true)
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
        self.newest = Newest::Lost;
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
        self.cancel();
        // Leave alone what another program shows.
        if let (Some(link), false) = (&mut self.link, self.screen_left) {
            let _ = link.write_report(&protocol::packet_sync());
            let _ = link.write_report(&protocol::packet_set_mode(DisplayMode::DefaultWallpaper(0)));
        }
    }
}

#[cfg(test)]
mod tests;
