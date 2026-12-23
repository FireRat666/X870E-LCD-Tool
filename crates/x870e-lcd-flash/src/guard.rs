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
        Self(Mutex::new(State { writing: false, stopping: false, note: NOTHING_CHANGED }))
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
        state.writing = true;
        ignore_termination(true);
        Ok(())
    }

    /// The note tells the state of the panel from now on.
    pub fn end_write(&self, note: &'static str) {
        let mut state = self.state();
        state.writing = false;
        state.note = note;
        ignore_termination(false);
    }

    /// Whether Ctrl-C was pressed during the write.
    pub fn stop_requested(&self) -> bool {
        self.state().stopping
    }
}

/// A closed terminal (SIGHUP) or `kill` (SIGTERM) must not end the program during the write.
fn ignore_termination(ignore: bool) {
    #[cfg(unix)]
    {
        let action = if ignore { libc::SIG_IGN } else { libc::SIG_DFL };
        // SAFETY: both are valid dispositions, and no other code in this program sets them
        unsafe {
            libc::signal(libc::SIGHUP, action);
            libc::signal(libc::SIGTERM, action);
        }
    }
    #[cfg(not(unix))]
    let _ = ignore;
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
}
