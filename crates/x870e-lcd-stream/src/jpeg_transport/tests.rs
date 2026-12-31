use super::*;
use x870e_lcd_core::jpeg_stream::ReportLink;
use crate::panel_model::{ms, Firmware, Model, Panel};
use crate::playback::Taken;
use crate::streamer::{stream, StreamerStats};
use crate::transport::{choose_mode, Mode};

/// Size of the test frames. They contain their number and, as JPEG, are as large as a real
/// frame of that quality could be.
const FRAME: usize = 8;

fn test_encoder(largest: usize) -> Encode {
    Box::new(move |frame, quality, jpeg| {
        jpeg.clear();
        jpeg.extend([0xff, 0xd8]);
        jpeg.extend(frame);
        jpeg.push(quality);
        jpeg.resize(largest * usize::from(quality) / 100 - 2, 0);
        jpeg.extend([0xff, 0xd9]);
        Ok(())
    })
}

fn number(data: &[u8]) -> u64 {
    u64::from_le_bytes(data[2..10].try_into().unwrap())
}

struct Run {
    stats: StreamerStats,
    transport: JpegTransport<crate::panel_model::ModelLink>,
    result: Result<()>,
}

/// Streams a video of `fps` that is always asked for the frame of this moment.
fn play(panel: &Panel, fps: u64, seconds: u64, largest: usize) -> Run {
    play_limited(panel, fps, seconds, largest, 0)
}

fn play_limited(panel: &Panel, fps: u64, seconds: u64, largest: usize, max_fps: u32) -> Run {
    let mut link = panel.connect().unwrap();
    let (mode, capabilities) = choose_mode(&mut link).unwrap();
    assert_eq!(mode, Mode::Jpeg);
    let again = panel.clone();
    let mut transport = JpegTransport::new(
        link,
        capabilities.unwrap(),
        Box::new(move || again.connect()),
        test_encoder(largest),
        Box::new(panel.clock.clone()),
    )
    .unwrap();
    let stats = StreamerStats::new(250);
    stats.max_fps.store(max_fps, std::sync::atomic::Ordering::Relaxed);
    let (clock, mut last) = (panel.clock.clone(), None);
    let mut source = move |frame: &mut Vec<u8>, _: &StreamerStats| {
        let now = clock.now();
        if now >= Duration::from_secs(seconds) {
            return Ok(Taken::End);
        }
        let number = now.as_micros() as u64 * fps / 1_000_000;
        if last.replace(number) == Some(number) {
            return Ok(Taken::Nothing);
        }
        frame.copy_from_slice(&number.to_le_bytes());
        Ok(Taken::Frame)
    };
    let result = stream(&mut source, &mut transport, &panel.clock, &stats, FRAME, |_| {});
    transport.finish();
    let model = panel.model.lock().unwrap();
    println!("{} | {} shown, most in flight {}", stats.summary(), model.shown.len(), model.most_open_frames);
    drop(model);
    Run { stats, transport, result }
}

/// Frames shown per second in this part of the run
fn rate(model: &Model, from: u64, to: u64) -> f64 {
    let (from, to) = (Duration::from_secs(from), Duration::from_secs(to));
    let n = model.shown.iter().filter(|(at, _)| (from..to).contains(at)).count();
    n as f64 / (to - from).as_secs_f64()
}

/// The longest time a shown frame was behind the video
fn worst_delay(model: &Model, fps: u64) -> Duration {
    model.shown.iter().map(|(at, data)| at.saturating_sub(ms(number(data) * 1000 / fps))).max().unwrap()
}

#[test]
fn a_30_fps_video_plays_at_the_refresh_rate() {
    let panel = Panel::new(|_| ());
    let run = play(&panel, 30, 20, 250_000);
    run.result.unwrap();
    let model = panel.model.lock().unwrap();
    assert!(rate(&model, 2, 20) > 29.0, "{}", rate(&model, 2, 20));
    assert!(worst_delay(&model, 30) < ms(150));
    assert!(model.most_open_frames <= 2);
    assert!(run.transport.rate.quality >= Rate::START);
    assert_eq!(run.transport.failed + run.transport.lost_events, 0);
    assert!(!run.stats.summary().contains("wait"), "the fixed wait is not used");
    assert_eq!(model.modes, [[0x51, 0x20, 0], [0x51, 0x11, 0]], "stream screen, at the end the wallpaper");
}

