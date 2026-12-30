//! The way frames take to the panel.

use std::time::Duration;

use anyhow::{Context, Result};
use x870e_lcd_core::jpeg_stream::{query_support, PanelLink, Support};
use x870e_lcd_core::{DisplayMode, Feature, LcdDevice};

use crate::clock::{Clock, SystemClock};
use crate::jpeg_transport::{check_capabilities, encode_frame, JpegTransport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// The panel could not take it now. A newer frame should follow.
    Skipped,
}

pub trait FrameTransport: Send {
    /// Sends one 720x1280 BGRA frame and returns when the panel has received it.
    fn send(&mut self, frame: &[u8]) -> Result<Delivery>;

    /// Waits until the panel can take another frame. `settle` is for a panel that does not
    /// report this; one that reports each frame it shows can wait for the report instead.
    fn wait_ready(&mut self, clock: &dyn Clock, settle: Duration) -> Result<()>;

    /// Whether the panel is known not to show the last frame, so that it must be sent again
    fn picture_lost(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// Whether the panel has the last frame but has not said yet what became of it
    fn picture_pending(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// Numbers for the user. `None` if there are only those of the sender.
    fn status(&self) -> Option<String> {
        None
    }

    /// Called once after the last frame.
    fn finish(&mut self);
}

/// What the user wants
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Method {
    /// JPEG frames if the firmware can take them, otherwise raw ones
    #[default]
    Auto,
    /// Raw frames with a wait after each, also with the custom firmware
    Raw,
}

/// How the frames are sent
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Jpeg,
    /// With the reason
    Raw(String),
}

impl Mode {
    pub fn message(&self) -> String {
        match self {
            Self::Jpeg => "Custom firmware found: sending JPEG frames at the panel's own pace.".into(),
            Self::Raw(why) => format!("Sending raw frames: {why}."),
        }
    }
}

/// Asks the firmware what it can do.
pub fn choose_mode(link: &mut dyn PanelLink) -> Result<(Mode, Option<x870e_lcd_core::jpeg_stream::Capabilities>)> {
    Ok(match query_support(link).context("Could not ask the panel for its abilities")? {
        Support::No => (Mode::Raw("the panel's firmware has no JPEG stream (stock or patched firmware)".into()), None),
        Support::NoAnswer => (Mode::Raw("the panel did not answer the question for a JPEG stream".into()), None),
        Support::Yes(capabilities) => match check_capabilities(&capabilities) {
            Ok(()) => (Mode::Jpeg, Some(capabilities)),
            Err(why) => (Mode::Raw(format!("the panel has a custom firmware, but {why}")), None),
        },
    })
}

/// Opens the panel. `Auto` takes the best way of sending its firmware offers.
pub fn open(method: Method) -> Result<(Box<dyn FrameTransport>, Mode)> {
    let mut device = LcdDevice::open_for(Feature::Streaming).context("Failed to open ASUS ROG X870E LCD panel over USB")?;
    let (mode, capabilities) = match method {
        Method::Auto => choose_mode(&mut device)?,
        Method::Raw => (Mode::Raw("this method was selected".into()), None),
    };
    let Some(capabilities) = capabilities else {
        return Ok((Box::new(PanelTransport::new(device)?), mode));
    };
    let port = device.port();
    let transport = JpegTransport::new(
        device,
        capabilities,
        // Only this panel: another one must not get the pictures without a new start.
        Box::new(move || LcdDevice::open_again(Feature::Streaming, port.as_ref().ok_or(x870e_lcd_core::LcdError::NoPanel)?)),
        Box::new(encode_frame),
        Box::new(SystemClock::new()),
    )?;
    Ok((Box::new(transport), mode))
}

/// Raw frames, for the stock and the patched firmware. Neither says when it has drawn a
/// frame, and a frame that arrives earlier overwrites the one being drawn.
pub struct PanelTransport {
    device: LcdDevice,
}

impl PanelTransport {
    /// Switches the panel to its stream screen.
    fn new(mut device: LcdDevice) -> Result<Self> {
        device.enter_frame_stream().context("Failed to set LCD panel to Frame Stream mode")?;
        Ok(Self { device })
    }
}

impl FrameTransport for PanelTransport {
    fn send(&mut self, frame: &[u8]) -> Result<Delivery> {
        self.device.send_stream_frame(frame)?;
        Ok(Delivery::Sent)
    }

    fn wait_ready(&mut self, clock: &dyn Clock, settle: Duration) -> Result<()> {
        clock.sleep(settle);
        Ok(())
    }

    fn finish(&mut self) {
        let _ = self.device.set_mode(DisplayMode::DefaultWallpaper(0));
    }
}

/// Stands in for a panel with the custom firmware when the window runs with `--demo`.
pub struct DemoTransport;

impl FrameTransport for DemoTransport {
    fn send(&mut self, _: &[u8]) -> Result<Delivery> {
        std::thread::sleep(Duration::from_millis(12));
        Ok(Delivery::Sent)
    }

    fn wait_ready(&mut self, clock: &dyn Clock, _settle: Duration) -> Result<()> {
        clock.sleep(Duration::from_millis(21));
        Ok(())
    }

    fn status(&self) -> Option<String> {
        Some("Demo, no panel".into())
    }

    fn finish(&mut self) {}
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
        fn send(&mut self, frame: &[u8]) -> Result<Delivery> {
            let mut log = self.log.lock().unwrap();
            if self.fail_after == Some(log.sent.len()) {
                bail!("unplugged");
            }
            log.sent.push((self.clock.now(), frame.to_vec()));
            drop(log);
            self.clock.sleep(self.transfer);
            Ok(Delivery::Sent)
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
