use super::*;
use crate::clock::fake::FakeClock;
use crate::playback::{FrameDecoder, FrameTime, RawPipe};
use crate::transport::mock::{Log, MockTransport};

const FRAME: usize = 8;

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn number(frame: &[u8]) -> u64 {
    u64::from_le_bytes(frame.try_into().unwrap())
}

/// A video whose frames contain their number
struct TestVideo {
    clock: FakeClock,
    fps: u64,
    length: u64,
    decode: Duration,
    seekable: bool,
    next: u64,
}

impl FrameDecoder for TestVideo {
    fn read(&mut self, frame: &mut [u8]) -> Result<Option<FrameTime>> {
        self.clock.sleep(self.decode);
        if self.next >= self.length {
            return Ok(None);
        }
        frame.copy_from_slice(&self.next.to_le_bytes());
        self.next += 1;
        Ok(Some(FrameTime::At(Duration::from_secs(self.next - 1) / self.fps as u32)))
    }

    fn seek(&mut self, position: Duration) -> Result<bool> {
        if self.seekable {
            self.next = (position.as_secs_f64() * self.fps as f64).round() as u64;
        }
        Ok(self.seekable)
    }
}

struct Panel {
    clock: FakeClock,
    transfer: u64,
    settle: u64,
    seconds: u64,
}

impl Panel {
    /// A panel at 2.5 frames per second
    fn slow() -> Self {
        Self { clock: FakeClock::new(), transfer: 200, settle: 200, seconds: 10 }
    }

    /// Plays a video. The fake clock counts its decoder as the thread it runs in.
    fn video(&self, fps: u64, length: u64, decode: Duration, seekable: bool) -> Playback {
        // The thread's own clock is made in `start`, so the decoder shares it.
        let thread = self.clock.thread_clock();
        let video = TestVideo { clock: thread.clone(), fps, length, decode, seekable, next: 0 };
        Playback::start(video, FRAME, &SharedThread(thread))
    }

    fn run(&self, source: &mut dyn FrameSource) -> (StreamerStats, Vec<(Duration, Vec<u8>)>, Result<()>) {
        let log = Arc::new(Mutex::new(Log::default()));
        let mut transport =
            MockTransport { clock: Box::new(self.clock.clone()), transfer: ms(self.transfer), fail_after: None, log: log.clone() };
        let stats = StreamerStats::new(self.settle);
        let mut timed = Timed { source, clock: self.clock.clone(), end: Duration::from_secs(self.seconds) };
        let result = stream(&mut timed, &mut transport, &self.clock, &stats, FRAME, |_| {});
        let sent = std::mem::take(&mut log.lock().unwrap().sent);
        (stats, sent, result)
    }
}

/// Gives a new thread a clock that is already counted.
struct SharedThread(FakeClock);

impl Clock for SharedThread {
    fn now(&self) -> Duration {
        self.0.now()
    }
    fn sleep(&self, time: Duration) {
        self.0.sleep(time);
    }
    fn for_thread(&self) -> Box<dyn Clock> {
        Box::new(self.0.clone())
    }
}

/// Ends the stream after some time.
struct Timed<'a> {
    source: &'a mut dyn FrameSource,
    clock: FakeClock,
    end: Duration,
}

impl FrameSource for Timed<'_> {
    fn newest(&mut self, frame: &mut Vec<u8>, stats: &StreamerStats) -> Result<Taken> {
        if self.clock.now() >= self.end {
            return Ok(Taken::End);
        }
        self.source.newest(frame, stats)
    }
}

/// How far each sent frame was behind the video's time
fn delays(sent: &[(Duration, Vec<u8>)], fps: u64) -> Vec<Duration> {
    sent.iter().map(|(at, frame)| at.abs_diff(ms(number(frame) * 1000 / fps))).collect()
}