#[test]
fn a_60_fps_video_is_limited_to_the_refresh_rate_in_real_time() {
    let panel = Panel::new(|_| ());
    play(&panel, 60, 20, 250_000).result.unwrap();
    let model = panel.model.lock().unwrap();
    assert!(rate(&model, 2, 20) > 29.0);
    assert!(worst_delay(&model, 60) < ms(150));
}

#[test]
fn a_low_limit_of_the_frame_rate_is_no_silence_of_the_panel() {
    for max_fps in [1, 10] {
        let panel = Panel::new(|_| ());
        let run = play_limited(&panel, 30, 30, 250_000, max_fps);
        run.result.unwrap();
        assert_eq!(run.transport.failed + run.transport.lost_events, 0);
        let model = panel.model.lock().unwrap();
        let got = rate(&model, 2, 28);
        assert!((f64::from(max_fps) * 0.9..f64::from(max_fps) * 1.05).contains(&got), "{got}");
        assert!(worst_delay(&model, 30) < ms(150), "the newest frame is taken after the wait");
    }
}

#[test]
fn a_slow_link_gets_less_quality_before_fewer_frames() {
    // 450 KB would need 60 ms.
    let panel = Panel::new(|m| m.link_speed = 7_000);
    let run = play(&panel, 30, 60, 450_000);
    run.result.unwrap();
    let model = panel.model.lock().unwrap();
    assert!(rate(&model, 20, 60) > 27.0, "{}", rate(&model, 20, 60));
    assert!((Rate::WORST..Rate::START).contains(&run.transport.rate.quality));
    assert_eq!(run.transport.rate.divisor, 1);
    assert!(worst_delay(&model, 30) < ms(300));
}

#[test]
fn a_link_for_less_than_four_frames_a_second_gets_less_quality() {
    // 212 KB need 425 ms.
    let panel = Panel::new(|m| m.link_speed = 500);
    let run = play(&panel, 30, 30, 250_000);
    run.result.unwrap();
    assert_eq!(run.transport.rate.quality, Rate::WORST);
    assert!(rate(&panel.model.lock().unwrap(), 20, 30) > 4.0);

    // The same link has time enough for one frame per second.
    let panel = Panel::new(|m| m.link_speed = 500);
    let run = play_limited(&panel, 30, 30, 250_000, 1);
    run.result.unwrap();
    assert_eq!(run.transport.rate.quality, Rate::START);
}

#[test]
fn a_slow_decoder_gets_fewer_frames_without_delay() {
    let panel = Panel::new(|m| m.decode = ms(50));
    let run = play(&panel, 30, 60, 250_000);
    run.result.unwrap();
    let model = panel.model.lock().unwrap();
    // Every second refresh
    let got = rate(&model, 20, 60);
    assert!((13.0..15.1).contains(&got), "{got}");
    assert!(run.transport.rate.divisor >= 2);
    assert!(run.transport.rate.quality > 80, "less quality does not make this panel faster");
    assert!(worst_delay(&model, 30) < ms(250), "{:?}", worst_delay(&model, 30));
}

#[test]
fn a_slow_panel_keeps_the_quality() {
    // As measured on an X870E Extreme, whose display is slower than it says. The start is slow, so
    // that everything later looks faster.
    let mut qualities = Vec::new();
    for seconds in [3, 6, 10, 30, 60] {
        let panel = Panel::new(|m| {
            (m.decode, m.refresh, m.link_speed) = (ms(44), Duration::from_micros(35_300), 16_000);
            m.busy = |n| n < 6;
        });
        let run = play(&panel, 30, seconds, 150_000);
        run.result.unwrap();
        qualities.push(run.transport.rate.quality);
        let got = rate(&panel.model.lock().unwrap(), 2, seconds);
        assert!(seconds < 10 || got > 12.5, "{got}");
    }
    assert!(qualities.iter().all(|q| *q >= Rate::START), "{qualities:?}");
}

