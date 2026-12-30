//! Brightness, and the screens for a running PC and for one that is off (command `5C`).
//!
//! The panel keeps all of these in one record and saves it as a whole, so it is read first and
//! only what is asked for is changed.

use std::time::Duration;

use crate::device::LcdError;
use crate::jpeg_stream::{request, Report, ReportLink};
use crate::protocol::{new_packet, packet_sync};

const COMMAND: u8 = 0x5c;
const SCREEN_OFF: u8 = 0;
const SCREEN_ANIMATION: u8 = 0x14;

// The places in the report are the same for the query and the command.
const BRIGHTNESS: usize = 5;
const RUNNING_BRIGHTNESS: usize = 9;
const RUNNING_SCREEN: usize = 10;
const STANDBY_BRIGHTNESS: usize = 15;
const STANDBY_SCREEN: usize = 16;
const END: usize = 21;

/// How often the panel is asked whether it turned its screen off. It draws a new screen
/// every 34 ms.
const LOOKS: u32 = 6;
const LOOK: Duration = Duration::from_millis(40);

/// The record as the panel reports it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayOptions(Report);

impl DisplayOptions {
    /// Asks the panel. Changes nothing.
    pub fn read(link: &mut dyn ReportLink) -> Result<Self, LcdError> {
        // The answer to a change has the same start, but is empty.
        let reply = request(link, &packet_sync(), |r| r[2] == 0 && r[3..END].iter().any(|b| *b != 0))?;
        reply.map(Self).ok_or_else(|| LcdError::Panel("no answer to the question for the display settings".into()))
    }

    pub fn brightness(&self) -> u8 {
        self.0[BRIGHTNESS].min(100)
    }

    /// Whether the panel shows something while the PC sleeps or is off
    pub fn standby(&self) -> bool {
        self.0[STANDBY_SCREEN] != SCREEN_OFF
    }

    fn change(&self, brightness: Option<u8>, standby: Option<bool>) -> Report {
        let mut packet = new_packet();
        packet[3..END].copy_from_slice(&self.0[3..END]);
        packet[1] = COMMAND;
        packet[2] = 1; // save
        if let Some(level) = brightness {
            for place in [BRIGHTNESS, RUNNING_BRIGHTNESS, STANDBY_BRIGHTNESS] {
                packet[place] = level.min(100);
            }
        }
        match standby {
            Some(false) => packet[STANDBY_SCREEN] = SCREEN_OFF,
            // Another screen than the animation may be set already.
            Some(true) if !self.standby() => packet[STANDBY_SCREEN] = SCREEN_ANIMATION,
            _ => {}
        }
        packet
    }
}

/// Changes what is given, saves it in the panel's flash and keeps the current screen.
///
/// The mainboard tells the panel when the PC starts or goes off. A panel that restarted since
/// then, for example after a flash, takes the PC for off, and turns its screen off with this
/// command when none is set for standby. The software of ASUS shows the screen again after
/// each change, too.
pub fn set_display_options(
    link: &mut dyn ReportLink,
    brightness: Option<u8>,
    standby: Option<bool>,
) -> Result<(), LcdError> {
    let packet = DisplayOptions::read(link)?.change(brightness, standby);
    let before = current_screen(link)?.filter(|screen| screen[0] != SCREEN_OFF);

    let reply = request(link, &packet, |_| true)?;
    let failed = || LcdError::Panel("it did not take the display settings".into());
    match reply {
        Some(r) if r[2] == 0 => keep_screen(link, &packet, before),
        Some(_) => Err(failed()),
        // Perhaps it took them all the same, and only the answer is missing.
        None => {
            let _ = keep_screen(link, &packet, before);
            Err(failed())
        }
    }
}

/// Shows the screen from before again if the panel turns it off because of `packet`.
fn keep_screen(link: &mut dyn ReportLink, packet: &Report, before: Option<[u8; 3]>) -> Result<(), LcdError> {
    let Some(before) = before else { return Ok(()) };
    if packet[RUNNING_SCREEN] != SCREEN_OFF && packet[STANDBY_SCREEN] != SCREEN_OFF {
        return Ok(());
    }
    for _ in 0..LOOKS {
        std::thread::sleep(LOOK);
        if current_screen(link)?.is_some_and(|screen| screen[0] == SCREEN_OFF) {
            let mut show = new_packet();
            show[1] = 0x51;
            show[2..5].copy_from_slice(&before);
            return link.write_report(&show);
        }
    }
    Ok(())
}