#[test]
fn fast_video_on_a_slow_link_keeps_real_time() {
    let panel = Panel::slow();
    let mut video = panel.video(60, u64::MAX, Duration::ZERO, true);
    let (stats, sent, result) = panel.run(&mut video);
    result.unwrap();
    println!("60 fps on 2.5 fps: {}", stats.summary());
    assert!((24..=26).contains(&sent.len()), "{}", sent.len());
    // At most one frame of the source and one poll old
    let worst = delays(&sent, 60).into_iter().max().unwrap();
    println!("largest delay {worst:?}");
    assert!(worst <= ms(25), "{worst:?}");
    let dropped = stats.dropped.load(Ordering::Relaxed);
    // Every frame of the video was either sent or dropped.
    assert_eq!(dropped + sent.len() as u64, number(&sent.last().unwrap().1) + 1);
    assert!((stats.fps() - 2.5).abs() < 0.05, "{}", stats.fps());
    assert!((stats.max_fps().unwrap() - 2.5).abs() < 0.05);
    assert_eq!(stats.transfer().as_millis(), 200);
}

#[test]
fn a_fast_link_gets_every_frame_once() {
    let panel = Panel { transfer: 5, settle: 5, ..Panel::slow() };
    let mut video = panel.video(10, u64::MAX, Duration::ZERO, true);
    let (stats, sent, _) = panel.run(&mut video);
    println!("10 fps on 100 fps: {}", stats.summary());
    let numbers: Vec<u64> = sent.iter().map(|(_, f)| number(f)).collect();
    assert_eq!(numbers, (0..numbers.len() as u64).collect::<Vec<_>>());
    assert!((99..=101).contains(&numbers.len()));
    assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
}

#[test]
fn a_slow_decoder_jumps_ahead() {
    // Needs 50 ms for each frame of 33 ms
    let panel = Panel { transfer: 20, settle: 0, seconds: 30, ..Panel::slow() };
    let mut video = panel.video(30, u64::MAX, ms(50), true);
    let (stats, sent, _) = panel.run(&mut video);
    println!("30 fps from a 20 fps decoder: {}", stats.summary());
    let worst = delays(&sent, 30).into_iter().max().unwrap();
    println!("largest delay {worst:?}");
    assert!(worst < ms(1200), "{worst:?}");
    assert!(sent.windows(2).all(|w| number(&w[0].1) < number(&w[1].1)));
    assert!(stats.dropped.load(Ordering::Relaxed) > 200);
}

#[test]
fn the_frames_of_a_jump_are_counted_exactly() {
    let panel = Panel::slow();
    let video = panel.video(30, u64::MAX, ms(50), true);
    let (mut frame, mut taken) = (vec![0; FRAME], 0);
    let mut too_many = Vec::new();
    while panel.clock.now() < ms(30_000) {
        panel.clock.sleep(ms(5));
        if video.take(&mut frame).unwrap() == Taken::Frame {
            taken += 1;
            too_many.push((video.dropped() + taken) as i64 - number(&frame) as i64 - 1);
        }
    }
    // A jump is counted when it begins, so the frame before it has them already.
    let jumps = too_many.iter().filter(|n| **n != 0).count();
    assert!((5..60).contains(&jumps), "{too_many:?}");
    assert!(too_many.iter().all(|n| *n == 0 || *n > 5), "{too_many:?}");
}

#[test]
fn the_last_frame_is_shown_and_then_the_stream_ends() {
    let panel = Panel::slow();
    let mut video = panel.video(60, 90, Duration::ZERO, true);
    let (_, sent, result) = panel.run(&mut video);
    result.unwrap();
    assert_eq!(number(&sent.last().unwrap().1), 89);
    assert!(panel.clock.now() < ms(2100), "{:?}", panel.clock.now());
}

#[test]
fn the_last_frame_has_its_full_time() {
    let panel = Panel::slow();
    let video = panel.video(2, 3, Duration::ZERO, true);
    let mut frame = vec![0; FRAME];
    // The frames are due after 0, 500 and 1000 ms.
    panel.clock.sleep(ms(1400));
    assert_eq!(video.take(&mut frame).unwrap(), Taken::Frame);
    assert_eq!((number(&frame), video.take(&mut frame).unwrap()), (2, Taken::Nothing));
    panel.clock.sleep(ms(200));
    assert_eq!(video.take(&mut frame).unwrap(), Taken::End);
}