#[test]
fn frames_that_are_too_large_are_encoded_again() {
    let panel = Panel::new(|m| m.buffer_size = 200 * 1024);
    let run = play(&panel, 30, 3, 400_000);
    run.result.unwrap();
    let model = panel.model.lock().unwrap();
    assert!(model.shown.iter().all(|(_, d)| d.len() <= 200 * 1024));
    assert!(model.shown.len() > 60);
}

#[test]
fn refused_frames_are_skipped() {
    let panel = Panel::new(|m| m.busy = |n| (100..130).contains(&n));
    play(&panel, 30, 10, 250_000).result.unwrap();
    let model = panel.model.lock().unwrap();
    assert_eq!(model.transfers, model.accepted, "no data without permission");
    assert!(rate(&model, 6, 10) > 29.0);
    assert!(worst_delay(&model, 30) < ms(150));
}

#[test]
fn lost_events_and_replies_do_not_stop_the_stream() {
    let panel = Panel::new(|m| {
        m.lose_event = |n| n % 10 == 3 || (50..53).contains(&n);
        m.lose_reply = |n| n % 97 == 40;
    });
    let run = play(&panel, 30, 20, 250_000);
    run.result.unwrap();
    let model = panel.model.lock().unwrap();
    assert!(run.transport.lost_events > 10);
    // The next event shows that one was lost. That costs one refresh, no time-out.
    assert!(rate(&model, 5, 20) > 25.0, "{}", rate(&model, 5, 20));
    assert_eq!(model.transfers, model.accepted, "the state tells that a frame was accepted");
    // A little more than without losses: a lost reply costs its time-out.
    assert!(worst_delay(&model, 30) < ms(170));
}

#[test]
fn single_bad_frames_are_survived_and_many_end_the_stream() {
    let panel = Panel::new(|m| m.bad = |n| n % 20 == 7);
    let run = play(&panel, 30, 10, 250_000);
    run.result.unwrap();
    assert!(run.transport.failed > 10);
    assert!(rate(&panel.model.lock().unwrap(), 2, 10) > 26.0);

    let panel = Panel::new(|m| m.bad = |_| true);
    let error = play(&panel, 30, 10, 250_000).result.unwrap_err().to_string();
    assert!(error.contains("decoding failed"), "{error}");
}

#[test]
fn a_transfer_that_stops_is_cancelled() {
    let panel = Panel::new(|m| m.stall = |n| n == 60);
    play(&panel, 30, 10, 250_000).result.unwrap();
    let model = panel.model.lock().unwrap();
    assert!(rate(&model, 5, 10) > 29.0);
    drop(model);

    let panel = Panel::new(|m| m.stall = |_| true);
    let error = play(&panel, 30, 200, 250_000).result;
    assert!(error.is_ok(), "tries again and again, like after unplugging");
    assert!(panel.model.lock().unwrap().connections > 5);
}

#[test]
fn a_very_slow_transfer_is_no_stop() {
    // 212 KB need more than a second, longer than one transfer may take: smaller frames get through.
    let panel = Panel::new(|m| m.link_speed = 200);
    let run = play(&panel, 30, 30, 250_000);
    run.result.unwrap();
    let model = panel.model.lock().unwrap();
    assert_eq!((run.transport.failed, model.connections), (0, 1));
    assert!(run.transport.rate.quality < Rate::WORST + 5);
    assert!(model.shown.len() > 20, "{}", model.shown.len());
}

#[test]
fn a_panel_without_state_replies_is_opened_again() {
    let panel = Panel::new(|m| {
        m.lose_reply = |n| (60..200).contains(&n);
        m.lose_state = |n| (1..40).contains(&n);
    });
    play(&panel, 30, 60, 250_000).result.unwrap();
    let model = panel.model.lock().unwrap();
    assert!(model.connections > 1);
    assert!(rate(&model, 50, 60) > 29.0);
}

#[test]
fn a_frame_that_never_ends_stops_the_stream() {
    let panel = Panel::new(|m| m.decode = ms(1_000_000));
    let error = play(&panel, 30, 60, 250_000).result.unwrap_err().to_string();
    assert!(error.contains("does not finish"), "{error}");
    assert!(panel.clock.now() < ms(10_000));
}