/// The screen and its two arguments, as command `51` takes them
fn current_screen(link: &mut dyn ReportLink) -> Result<Option<[u8; 3]>, LcdError> {
    let mut packet = new_packet();
    packet[1] = 0xd0;
    let reply = request(link, &packet, |r| r[2..5] == [0, 1, 0x33])?;
    Ok(reply.map(|r| [r[5], r[6], r[7]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Command 5C, 51 and their queries as in the firmware
    struct Panel {
        options: [u8; END],
        screen: [u8; 3],
        /// What the mainboard said last, or that it said nothing
        pc_runs: bool,
        silent: bool,
        /// It takes a change without an answer.
        silent_change: bool,
        shown: Vec<[u8; 3]>,
        saved: u32,
        replies: VecDeque<Report>,
    }

    impl Panel {
        fn new(pc_runs: bool, standby_screen: u8) -> Self {
            let mut options = [0; END];
            options[5..12].copy_from_slice(&[70, 0, 0, 0, 70, 0x14, 0]);
            options[12] = 1; // the second animation at the start
            options[15..17].copy_from_slice(&[70, standby_screen]);
            Self { options, screen: [0x11, 1, 4], pc_runs, silent: false, silent_change: false, shown: vec![], saved: 0, replies: VecDeque::new() }
        }
    }

    impl ReportLink for Panel {
        fn write_report(&mut self, r: &Report) -> Result<(), LcdError> {
            let mut reply = [0; 65];
            reply[..2].copy_from_slice(&[0xec, r[1] & 0x7f]);
            match r[1] {
                0xdc => reply[3..END].copy_from_slice(&self.options[3..]),
                0xd0 => {
                    reply[1] = 0x50;
                    reply[3..5].copy_from_slice(&[1, 0x33]);
                    reply[5..8].copy_from_slice(&self.screen);
                }
                0x5c => {
                    self.options.copy_from_slice(&r[..END]);
                    self.saved += u32::from(r[2] == 1);
                    if r[if self.pc_runs { RUNNING_SCREEN } else { STANDBY_SCREEN }] == 0 {
                        self.screen = [0; 3];
                    }
                }
                0x51 => {
                    self.screen = [r[2], r[3], r[4]];
                    self.shown.push(self.screen);
                }
                other => panic!("unexpected command {other:02x}"),
            }
            if !self.silent && !(self.silent_change && r[1] == 0x5c) {
                self.replies.push_back(reply);
            }
            Ok(())
        }

        fn read_report(&mut self, _: Duration) -> Result<Option<Report>, LcdError> {
            Ok(self.replies.pop_front())
        }
    }

    #[test]
    fn a_change_of_the_brightness_keeps_the_screen_on() {
        // After a flash the panel takes the PC for off.
        let mut panel = Panel::new(false, 0);
        set_display_options(&mut panel, Some(40), None).unwrap();
        assert_eq!((panel.screen, panel.shown.len(), panel.saved), ([0x11, 1, 4], 1, 1));
        let options = DisplayOptions::read(&mut panel).unwrap();
        assert_eq!((options.brightness(), options.standby()), (40, false));

        // Otherwise nothing is shown anew.
        for (pc_runs, standby) in [(true, 0), (false, 0x14), (true, 0x14)] {
            let mut panel = Panel::new(pc_runs, standby);
            set_display_options(&mut panel, Some(40), None).unwrap();
            assert_eq!((panel.screen, panel.shown.len()), ([0x11, 1, 4], 0));
        }
    }

    #[test]
    fn a_change_without_an_answer_keeps_the_screen_on_too() {
        let mut panel = Panel::new(false, 0);
        panel.silent_change = true;
        let error = set_display_options(&mut panel, Some(40), None).unwrap_err().to_string();
        assert!(error.contains("did not take"), "{error}");
        assert_eq!((panel.screen, panel.shown.len()), ([0x11, 1, 4], 1));
    }

    #[test]
    fn a_screen_that_is_off_stays_off() {
        let mut panel = Panel::new(false, 0);
        panel.screen = [0; 3];
        set_display_options(&mut panel, Some(40), None).unwrap();
        assert!(panel.shown.is_empty());
    }

    #[test]
    fn only_what_is_given_changes() {
        let mut panel = Panel::new(true, 0x11);
        let before = panel.options;
        set_display_options(&mut panel, Some(250), None).unwrap();
        let mut expected = before;
        (expected[0], expected[1], expected[2]) = (0xec, 0x5c, 1);
        (expected[5], expected[9], expected[15]) = (100, 100, 100);
        assert_eq!(panel.options, expected);

        set_display_options(&mut panel, None, Some(true)).unwrap();
        assert_eq!(panel.options, expected, "the picture for standby is kept");
        set_display_options(&mut panel, None, Some(false)).unwrap();
        assert!(!DisplayOptions::read(&mut panel).unwrap().standby());
        set_display_options(&mut panel, None, Some(true)).unwrap();
        expected[16] = 0x14;
        assert_eq!(panel.options, expected);
    }

    #[test]
    fn nothing_is_changed_without_an_answer() {
        let mut panel = Panel::new(true, 0);
        panel.silent = true;
        assert!(set_display_options(&mut panel, Some(40), None).is_err());
        assert_eq!(panel.saved, 0);
    }
}
