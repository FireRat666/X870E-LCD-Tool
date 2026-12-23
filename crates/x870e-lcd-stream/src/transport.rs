//! The way frames take to the panel.

use std::time::Duration;

use anyhow::{Context, Result};
use x870e_lcd_core::{DisplayMode, LcdDevice};

use crate::clock::Clock;

pub trait FrameTransport: Send {
    /// Sends one 720x1280 BGRA frame and returns when the panel has received it.
    fn send(&mut self, frame: &[u8]) -> Result<()>;

    /// Waits until the panel can take another frame. `settle` is for a panel that does not
    /// report this; one that reports each frame it shows can wait for the report instead.
    fn wait_ready(&mut self, clock: &dyn Clock, settle: Duration) -> Result<()>;

    /// Called once after the last frame.
    fn finish(&mut self);
}

/// Raw frames, for the stock and the patched firmware. Neither says when it has drawn a
/// frame, and a frame that arrives earlier overwrites the one being drawn.
pub struct PanelTransport {
    device: LcdDevice,
}

impl PanelTransport {
    /// Opens the panel and switches it to its stream screen.
    pub fn open() -> Result<Self> {
        let device = LcdDevice::open().context("Failed to open ASUS ROG X870E LCD panel over USB")?;
        device.enter_frame_stream().context("Failed to set LCD panel to Frame Stream mode")?;
        Ok(Self { device })
    }
}

impl FrameTransport for PanelTransport {
    fn send(&mut self, frame: &[u8]) -> Result<()> {
        Ok(self.device.send_stream_frame(frame)?)
    }

    fn wait_ready(&mut self, clock: &dyn Clock, settle: Duration) -> Result<()> {
        clock.sleep(settle);
        Ok(())
    }

    fn finish(&mut self) {
        let _ = self.device.set_mode(DisplayMode::DefaultWallpaper(0));
    }
}

#[cfg(test)]
pub mod mock {
    use super::*;
    use anyhow::bail;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    pub struct Log {
        /// When the transfer of each frame began, and the frame
        pub sent: Vec<(Duration, Vec<u8>)>,
        pub finished: u32,
    }

    /// A panel whose link needs `transfer` for a frame.
    pub struct MockTransport {
        pub clock: Box<dyn Clock>,
        pub transfer: Duration,
        /// Fails when this many frames were sent
        pub fail_after: Option<usize>,
        pub log: Arc<Mutex<Log>>,
    }

    impl FrameTransport for MockTransport {
        fn send(&mut self, frame: &[u8]) -> Result<()> {
            let mut log = self.log.lock().unwrap();
            if self.fail_after == Some(log.sent.len()) {
                bail!("unplugged");
            }
            log.sent.push((self.clock.now(), frame.to_vec()));
            drop(log);
            self.clock.sleep(self.transfer);
            Ok(())
        }

        fn wait_ready(&mut self, clock: &dyn Clock, settle: Duration) -> Result<()> {
            clock.sleep(settle);
            Ok(())
        }

        fn finish(&mut self) {
            self.log.lock().unwrap().finished += 1;
        }
    }
}