#[test]
fn events_of_an_earlier_stream_are_ignored() {
    // The first program ends without reading its events or leaving the screen.
    let panel = Panel::new(|m| m.last_seq = 0xfffe);
    let mut link = panel.connect().unwrap();
    let mut mode = [0; 65];
    mode[..3].copy_from_slice(&[0xec, 0x51, 0x20]);
    link.write_report(&mode).unwrap();
    panel.clock.sleep(ms(400));
    for seq in [0xffff, 0] {
        link.write_report(&packet_announce(200, seq)).unwrap();
        link.write_bulk(&[0; 200], ms(100)).unwrap();
    }
    let run = play(&panel, 30, 10, 250_000);
    run.result.unwrap();
    assert_eq!((run.transport.failed, run.transport.lost_events), (0, 0));
    let model = panel.model.lock().unwrap();
    assert!(rate(&model, 2, 10) > 29.0);
    assert_eq!(model.modes, [[0x51, 0x20, 0], [0x51, 0x11, 0]], "the stream screen is not built again");
}

#[test]
fn the_stream_screen_is_there_before_the_video_starts() {
    let panel = Panel::new(|_| ());
    let mut first = transport(&panel);
    assert!(panel.clock.now() >= ms(300));
    assert_eq!(first.send(&[1; FRAME]).unwrap(), Delivery::Sent);
    drop(first);
    // It is there already: no wait, and it is not built again.
    let before = panel.clock.now();
    let mut second = transport(&panel);
    assert!(panel.clock.now() - before < ms(100));
    assert_eq!(second.send(&[2; FRAME]).unwrap(), Delivery::Sent);
    assert_eq!(panel.model.lock().unwrap().modes.len(), 1);
}

#[test]
fn a_stream_can_start_right_after_another() {
    // The screen of the first is still there for the question, the wait, or the first frames.
    for late in (0..60).map(|n| n * 3) {
        let panel = Panel::new(|m| m.leaves_late = ms(late));
        let mut first = transport(&panel);
        first.send(&[1; FRAME]).unwrap();
        first.finish();
        drop(first);
        let start = panel.clock.now().as_millis() as u64;
        play(&panel, 30, start.div_ceil(1000) + 4, 100_000).result.unwrap_or_else(|e| panic!("{late} ms: {e}"));
        let model = panel.model.lock().unwrap();
        assert!(model.shown.len() > 80, "{late} ms: {}", model.shown.len());
        assert_eq!(model.modes.iter().filter(|m| m[1] == 0x20).count(), 2, "{late} ms");
    }
}

#[test]
fn a_panel_that_does_not_tell_its_screen_is_switched() {
    let panel = Panel::new(|m| m.tells_screen = false);
    play(&panel, 30, 3, 250_000).result.unwrap();
    assert_eq!(panel.model.lock().unwrap().modes[0], [0x51, 0x20, 0]);
}

#[test]
fn sequence_numbers_wrap() {
    let panel = Panel::new(|m| m.last_seq = 0xffc0);
    let run = play(&panel, 30, 10, 250_000);
    run.result.unwrap();
    assert!(run.transport.next_seq < 0x1000);
    assert_eq!(run.transport.lost_events, 0);
    assert!(rate(&panel.model.lock().unwrap(), 2, 10) > 29.0);
}

#[test]
fn an_unplugged_panel_is_found_again() {
    let panel = Panel::new(|m| m.unplugged = Some((ms(4000), ms(9500))));
    let run = play(&panel, 30, 20, 250_000);
    run.result.unwrap();
    let model = panel.model.lock().unwrap();
    assert_eq!(model.connections, 2);
    assert_eq!(rate(&model, 5, 9), 0.0);
    assert!(rate(&model, 12, 20) > 29.0);
    assert!(worst_delay(&model, 30) < ms(150), "no old frame after the pause");
    drop(model);

    // One that keeps its power still has the events of before.
    let panel = Panel::new(|m| (m.unplugged, m.keeps_power) = (Some((ms(4000), ms(5500))), true));
    let run = play(&panel, 30, 12, 250_000);
    run.result.unwrap();
    assert_eq!(run.transport.lost_events, 0);
    assert!(rate(&panel.model.lock().unwrap(), 8, 12) > 29.0);

    let panel = Panel::new(|m| m.unplugged = Some((ms(4000), ms(1_000_000))));
    let error = play(&panel, 30, 200, 250_000).result.unwrap_err().to_string();
    assert!(error.contains("did not come back"), "{error}");
}

