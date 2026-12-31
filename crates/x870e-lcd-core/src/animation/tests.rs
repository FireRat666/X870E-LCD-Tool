use super::*;
use crate::animation_file::tests::{avi, jpeg};
use crate::animation_model::PanelModel;

fn go(_: Step) -> bool {
    true
}

fn commands(model: &PanelModel, first: u8) -> Vec<Vec<u8>> {
    model.commands.iter().filter(|c| c[0] == first).cloned().collect()
}

const LOOK: (HwLayout, u8) = (HwLayout::Triple, 2);

#[test]
fn packets_are_as_documented() {
    let bytes = |p: Report| p[..9].to_vec();
    assert_eq!(bytes(packet_capabilities()), [0xec, 0x7c, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(bytes(packet_state()), [0xec, 0x7c, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(bytes(packet_background(Some(Slot::jpeg(31)), true)), [0xec, 0x7c, 2, 1, 1, 1, 31, 0, 0]);
    assert_eq!(bytes(packet_background(None, false)), [0xec, 0x7c, 2, 0, 0, 0, 0, 0, 0]);
    assert_eq!(bytes(packet_power(Some(3), Some(4), true)), [0xec, 0x7c, 3, 1, 1, 3, 1, 4, 0]);
    assert_eq!(bytes(packet_power(None, Some(4), false)), [0xec, 0x7c, 3, 0, 0, 0, 1, 4, 0]);
    assert_eq!(bytes(packet_show(7)), [0xec, 0x51, 0x14, 1, 7, 0, 0, 0, 0]);
}

#[test]
fn the_state_is_read() {
    let mut r = [0; 65];
    r[..4].copy_from_slice(&[0xec, 0x7c, 0, 1]);
    r[4..12].copy_from_slice(&[4, 0, 9, 0x17, 0xff, 2, 0, 0]);
    r[12..16].copy_from_slice(&1_000_000u32.to_le_bytes());
    r[32..41].copy_from_slice(&[1, 1, 5, 0, 0, 1, 7, 1, 200]);
    let state = State::parse(&r);
    assert_eq!((state.load, state.slot), (LoadState::Failed, Slot::avi(9)));
    let choice = Choice { background: Some(Slot::jpeg(5)), running: None, standby: Some(7) };
    assert_eq!((state.choice, state.blocked, state.loads), (choice, true, 200));
    assert_eq!(
        state.to_string(),
        "animation slot 9 cannot be shown: the panel's decoder cannot take a frame (frame 2: the JPEG's colours are not 4:2:0)"
    );
}

#[test]
fn stock_firmware_is_recognised_and_gets_nothing_else() {
    let mut model = PanelModel::new(|m| m.custom = false);
    let error = Animations::connect(&mut model).err().unwrap();
    assert!(matches!(error, AnimationError::Stock));
    assert!(error.to_string().contains("ANIM=1"));
    assert_eq!(model.commands, [[0x7c]]);
}

#[test]
fn a_file_is_uploaded_shown_and_saved() {
    let mut model = PanelModel::new(|_| {});
    let mut panel = Animations::connect(&mut model).unwrap();
    assert_eq!(panel.capabilities.limits(), Limits::default());
    let free = panel.storage().unwrap().next_free(FileKind::Avi).unwrap();
    assert_eq!(free, Slot::avi(0));
    let mut steps = Vec::new();
    panel.upload(free, &avi(), &mut |s| { steps.push(s); true }).unwrap();
    assert!(matches!(steps.last(), Some(Step::Uploading { done, total }) if done == total));
    assert_eq!(panel.storage().unwrap().next_free(FileKind::Avi), Some(Slot::avi(1)));
    let state = panel.show(0, &mut go).unwrap();
    assert_eq!((state.load, state.frames), (LoadState::Ready, 3));
    panel.set_background(free, LOOK, false, &mut go).unwrap();
    assert_eq!(panel.state().unwrap().choice.background, Some(free));
    assert_eq!(model.saved, None);
    let mut panel = Animations::connect(&mut model).unwrap();
    panel.set_background(free, LOOK, true, &mut go).unwrap();
    panel.set_power(Some(0), None, true, &mut go).unwrap();
    assert_eq!(model.saved, Some([1, 0, 0, 1, 0, 0, 0]));
    assert!(model.file(free).as_ref().unwrap().starts_with(&avi()));
}

#[test]
fn a_picture_can_be_the_background() {
    let mut model = PanelModel::new(|_| {});
    let mut panel = Animations::connect(&mut model).unwrap();
    let slot = Slot::jpeg(4);
    panel.upload(slot, &jpeg(5), &mut go).unwrap();
    // The stored file still ends with the end marker, or the panel would refuse it.
    panel.set_background(slot, LOOK, true, &mut go).unwrap();
    assert_eq!(model.saved, Some([1, 1, 4, 0, 0, 0, 0]));
}

#[test]
fn a_bad_file_is_refused_before_anything_is_sent() {
    let mut model = PanelModel::new(|_| {});
    let mut panel = Animations::connect(&mut model).unwrap();
    let mut cut = avi();
    cut.truncate(5000);
    let error = panel.upload(Slot::avi(0), &cut, &mut go).unwrap_err();
    assert_eq!(error.to_string(), "The file cannot be used: the end of the file is missing");
    assert!(matches!(panel.upload(Slot::jpeg(0), &avi(), &mut go), Err(AnimationError::File(_))));
    assert!(matches!(panel.upload(Slot::avi(32), &avi(), &mut go), Err(AnimationError::InvalidSlot(32))));
    assert_eq!(model.commands, [[0x7c]]);
}

#[test]
fn what_the_panel_refuses_is_never_saved() {
    let mut bad = avi();
    let frame = animation_file::frame_ranges(&bad)[1].clone();
    bad[frame.end - 1] = 0;
    let cases: [(Option<Vec<u8>>, &str); 4] = [
        (None, "no file"),
        (Some(avi()[..9000].to_vec()), "cut off"),
        (Some(bad), "frame 1"),
        (Some(vec![0; 14_000_000]), "larger"),
    ];
    for (file, words) in cases {
        let mut model = PanelModel::new(|m| m.choice = [1, 1, 9, 0, 0, 0, 0]);
        *model.file(Slot::avi(2)) = file;
        let mut panel = Animations::connect(&mut model).unwrap();
        for error in [
            panel.show(2, &mut go).unwrap_err(),
            panel.set_background(Slot::avi(2), LOOK, true, &mut go).unwrap_err(),
            panel.set_power(None, Some(2), true, &mut go).unwrap_err(),
        ] {
            assert!(error.to_string().contains(words), "{error}");
        }
        assert_eq!((model.saved, model.choice), (None, [1, 1, 9, 0, 0, 0, 0]));
        assert!(commands(&model, 0x7c).iter().all(|c| c.get(2) != Some(&1)));
    }
}

#[test]
fn a_decoder_that_gives_up_is_reported() {
    let mut model = PanelModel::new(|m| m.undecodable = Some(Slot::avi(0)));
    *model.file(Slot::avi(0)) = Some(avi());
    let error = Animations::connect(&mut model).unwrap().show(0, &mut go).unwrap_err();
    assert!(error.to_string().contains("gave up"));
}

#[test]
fn without_memory_nothing_is_uploaded() {
    let mut model = PanelModel::new(|m| m.memory_ok = false);
    let mut panel = Animations::connect(&mut model).unwrap();
    assert!(matches!(panel.upload(Slot::avi(0), &avi(), &mut go), Err(AnimationError::NotPossible(Reason::MEMORY))));
    assert!(panel.state().is_ok());
    assert_eq!(commands(&model, 0x73).len(), 0);
}

#[test]
fn a_full_volume_is_noticed() {
    let mut model = PanelModel::new(|m| m.total = 20_000);
    let mut panel = Animations::connect(&mut model).unwrap();
    let error = panel.upload(Slot::avi(0), &avi(), &mut go).unwrap_err();
    assert!(matches!(error, AnimationError::NoRoom { .. }));
    // In a filled slot the old file makes some room, but not enough.
    *model.file(Slot::avi(0)) = Some(vec![0; 10_000]);
    let mut panel = Animations::connect(&mut model).unwrap();
    assert!(matches!(panel.upload(Slot::avi(0), &avi(), &mut go), Err(AnimationError::Full)));
    assert!(model.file(Slot::avi(0)).is_none());
}

#[test]
fn a_cancelled_upload_leaves_no_file() {
    let mut model = PanelModel::new(|_| {});
    let mut panel = Animations::connect(&mut model).unwrap();
    let mut left = 3;
    let error = panel.upload(Slot::avi(6), &avi(), &mut |_| { left -= 1; left > 0 }).unwrap_err();
    assert!(matches!(error, AnimationError::Cancelled));
    assert!(model.file(Slot::avi(6)).is_none());
    assert_eq!(commands(&model, 0x73), [vec![0x73, 1], vec![0x73, 0xff], vec![0x73, 3]]);
    Animations::connect(&mut model).unwrap().upload(Slot::avi(6), &avi(), &mut go).unwrap();
}

#[test]
fn a_file_that_may_be_open_is_closed_and_deleted() {
    let old = Some(vec![1; 10_000]);
    for (answer, operations) in [(Some(4), &[1][..]), (None, &[1, 0xff, 3])] {
        let mut model = PanelModel::new(|m| m.open_result = answer);
        *model.file(Slot::avi(6)) = old.clone();
        let error = Animations::connect(&mut model).unwrap().upload(Slot::avi(6), &avi(), &mut go).unwrap_err();
        match answer {
            Some(_) => assert!(matches!(error, AnimationError::Storage { what: "open", code: 4 })),
            None => assert!(matches!(error, AnimationError::Silent("open"))),
        }
        let sent: Vec<u8> = commands(&model, 0x73).iter().map(|c| c[1]).collect();
        assert_eq!(sent, operations);
        // What the panel refused to open is kept.
        assert_eq!(*model.file(Slot::avi(6)), old.clone().filter(|_| answer.is_some()));
        model.open_result = Some(0);
        Animations::connect(&mut model).unwrap().upload(Slot::avi(6), &avi(), &mut go).unwrap();
    }
}

#[test]
fn an_unplugged_panel_is_an_error_of_the_link() {
    let mut model = PanelModel::new(|m| m.unplug_after = Some(2));
    let error = Animations::connect(&mut model).unwrap().upload(Slot::avi(0), &avi(), &mut go).unwrap_err();
    assert!(matches!(error, AnimationError::Link(LcdError::Usb(_))));
}

#[test]
fn loading_is_followed_and_has_an_end() {
    let mut model = PanelModel::new(|m| m.load_piece = 9000);
    *model.file(Slot::avi(1)) = Some(avi());
    let mut done = Vec::new();
    let mut panel = Animations::connect(&mut model).unwrap();
    panel.show(1, &mut |s| { if let Step::Loading { done: d, .. } = s { done.push(d) }; true }).unwrap();
    assert!(done.len() > 3 && done.is_sorted());
    // It stands still: give up instead of waiting for ever.
    model.load_piece = 0;
    *model.file(Slot::avi(1)) = Some(avi());
    let error = Animations::connect(&mut model).unwrap().show(1, &mut go).unwrap_err();
    assert!(matches!(error, AnimationError::NotLoaded(slot) if slot == Slot::avi(1)));
}

/// A video that differs from `avi()` in its number of frames
fn other_avi() -> Vec<u8> {
    crate::animation_file::build_avi(&vec![jpeg(8); 5], 66_667)
}

#[test]
fn the_state_of_the_file_before_is_not_taken_for_the_new_one() {
    // The panel changes its screen long after the command, and the old file was in the same slot.
    for loads_before in [0, 1, 255] {
        let mut model = PanelModel::new(|m| m.late = 10);
        *model.file(Slot::avi(1)) = Some(avi());
        let mut panel = Animations::connect(&mut model).unwrap();
        panel.show(1, &mut go).unwrap();
        for _ in 0..loads_before {
            // Every failure counts too.
            assert!(panel.show(30, &mut go).is_err());
        }
        assert_eq!(panel.show(1, &mut go).unwrap().frames, 3);
        panel.upload(Slot::avi(1), &other_avi(), &mut go).unwrap();
        assert_eq!(panel.show(1, &mut go).unwrap().frames, 5, "{loads_before}");
    }
}

#[test]
fn a_file_in_the_panels_memory_is_shown_without_a_load() {
    let mut model = PanelModel::new(|_| {});
    *model.file(Slot::avi(1)) = Some(avi());
    let mut panel = Animations::connect(&mut model).unwrap();
    let loads = panel.show(1, &mut go).unwrap().loads;
    assert_eq!(loads, 1);
    assert_eq!(panel.show(1, &mut go).unwrap().loads, loads);
}

#[test]
fn a_file_that_is_gone_is_not_taken_from_the_panels_memory() {
    // The panel changes its screen long after the command.
    let mut model = PanelModel::new(|m| m.late = 10);
    *model.file(Slot::avi(1)) = Some(avi());
    let mut panel = Animations::connect(&mut model).unwrap();
    panel.show(1, &mut go).unwrap();
    panel.erase(Slot::avi(1)).unwrap();
    assert!(panel.show(1, &mut go).unwrap_err().to_string().contains("no file"));
    // Also after an upload that did not end well
    panel.upload(Slot::avi(1), &avi(), &mut go).unwrap();
    panel.show(1, &mut go).unwrap();
    let mut left = 3;
    panel.upload(Slot::avi(1), &avi(), &mut |_| { left -= 1; left > 0 }).unwrap_err();
    assert!(panel.show(1, &mut go).unwrap_err().to_string().contains("no file"));
}

#[test]
fn a_choice_without_an_answer_is_taken_back() {
    let mut model = PanelModel::new(|_| {});
    for slot in [1, 2] {
        *model.file(Slot::avi(slot)) = Some(avi());
    }
    Animations::connect(&mut model).unwrap().set_background(Slot::avi(1), LOOK, false, &mut go).unwrap();
    model.mute_choices = 3; // as often as it is asked
    let mut panel = Animations::connect(&mut model).unwrap();
    let error = panel.set_background(Slot::avi(2), LOOK, false, &mut go).unwrap_err();
    assert!(matches!(error, AnimationError::Silent("use this background")));
    assert_eq!(panel.state().unwrap().choice.background, Some(Slot::avi(1)));
}

#[test]
fn a_late_reply_does_not_hide_a_refusal() {
    /// Answers a choice with the late reply to a question for the state, and then with a refusal
    struct Late(std::collections::VecDeque<Report>);
    impl ReportLink for Late {
        fn write_report(&mut self, packet: &Report) -> std::result::Result<(), LcdError> {
            assert_eq!(packet[1..3], [0x7c, 3]);
            for bytes in [[0xec, 0x7c, 0, 1], [0xec, 0x7c, 2, 3]] {
                let mut report = [0; 65];
                report[..4].copy_from_slice(&bytes);
                self.0.push_back(report);
            }
            Ok(())
        }
        fn read_report(&mut self, _: Duration) -> std::result::Result<Option<Report>, LcdError> {
            Ok(self.0.pop_front())
        }
    }
    impl PanelLink for Late {
        fn write_bulk(&mut self, _: &[u8], _: Duration) -> std::result::Result<usize, LcdError> {
            unreachable!()
        }
        fn read_bulk(&mut self, _: &mut [u8], _: Duration) -> std::result::Result<usize, LcdError> {
            unreachable!()
        }
    }
    let capabilities = Animations::connect(&mut PanelModel::new(|_| {})).unwrap().capabilities;
    let mut link = Late(Default::default());
    let mut panel = Animations { link: &mut link, capabilities, changed: None };
    let error = panel.set_power(Some(1), None, false, &mut go).unwrap_err();
    assert!(matches!(error, AnimationError::Refused("use these animations")), "{error}");
}

#[test]
fn a_busy_storage_is_not_the_last_word() {
    let mut model = PanelModel::new(|m| m.busy_loads = 2);
    *model.file(Slot::avi(1)) = Some(avi());
    let state = Animations::connect(&mut model).unwrap().show(1, &mut go).unwrap();
    assert_eq!((state.load, state.loads), (LoadState::Ready, 3));

    // But it does not wait for ever, although the panel tries again and again.
    let mut model = PanelModel::new(|m| m.busy_loads = 1000);
    *model.file(Slot::avi(1)) = Some(avi());
    let mut looks = 0;
    let mut step = |_| { looks += 1; looks < 500 };
    let error = Animations::connect(&mut model).unwrap().show(1, &mut step).unwrap_err();
    assert!(matches!(error, AnimationError::NotLoaded(_)), "{error}");
}

#[test]
fn the_first_builds_without_a_counter_still_work() {
    let mut model = PanelModel::new(|m| m.first_build = true);
    let mut panel = Animations::connect(&mut model).unwrap();
    panel.upload(Slot::avi(1), &avi(), &mut go).unwrap();
    assert_eq!(panel.show(1, &mut go).unwrap().loads, 0);
    panel.upload(Slot::avi(1), &other_avi(), &mut go).unwrap();
    assert_eq!(panel.show(1, &mut go).unwrap().frames, 5);
    assert!(panel.show(30, &mut go).unwrap_err().to_string().contains("no file"));
}

#[test]
fn an_image_from_set_image_can_be_the_background() {
    let slot = Slot::jpeg(4);
    let mut stored = jpeg(5);
    stored.resize(stored.len().next_multiple_of(BULK_CHUNK_SIZE), 0);
    for first_build in [false, true] {
        let mut model = PanelModel::new(|m| m.first_build = first_build);
        *model.file(slot) = Some(stored.clone());
        let shown = Animations::connect(&mut model).unwrap().set_background(slot, LOOK, true, &mut go);
        match shown {
            Ok(_) => assert!(!first_build),
            Err(e) => assert!(first_build && e.to_string().contains("animation upload"), "{e}"),
        }
        assert_eq!(model.saved.is_some(), !first_build);
    }
}
