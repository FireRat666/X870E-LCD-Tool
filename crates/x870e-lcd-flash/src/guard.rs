//! Keeps Ctrl-C and a closed terminal from leaving a half-written firmware.

use std::sync::{Mutex, MutexGuard};

use anyhow::{bail, Result};

pub const NOTHING_CHANGED: &str = "\
Stopped. The firmware of the panel was not changed. If the panel is in Update Mode (0b05:1c82),
leave the power on and run this tool again with --no-reboot.";

/// Prints a line. Unlike `println!` it does not stop the program when the terminal is gone,
/// which must not happen between the erase command and the last block.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}
pub(crate) use say;

#[derive(Debug)]
struct State {
    writing: bool,
    stopping: bool,
    /// What to tell the user when the program ends now
    note: &'static str,
    /// What the ignored signals did before the write: `nohup` lets SIGHUP be ignored all the time.
    #[cfg(unix)]
    before: Vec<(libc::c_int, libc::sighandler_t)>,
}

#[derive(Debug)]
pub struct Guard(Mutex<State>);

/// What the signal handler has to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Signal {
    /// End the program and show this text
    Exit(&'static str),
    /// Go on: the firmware is being written
    Finish,
}

impl Guard {
    pub fn new() -> Self {
        Self(Mutex::new(State {
            writing: false,
            stopping: false,
            note: NOTHING_CHANGED,
            #[cfg(unix)]
            before: Vec::new(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Called for Ctrl-C.
    pub fn signal(&self) -> Signal {
        let mut state = self.state();
        state.stopping = true;
        if state.writing {
            Signal::Finish
        } else {
            Signal::Exit(state.note)
        }
    }

    /// From here on Ctrl-C does not end the program. Fails when it is already ending.
    pub fn begin_write(&self) -> Result<()> {
        let mut state = self.state();
        if state.stopping {
            bail!("Stopped before the erase command, the firmware of the panel was not changed");
        }
        // A closed terminal (SIGHUP) or `kill` (SIGTERM) must not end the program during the write.
        #[cfg(unix)]
        if !state.writing {
            state.before = ignore(&[libc::SIGHUP, libc::SIGTERM]);
        }
        state.writing = true;
        Ok(())
    }

    /// The note tells the state of the panel from now on.
    pub fn end_write(&self, note: &'static str) {
        let mut state = self.state();
        state.writing = false;
        state.note = note;
        #[cfg(unix)]
        restore(std::mem::take(&mut state.before));
    }

    /// Whether Ctrl-C was pressed during the write.
    pub fn stop_requested(&self) -> bool {
        self.state().stopping
    }
}

/// Ignores the signals and returns what they did before.
#[cfg(unix)]
fn ignore(signals: &[libc::c_int]) -> Vec<(libc::c_int, libc::sighandler_t)> {
    // SAFETY: SIG_IGN is a valid disposition.
    let before = signals.iter().map(|&s| (s, unsafe { libc::signal(s, libc::SIG_IGN) }));
    before.filter(|(_, action)| *action != libc::SIG_ERR).collect()
}

#[cfg(unix)]
fn restore(before: Vec<(libc::c_int, libc::sighandler_t)>) {
    for (signal, action) in before {
        // SAFETY: the action was in use before `ignore`.
        unsafe { libc::signal(signal, action) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_is_finished_first() {
        let guard = Guard::new();
        guard.begin_write().unwrap();
        assert_eq!(guard.signal(), Signal::Finish);
        assert_eq!(guard.signal(), Signal::Finish);
        guard.end_write("written");
        assert!(guard.stop_requested());
        assert_eq!(guard.signal(), Signal::Exit("written"));
    }

    #[test]
    fn a_write_does_not_begin_while_the_program_ends() {
        let guard = Guard::new();
        assert_eq!(guard.signal(), Signal::Exit(NOTHING_CHANGED));
        assert!(guard.begin_write().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn signals_do_afterwards_what_they_did_before() {
        // Signals that no other test uses. One is ignored from the start, as SIGHUP with `nohup`.
        let signals = [libc::SIGUSR1, libc::SIGWINCH];
        let set = |signal, action| unsafe { libc::signal(signal, action) };
        set(signals[0], libc::SIG_IGN);
        set(signals[1], libc::SIG_DFL);
        let before = ignore(&signals);
        assert_eq!(set(signals[1], libc::SIG_IGN), libc::SIG_IGN);
        restore(before);
        assert_eq!(set(signals[0], libc::SIG_DFL), libc::SIG_IGN);
        assert_eq!(set(signals[1], libc::SIG_DFL), libc::SIG_DFL);
    }
}