/// A picture that never changes is sent once, and again when it was lost.
#[test]
fn a_lost_still_picture_is_sent_again() {
    let still = |change: fn(&mut Model)| {
        let panel = Panel::new(change);
        let mut link = panel.connect().unwrap();
        let capabilities = choose_mode(&mut link).unwrap().1.unwrap();
        let (clock, again) = (Box::new(panel.clock.clone()), panel.clone());
        let connect = Box::new(move || again.connect());
        let mut transport = JpegTransport::new(link, capabilities, connect, test_encoder(100_000), clock).unwrap();
        let (clock, mut first) = (panel.clock.clone(), true);
        let mut source = move |_: &mut Vec<u8>, _: &StreamerStats| {
            Ok(match clock.now() {
                t if t >= Duration::from_secs(8) => Taken::End,
                _ if std::mem::take(&mut first) => Taken::Frame,
                _ => Taken::Nothing,
            })
        };
        stream(&mut source, &mut transport, &panel.clock, &StreamerStats::new(0), FRAME, |_| {}).unwrap();
        let model = panel.model.lock().unwrap();
        (model.accepted, model.shown.len())
    };
    assert_eq!(still(|_| ()), (1, 1));
    assert_eq!(still(|m| m.bad = |n| n < 2), (3, 1));
    // Only the state shows that the newest event was lost.
    assert_eq!(still(|m| m.lose_event = |n| n == 0), (2, 2));
    // Unplugging is noticed although nothing is being sent.
    assert_eq!(still(|m| m.unplugged = Some((ms(3000), ms(5000)))), (2, 2));
}

#[test]
fn another_program_can_take_the_screen() {
    let panel = Panel::new(|_| ());
    let mut link = panel.connect().unwrap();
    let capabilities = choose_mode(&mut link).unwrap().1.unwrap();
    let connect = Box::new(|| Err(LcdError::NotFound(0, 0)));
    let clock = Box::new(panel.clock.clone());
    let mut transport = JpegTransport::new(link, capabilities, connect, test_encoder(100_000), clock).unwrap();
    let clock = panel.clock.clone();
    let model = panel.model.clone();
    let mut n = 0u64;
    let mut source = move |frame: &mut Vec<u8>, _: &StreamerStats| {
        n += 1;
        frame.copy_from_slice(&n.to_le_bytes());
        if n == 100 {
            model.lock().unwrap().show_other_screen(clock.now());
        }
        Ok(Taken::Frame)
    };
    let error = stream(&mut source, &mut transport, &panel.clock, &StreamerStats::new(0), FRAME, |_| {});
    transport.finish();
    assert!(error.unwrap_err().to_string().contains("another program"));
    assert_eq!(panel.model.lock().unwrap().modes.last().unwrap()[1], 0x21, "its screen is left alone");
}

fn transport(panel: &Panel) -> JpegTransport<crate::panel_model::ModelLink> {
    let mut link = panel.connect().unwrap();
    let capabilities = choose_mode(&mut link).unwrap().1.unwrap();
    let again = panel.clone();
    let connect = Box::new(move || again.connect());
    JpegTransport::new(link, capabilities, connect, test_encoder(100_000), Box::new(panel.clock.clone())).unwrap()
}

