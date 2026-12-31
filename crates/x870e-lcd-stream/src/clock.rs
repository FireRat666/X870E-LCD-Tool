//! Time for playback and pacing. Tests replace it with a clock that only moves on when
//! every thread waits, so they run at once and always give the same result.

use std::thread;
use std::time::{Duration, Instant};

pub trait Clock: Send {
    /// Time since some fixed moment
    fn now(&self) -> Duration;
    fn sleep(&self, time: Duration);
    /// The same clock for another thread. Call it before that thread starts.
    fn for_thread(&self) -> Box<dyn Clock>;
}

#[derive(Clone, Copy)]
pub struct SystemClock(Instant);

impl SystemClock {
    pub fn new() -> Self {
        Self(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }

    fn sleep(&self, time: Duration) {
        thread::sleep(time);
    }

    fn for_thread(&self) -> Box<dyn Clock> {
        Box::new(*self)
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::{Arc, Condvar, Mutex};

    #[derive(Default)]
    struct State {
        now: Duration,
        threads: usize,
        /// When each sleeping thread wants to wake up
        wakes: Vec<Duration>,
    }

    #[derive(Default)]
    struct Shared {
        state: Mutex<State>,
        moved: Condvar,
    }

    impl Shared {
        /// Moves the time to the next wake-up if no thread is busy.
        fn advance(&self, state: &mut State) {
            if state.wakes.len() >= state.threads {
                if let Some(next) = state.wakes.iter().min() {
                    state.now = state.now.max(*next);
                    self.moved.notify_all();
                }
            }
        }
    }

    /// Counts one thread for as long as a clock of it exists.
    struct Thread(Arc<Shared>);

    impl Thread {
        fn new(shared: Arc<Shared>) -> Self {
            shared.state.lock().unwrap().threads += 1;
            Self(shared)
        }
    }

    impl Drop for Thread {
        fn drop(&mut self) {
            let mut state = self.0.state.lock().unwrap();
            state.threads -= 1;
            self.0.advance(&mut state);
        }
    }

    /// Clones belong to the same thread.
    #[derive(Clone)]
    pub struct FakeClock(Arc<Thread>);

    impl FakeClock {
        pub fn new() -> Self {
            Self(Arc::new(Thread::new(Arc::default())))
        }

        pub fn thread_clock(&self) -> Self {
            Self(Arc::new(Thread::new(self.0 .0.clone())))
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            self.0 .0.state.lock().unwrap().now
        }

        fn sleep(&self, time: Duration) {
            let shared = &self.0 .0;
            let mut state = shared.state.lock().unwrap();
            let wake = state.now + time;
            state.wakes.push(wake);
            shared.advance(&mut state);
            while state.now < wake {
                state = shared.moved.wait(state).unwrap();
            }
            let own = state.wakes.iter().position(|w| *w == wake).unwrap();
            state.wakes.swap_remove(own);
        }

        fn for_thread(&self) -> Box<dyn Clock> {
            Box::new(self.thread_clock())
        }
    }
}