#[test]
fn seek_pause_and_restart_after_the_end() {
    let panel = Panel::slow();
    let video = panel.video(10, 50, Duration::ZERO, true);
    let mut frame = vec![0; FRAME];
    let mut newest = |wait: u64| {
        panel.clock.sleep(ms(wait));
        video.take(&mut frame).unwrap().eq(&Taken::Frame).then(|| number(&frame))
    };
    assert_eq!(newest(1050), Some(10));
    video.set_paused(true);
    newest(100);
    assert_eq!(newest(5000), None);
    // Still paused: shows the picture there and stays.
    video.seek(ms(3000));
    assert_eq!(newest(500), Some(30));
    assert_eq!(newest(500), None);
    assert_eq!(video.position(), ms(3000));
    // Goes on from there without catching up.
    video.set_paused(false);
    let after = newest(550).unwrap();
    assert!((35..=36).contains(&after), "{after}");
    newest(5000);
    assert!(video.ended());
    video.seek(Duration::ZERO);
    assert!(!video.ended());
    let again = newest(550).unwrap();
    assert!((4..=5).contains(&again), "{again}");
}

/// Input for a pipe that writes a frame every `interval`
struct TestPipe {
    clock: FakeClock,
    interval: Duration,
    next: u64,
    length: u64,
}

impl std::io::Read for TestPipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.next == self.length {
            return Ok(0);
        }
        self.clock.sleep(self.interval);
        buf.copy_from_slice(&self.next.to_le_bytes());
        self.next += 1;
        Ok(buf.len())
    }
}

fn pipe(panel: &Panel, interval: Duration, length: u64, fps: Option<f64>) -> Playback {
    let thread = panel.clock.thread_clock();
    let input = TestPipe { clock: thread.clone(), interval, next: 0, length };
    Playback::start(RawPipe { input, fps, frames: 0 }, FRAME, &SharedThread(thread))
}

#[test]
fn a_pipe_that_keeps_the_time_shows_the_newest_frame() {
    let panel = Panel::slow();
    let mut source = pipe(&panel, ms(20), 400, None);
    let (stats, sent, result) = panel.run(&mut source);
    result.unwrap();
    // Frame n arrives at (n + 1) * 20 ms.
    for (at, frame) in &sent[1..sent.len() - 1] {
        assert!(at.abs_diff(ms(20 * (number(frame) + 1))) <= ms(25), "{at:?} {}", number(frame));
    }
    assert_eq!(number(&sent.last().unwrap().1), 399);
    assert_eq!(stats.dropped.load(Ordering::Relaxed) + sent.len() as u64, 400);
}

#[test]
fn a_pipe_with_a_frame_rate_is_not_played_too_fast() {
    let panel = Panel::slow();
    let mut source = pipe(&panel, Duration::ZERO, u64::MAX, Some(50.0));
    let (_, sent, _) = panel.run(&mut source);
    assert!(delays(&sent, 50).into_iter().max().unwrap() <= ms(25));
}

#[test]
fn a_limit_of_the_frame_rate_is_kept_and_can_be_lifted() {
    let clock = FakeClock::new();
    let log = Arc::new(Mutex::new(Log::default()));
    let mut transport =
        MockTransport { clock: Box::new(clock.clone()), transfer: ms(10), fail_after: None, log: log.clone() };
    let stats = StreamerStats::new(0);
    stats.max_fps.store(5, Ordering::Relaxed);
    let mut count = 0u64;
    let mut source = |frame: &mut Vec<u8>, stats: &StreamerStats| {
        count += 1;
        if count == 11 {
            stats.max_fps.store(0, Ordering::Relaxed);
        }
        frame.copy_from_slice(&count.to_le_bytes());
        Ok(if count > 20 { Taken::End } else { Taken::Frame })
    };
    stream(&mut source, &mut transport, &clock, &stats, FRAME, |_| {}).unwrap();

    let log = log.lock().unwrap();
    let gaps: Vec<_> = log.sent.windows(2).map(|w| w[1].0 - w[0].0).collect();
    assert_eq!(gaps[..10], [ms(200); 10]);
    assert_eq!(gaps[10..], [ms(10); 9]);
}

/// A panel that never shows the picture
struct Lossy(FakeClock, Vec<Duration>);