#[test]
fn a_screen_taken_after_the_last_frame_is_left_alone() {
    let show = |tells_screen| {
        let panel = Panel::new(|m| m.tells_screen = tells_screen);
        let mut transport = transport(&panel);
        panel.clock.sleep(ms(400));
        assert_eq!(transport.send(&[1; FRAME]).unwrap(), Delivery::Sent);
        panel.clock.sleep(ms(200));
        assert!(!transport.picture_pending().unwrap() && !transport.picture_lost().unwrap());
        panel.model.lock().unwrap().show_other_screen(panel.clock.now());
        transport.finish();
        let modes = panel.model.lock().unwrap().modes.clone();
        modes.last().unwrap()[1]
    };
    assert_eq!(show(true), 0x21);
    assert_eq!(show(false), 0x11, "a panel that does not tell gets its wallpaper as before");
}

#[test]
fn an_earlier_frame_does_not_hide_that_the_newest_was_skipped() {
    // The first announcement is taken, the second is refused.
    let panel = Panel::new(|m| m.busy = |n| n == 1);
    let mut transport = transport(&panel);
    panel.clock.sleep(ms(400));
    assert_eq!(transport.send(&[1; FRAME]).unwrap(), Delivery::Sent);
    assert_eq!(transport.send(&[2; FRAME]).unwrap(), Delivery::Skipped);
    panel.clock.sleep(ms(200));
    assert!(transport.picture_lost().unwrap());
    assert_eq!(transport.shown, 1);
    assert_eq!(transport.send(&[2; FRAME]).unwrap(), Delivery::Sent);
    panel.clock.sleep(ms(200));
    assert!(!transport.picture_lost().unwrap());
}

/// A source with one picture that ends at once
#[test]
fn the_last_picture_is_shown_before_the_stream_ends() {
    let run = |change: fn(&mut Model), stop: bool| {
        let panel = Panel::new(change);
        let mut transport = transport(&panel);
        let stats = StreamerStats::new(0);
        let mut first = true;
        let mut source = |_: &mut Vec<u8>, stats: &StreamerStats| {
            if std::mem::take(&mut first) {
                return Ok(Taken::Frame);
            }
            stats.running.store(!stop, std::sync::atomic::Ordering::SeqCst);
            Ok(Taken::End)
        };
        stream(&mut source, &mut transport, &panel.clock, &stats, FRAME, |_| {}).unwrap();
        transport.finish();
        let shown = panel.model.lock().unwrap().shown.len();
        (shown, panel.clock.now())
    };
    assert_eq!(run(|_| (), false).0, 1);
    // Stopped by the user: no wait
    let (shown, time) = run(|_| (), true);
    assert!(shown == 0 && time < ms(350), "{time:?}");
    // A panel that never takes it does not hold up the end for long.
    let (shown, time) = run(|m| m.busy = |_| true, false);
    assert!(shown == 0 && time < ms(6000), "{time:?}");
}

#[test]
fn other_firmware_gets_raw_frames() {
    let panel = Panel::new(|m| m.firmware = Firmware::Stock);
    let (mode, capabilities) = choose_mode(&mut panel.connect().unwrap()).unwrap();
    assert!(capabilities.is_none());
    assert!(mode.message().contains("stock or patched"), "{}", mode.message());
    assert!(panel.model.lock().unwrap().modes.is_empty());

    let panel = Panel::new(|m| m.memory_ok = false);
    let (mode, _) = choose_mode(&mut panel.connect().unwrap()).unwrap();
    assert!(mode.message().contains("external memory"), "{}", mode.message());

    let panel = Panel::new(|m| m.version = 1);
    let (mode, _) = choose_mode(&mut panel.connect().unwrap()).unwrap();
    assert!(mode.message().contains("Sending raw frames") && mode.message().contains("version 1"), "{}", mode.message());
    let error = crate::diagnostics(&mut panel.connect().unwrap(), false).unwrap_err().to_string();
    assert!(error.contains("version 1"), "{error}");
}

#[test]
fn diagnostics_text() {
    let panel = Panel::new(|_| ());
    play(&panel, 30, 3, 250_000).result.unwrap();
    let text = crate::diagnostics(&mut panel.connect().unwrap(), true).unwrap();
    assert!(text.contains("4 buffers of 512 KB") && text.contains("ready"), "{text}");
    let panel = Panel::new(|m| m.firmware = Firmware::Stock);
    let error = crate::diagnostics(&mut panel.connect().unwrap(), false).unwrap_err().to_string();
    assert!(error.contains("custom firmware"));
}