impl FrameTransport for Lossy {
    fn send(&mut self, _: &[u8]) -> Result<Delivery> {
        self.1.push(self.0.now());
        self.0.sleep(ms(10));
        Ok(Delivery::Sent)
    }
    fn wait_ready(&mut self, _: &dyn Clock, _: Duration) -> Result<()> {
        Ok(())
    }
    fn picture_lost(&mut self) -> Result<bool> {
        Ok(true)
    }
    fn finish(&mut self) {}
}

/// A panel whose report that the first picture is lost arrives with the question of this number
struct LateReport {
    clock: FakeClock,
    sent: u32,
    questions: u32,
    arrives: u32,
}

impl LateReport {
    fn arrived(&mut self) -> bool {
        self.questions += 1;
        self.questions >= self.arrives
    }
}

impl FrameTransport for LateReport {
    fn send(&mut self, _: &[u8]) -> Result<Delivery> {
        self.sent += 1;
        self.clock.sleep(ms(10));
        Ok(Delivery::Sent)
    }
    fn wait_ready(&mut self, _: &dyn Clock, _: Duration) -> Result<()> {
        Ok(())
    }
    fn picture_lost(&mut self) -> Result<bool> {
        Ok(self.arrived() && self.sent == 1)
    }
    fn picture_pending(&mut self) -> Result<bool> {
        Ok(!self.arrived() && self.sent == 1)
    }
    fn finish(&mut self) {}
}

#[test]
fn a_report_between_two_questions_is_not_missed() {
    for arrives in 1..=8 {
        let clock = FakeClock::new();
        let mut panel = LateReport { clock: clock.clone(), sent: 0, questions: 0, arrives };
        let mut count = 0;
        let mut source = |_: &mut Vec<u8>, _: &StreamerStats| {
            count += 1;
            Ok(if count > 1 { Taken::End } else { Taken::Frame })
        };
        stream(&mut source, &mut panel, &clock, &StreamerStats::new(0), FRAME, |_| {}).unwrap();
        assert_eq!(panel.sent, 2, "report at question {arrives}");
        assert!(clock.now() < FLUSH);
    }
}

#[test]
fn the_last_picture_is_repeated_within_the_limit() {
    let clock = FakeClock::new();
    let mut panel = Lossy(clock.clone(), vec![]);
    let stats = StreamerStats::new(0);
    stats.max_fps.store(1, Ordering::Relaxed);
    let mut count = 0;
    let mut source = |_: &mut Vec<u8>, _: &StreamerStats| {
        count += 1;
        Ok(if count > 1 { Taken::End } else { Taken::Frame })
    };
    stream(&mut source, &mut panel, &clock, &stats, FRAME, |_| {}).unwrap();
    assert_eq!(panel.1, [0, 1000, 2000, 3000, 4000].map(ms));
    assert_eq!(clock.now(), ms(1000) + FLUSH);
}

#[test]
fn every_frame_of_a_test_pattern_is_another_picture() {
    for pattern in ["vertical-split", "colorbars", "gradient"] {
        let mut frames = [vec![0; FRAME_RAW_SIZE], vec![0; FRAME_RAW_SIZE]];
        for (number, frame) in frames.iter_mut().enumerate() {
            crate::renderer::render_pattern(pattern, 1000 + number as u32, frame);
        }
        assert!(frames[0] != frames[1], "{pattern} would be sent only once");
    }
}

#[test]
fn a_test_pattern_covers_the_whole_picture() {
    let _font = crate::font::test_guard();
    for pattern in ["vertical-split", "colorbars", "gradient", "other"] {
        let mut frames = [vec![0; FRAME_RAW_SIZE], vec![0x55; FRAME_RAW_SIZE]];
        for frame in &mut frames {
            crate::renderer::render_pattern(pattern, 1, frame);
        }
        assert!(frames[0] == frames[1], "{pattern} leaves something of the picture before");
    }
}

#[test]
fn an_unchanged_picture_is_only_refreshed() {
    let panel = Panel { seconds: 100, ..Panel::slow() };
    let mut still = |frame: &mut Vec<u8>, _: &StreamerStats| {
        frame.fill(7);
        Ok(Taken::Frame)
    };
    let (stats, sent, _) = panel.run(&mut still);
    println!("still picture for 100 s: {}", stats.summary());
    assert_eq!(sent.len(), 4);
    assert!(stats.unchanged.load(Ordering::Relaxed) > 1000);

    // The same for a source that says it has nothing new
    let panel = Panel { seconds: 100, ..Panel::slow() };
    let mut first = true;
    let mut once = |frame: &mut Vec<u8>, _: &StreamerStats| {
        frame.fill(if std::mem::take(&mut first) { 7 } else { 0 });
        Ok(if frame[0] == 7 { Taken::Frame } else { Taken::Nothing })
    };
    let (_, sent, _) = panel.run(&mut once);
    assert_eq!(sent.len(), 4);
    assert!(sent.iter().all(|(_, frame)| frame[0] == 7));
}

#[test]
fn a_change_after_a_still_picture_is_sent_soon() {
    let panel = Panel::slow();
    let clock = panel.clock.clone();
    let mut source = move |frame: &mut Vec<u8>, _: &StreamerStats| {
        frame.fill(u8::from(clock.now() >= ms(5000)));
        Ok(Taken::Frame)
    };
    let (_, sent, _) = panel.run(&mut source);
    assert_eq!(sent.len(), 2);
    assert!(sent[1].0 - ms(5000) <= POLL_UNCHANGED);
}

#[test]
fn errors_of_the_link_and_the_source_end_the_stream() {
    let clock = FakeClock::new();
    let log = Arc::new(Mutex::new(Log::default()));
    let mut transport = MockTransport { clock: Box::new(clock.clone()), transfer: ms(1), fail_after: Some(3), log: log.clone() };
    let mut count = 0u8;
    let mut source = |frame: &mut Vec<u8>, _: &StreamerStats| {
        count += 1;
        frame.fill(count);
        Ok(Taken::Frame)
    };
    let error = stream(&mut source, &mut transport, &clock, &StreamerStats::new(0), FRAME, |_| {}).unwrap_err();
    assert_eq!(error.to_string(), "unplugged");
    assert_eq!(log.lock().unwrap().sent.len(), 3);

    let mut broken = |_: &mut Vec<u8>, _: &StreamerStats| Err(anyhow::anyhow!("no video"));
    let (_, sent, result) = Panel::slow().run(&mut broken);
    assert_eq!(result.unwrap_err().to_string(), "no video");
    assert!(sent.is_empty());
}

#[test]
fn a_source_that_cannot_start_gives_the_panel_back() {
    let log = Arc::new(Mutex::new(Log::default()));
    let clock = Box::new(FakeClock::new());
    let transport = MockTransport { clock, transfer: ms(1), fail_after: None, log: log.clone() };
    let play = || Err(anyhow::anyhow!("no ffmpeg"));
    let result = start_playback_to(Box::new(transport), Mode::Jpeg, play, Sending::default());
    assert_eq!(result.err().unwrap().to_string(), "no ffmpeg");
    assert_eq!(log.lock().unwrap().finished, 1);
}

/// The real decoder and clock with frames of full size, without a panel. Needs ffmpeg:
/// `cargo test -- --ignored`.
#[test]
#[ignore]
fn real_video_on_a_slow_link_keeps_real_time() {
    let file = std::env::temp_dir().join(format!("x870e-lcd-stream-link-{}.mp4", std::process::id()));
    let made = std::process::Command::new("ffmpeg")
        .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=1080x1920:rate=60:duration=8"])
        .arg(&file)
        .status();
    assert!(made.unwrap().success());
    let clock = SystemClock::new();
    let config = crate::media::MediaConfig { loop_media: false, ..Default::default() };
    let mut video = crate::video::play_file(&file, &config, &clock).unwrap();
    let mut transport =
        MockTransport { clock: Box::new(clock), transfer: ms(150), fail_after: None, log: Arc::default() };
    let stats = StreamerStats::new(DEFAULT_PACING_MS);
    let started = Mutex::new(None);
    stream(&mut video, &mut transport, &clock, &stats, FRAME_RAW_SIZE, |_| {
        started.lock().unwrap().get_or_insert(clock.now());
    })
    .unwrap();
    let played = clock.now() - started.lock().unwrap().unwrap();
    std::fs::remove_file(file).unwrap();
    println!("8 s of 60 fps video took {played:?}: {}", stats.summary());
    assert!(played.abs_diff(Duration::from_secs(8)) < ms(800));
}
