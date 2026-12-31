//! Low-level USB & HID device communication for the LCD panel.

use std::thread::sleep;
use std::time::Duration;
use thiserror::Error;
use tracing::{debug, info};

use crate::display_options::{self, DisplayOptions};
use crate::jpeg_stream::{query_screen, PanelLink, Report, ReportLink};
use crate::protocol::{
    self, upload, DisplayMode, HwLayout, LcdModel, ASUS_VENDOR_ID, BULK_CHUNK_SIZE, BULK_EP_IN,
    BULK_EP_OUT, CUSTOM_SLOT_COUNT, PACKET_LEN, SUPPORTED_PRODUCT_IDS,
};

#[derive(Error, Debug)]
pub enum LcdError {
    #[error("Device not found (VID: 0x{0:04x}, PID: 0x{1:04x})")]
    NotFound(u16, u16),
    #[error("No supported LCD panel found (0b05:1c83 of the X870E Extreme, 0b05:1d93 of the X870E Glacial)")]
    NoPanel,
    #[error("{0} is not available for the {name}: it has only been made for the panel of the {extreme}",
        name = .1.display_name(), extreme = LcdModel::Extreme.display_name())]
    Unsupported(Feature, LcdModel),
    #[error("HID API error: {0}")]
    Hid(#[from] hidapi::HidError),
    #[error("USB error: {0}")]
    Usb(#[from] rusb::Error),
    #[error("Bulk transfer timed out or failed: transferred {transferred}/{expected} bytes")]
    BulkTransferFailed {
        transferred: usize,
        expected: usize,
    },
    #[error("Flash operation timed out: {0}")]
    UploadTimeout(&'static str),
    #[error("Slot {0} does not exist: the panel has the custom image slots 0 to {max}", max = CUSTOM_SLOT_COUNT - 1)]
    InvalidSlot(u8),
    #[error("Panel: {0}")]
    Panel(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// Refuses slots the panel does not have, before anything is sent.
fn check_slot(slot: u8) -> Result<(), LcdError> {
    if slot < CUSTOM_SLOT_COUNT {
        Ok(())
    } else {
        Err(LcdError::InvalidSlot(slot))
    }
}

/// What needs more than ASUS's own settings, and with it the firmware of a certain panel
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    /// Raw and JPEG frames, and the diagnostics of the JPEG stream
    Streaming,
    /// Reading the preload image
    FlashBackup,
    /// Uploaded animations
    Animations,
}

impl std::fmt::Display for Feature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Streaming => "Streaming",
            Self::FlashBackup => "The backup of the preload image",
            Self::Animations => "Playing your own animations",
        })
    }
}

/// Refuses features that only exist for another panel, before anything is sent.
pub fn check_feature(model: LcdModel, feature: Feature) -> Result<(), LcdError> {
    match model {
        LcdModel::Extreme => Ok(()),
        LcdModel::Glacial => Err(LcdError::Unsupported(feature, model)),
    }
}

/// Longest time the panel may need to show its stream screen
const SCREEN_TIMEOUT: Duration = Duration::from_secs(5);

pub struct LcdDevice {
    hid: hidapi::HidDevice,
    usb_handle: rusb::DeviceHandle<rusb::GlobalContext>,
    model: LcdModel,
}

/// Chooses the panel to use from the vendor id, product id and interface number of each HID
/// device. With both models present it is the Extreme, whatever the order of the list. The
/// control channel is interface 1; -1 means that the system does not tell. Another interface
/// is only taken if a model has no such entry.
fn choose_panel(devices: &[(u16, u16, i32)]) -> Option<(usize, LcdModel)> {
    SUPPORTED_PRODUCT_IDS.iter().find_map(|&pid| {
        let of_model = |&(vendor, product, _): &(u16, u16, i32)| vendor == ASUS_VENDOR_ID && product == pid;
        let index = devices
            .iter()
            .position(|d| of_model(d) && matches!(d.2, 1 | -1))
            .or_else(|| devices.iter().position(of_model))?;
        Some((index, LcdModel::from_product_id(pid)?))
    })
}

/// Where a panel is plugged in: the bus and the ports of the hubs. It stays the same when the panel
/// restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbPort(u8, Vec<u8>);

impl UsbPort {
    fn of(device: &rusb::Device<rusb::GlobalContext>) -> Option<Self> {
        Some(Self(device.bus_number(), device.port_numbers().ok()?))
    }
}

/// Refuses all but a single panel at this port. With a second one, nobody knows whether the
/// control channel and the bulk channel would belong to the same.
fn check_same_panel(found: &[Option<UsbPort>], port: &UsbPort, product: u16) -> Result<(), LcdError> {
    match found {
        [] => Err(LcdError::NotFound(ASUS_VENDOR_ID, product)),
        [Some(only)] if only == port => Ok(()),
        _ => Err(LcdError::Panel("it is not clear whether this is the same panel as before".into())),
    }
}

/// Opens the HID control channel of the panel, unless its model does not have the feature.
/// Other programs can use the channel at the same time.
fn open_hid(feature: Option<Feature>) -> Result<(hidapi::HidDevice, LcdModel), LcdError> {
    let hid_api = hidapi::HidApi::new()?;
    let devices: Vec<_> = hid_api.device_list().collect();
    let ids: Vec<_> =
        devices.iter().map(|d| (d.vendor_id(), d.product_id(), d.interface_number())).collect();
    let (index, model) = choose_panel(&ids).ok_or(LcdError::NoPanel)?;
    if let Some(feature) = feature {
        check_feature(model, feature)?;
    }
    Ok((devices[index].open_device(&hid_api)?, model))
}

fn read_report(hid: &hidapi::HidDevice, timeout: Duration) -> Result<Option<Report>, LcdError> {
    let mut report = [0; PACKET_LEN];
    // Rounded up: 0 would only look, and a loop around it would never sleep.
    let ms = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    let length = hid.read_timeout(&mut report, ms)?;
    Ok((length > 0).then_some(report))
}

/// Only the HID control channel, which works while another program streams
pub struct HidChannel(hidapi::HidDevice);

impl HidChannel {
    /// For the diagnostics of the stream, so only for a panel that can have it
    pub fn open() -> Result<Self, LcdError> {
        Ok(Self(open_hid(Some(Feature::Streaming))?.0))
    }
}

impl ReportLink for HidChannel {
    fn write_report(&mut self, report: &Report) -> Result<(), LcdError> {
        self.0.write(report)?;
        Ok(())
    }

    fn read_report(&mut self, timeout: Duration) -> Result<Option<Report>, LcdError> {
        read_report(&self.0, timeout)
    }
}

impl ReportLink for LcdDevice {
    fn write_report(&mut self, report: &Report) -> Result<(), LcdError> {
        self.hid.write(report)?;
        Ok(())
    }

    fn read_report(&mut self, timeout: Duration) -> Result<Option<Report>, LcdError> {
        read_report(&self.hid, timeout)
    }
}

impl PanelLink for LcdDevice {
    fn write_bulk(&mut self, data: &[u8], timeout: Duration) -> Result<usize, LcdError> {
        match self.usb_handle.write_bulk(BULK_EP_OUT, data, timeout) {
            Err(rusb::Error::Timeout) => Ok(0),
            result => Ok(result?),
        }
    }

    fn read_bulk(&mut self, data: &mut [u8], timeout: Duration) -> Result<usize, LcdError> {
        match self.usb_handle.read_bulk(BULK_EP_IN, data, timeout) {
            Err(rusb::Error::Timeout) => Ok(0),
            result => Ok(result?),
        }
    }
}

impl LcdDevice {
    /// Returns the detected motherboard LCD model.
    pub fn model(&self) -> LcdModel {
        self.model
    }

    /// Refuses a feature that this panel cannot have, for a device that is already open.
    pub fn require(&self, feature: Feature) -> Result<(), LcdError> {
        check_feature(self.model, feature)
    }

    /// Discovers and opens both the HID control channel and Bulk USB channel.
    pub fn open() -> Result<Self, LcdError> {
        Self::open_with(None)
    }

    /// Like [`Self::open`], but refuses a panel without the feature before it is opened.
    pub fn open_for(feature: Feature) -> Result<Self, LcdError> {
        Self::open_with(Some(feature))
    }

    /// Where this panel is plugged in, if the system tells
    pub fn port(&self) -> Option<UsbPort> {
        UsbPort::of(&self.usb_handle.device())
    }

    /// Like [`Self::open_for`], but only the Extreme's panel that was at this port before.
    pub fn open_again(feature: Feature, port: &UsbPort) -> Result<Self, LcdError> {
        let product = LcdModel::Extreme.product_id();
        let is_panel = |device: &rusb::Device<_>| {
            device.device_descriptor().is_ok_and(|d| d.vendor_id() == ASUS_VENDOR_ID && d.product_id() == product)
        };
        let found: Vec<_> = rusb::devices()?.iter().filter(is_panel).map(|d| UsbPort::of(&d)).collect();
        check_same_panel(&found, port, product)?;
        let device = Self::open_for(feature)?;
        // It can have changed since then.
        check_same_panel(&[device.port()], port, product)?;
        Ok(device)
    }

    fn open_with(feature: Option<Feature>) -> Result<Self, LcdError> {
        let (hid_device, model) = open_hid(feature)?;

        let target_pid = model.product_id();
        let usb_handle = open_bulk_handle(target_pid)?;

        info!(
            "Successfully opened ASUS {} Motherboard LCD Panel (0b05:{:04x})",
            model.display_name(),
            model.product_id()
        );
        Ok(Self {
            hid: hid_device,
            usb_handle,
            model,
        })
    }

    /// Sends a 65-byte HID packet over the command channel
    pub fn send_hid_packet(&self, packet: &[u8; PACKET_LEN]) -> Result<(), LcdError> {
        self.hid.write(packet)?;
        sleep(Duration::from_millis(5));
        Ok(())
    }

    /// Turns display off, or sets mode (static image, animation, or hardware monitor)
    pub fn set_mode(&self, mode: DisplayMode) -> Result<(), LcdError> {
        if let DisplayMode::CustomSlot(slot) | DisplayMode::StaticImage(slot) = mode {
            check_slot(slot)?;
        }
        if mode == DisplayMode::FrameStream {
            check_feature(self.model, Feature::Streaming)?;
        }
        debug!("Setting display mode to {:?}", mode);
        let sync = protocol::packet_sync();
        self.send_hid_packet(&sync)?;

        let pkt = protocol::packet_set_mode(mode);
        self.send_hid_packet(&pkt)?;
        Ok(())
    }

    /// The brightness and the other display settings that the panel has saved
    pub fn display_options(&mut self) -> Result<DisplayOptions, LcdError> {
        DisplayOptions::read(self)
    }

    /// Sets the backlight brightness (0-100%), and whether the panel shows something while the PC
    /// sleeps or is off. What is `None` stays. The panel writes this to its flash on every call.
    pub fn set_display_options(&mut self, brightness: Option<u8>, standby: Option<bool>) -> Result<(), LcdError> {
        debug!("Setting brightness to {brightness:?}, screen on standby: {standby:?}");
        display_options::set_display_options(self, brightness, standby)
    }

    /// Configures hardware monitor layout and visual theme
    pub fn init_hw_monitor(&self, layout: HwLayout, theme: u8) -> Result<(), LcdError> {
        self.send_hid_packet(&protocol::packet_sync())?;
        self.send_hid_packet(&protocol::packet_hw_layout(layout, theme))?;
        self.send_hid_packet(&protocol::packet_set_mode(DisplayMode::HardwareMonitor))?;
        Ok(())
    }

    /// Updates label and value in a specific hardware monitor slot
    pub fn update_telemetry_slot(&self, slot: u8, label: &str, value: &str) -> Result<(), LcdError> {
        let pkt = protocol::packet_telemetry(slot, label, value);
        self.send_hid_packet(&pkt)?;
        Ok(())
    }

    /// Drains any pending HID input reports from the controller
    pub fn drain_hid(&self) {
        let mut buf = [0u8; 65];
        while let Ok(n) = self.hid.read_timeout(&mut buf, 20) {
            if n == 0 {
                break;
            }
        }
    }

    /// Waits for an expected HID interrupt report matching a predicate, with timeout.
    pub fn wait_for_report<F>(&self, timeout: Duration, predicate: F) -> Result<[u8; 65], LcdError>
    where
        F: Fn(&[u8]) -> bool,
    {
        let mut buf = [0u8; 65];
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if let Ok(n) = self.hid.read_timeout(&mut buf, 50) {
                if n > 0 && predicate(&buf[..n]) {
                    return Ok(buf);
                }
            }
        }
        Err(LcdError::UploadTimeout("Timed out waiting for expected report from controller"))
    }

    /// Explicitly deletes a custom image stored in SPI flash for a specific slot
    pub fn delete_custom_image_slot(&self, slot: u8) -> Result<(), LcdError> {
        check_slot(slot)?;
        info!("Erasing custom image from motherboard SPI flash slot {}...", slot);
        self.drain_hid();

        let (p1, p2) = upload::step0_delete_slot(slot);
        self.send_hid_packet(&p1)?;
        sleep(Duration::from_millis(50));
        self.send_hid_packet(&p2)?;

        // Wait for flash erase ACK (ee 13 00 03)
        let _ = self.wait_for_report(Duration::from_secs(4), |buf| {
            buf.len() >= 4 && buf[0] == 0xee && buf[1] == 0x13 && buf[3] == 0x03
        });

        // Safe exit from flash programming mode
        self.send_hid_packet(&upload::step7_exit())?;
        sleep(Duration::from_millis(50));

        self.send_hid_packet(&protocol::packet_sync())?;
        sleep(Duration::from_millis(50));
        self.set_mode(DisplayMode::DefaultWallpaper(0))?;
        info!("Custom image slot {} successfully erased. Active mode reverted to default wallpaper.", slot);
        Ok(())
    }

    /// Explicitly deletes custom image slot 0 (backward compatibility)
    pub fn delete_custom_image(&self) -> Result<(), LcdError> {
        self.delete_custom_image_slot(0)
    }

    /// Alias for delete_custom_image_slot
    pub fn delete_image_slot(&self, slot: u8) -> Result<(), LcdError> {
        self.delete_custom_image_slot(slot)
    }

    /// Uploads a raw JPEG image buffer and displays it on the screen
    pub fn upload_and_display_jpeg(&self, jpeg_data: &[u8], target_slot: u8) -> Result<(), LcdError> {
        check_slot(target_slot)?;
        let total_len = jpeg_data.len() as u32;
        info!("Beginning JPEG upload to custom LCD slot {} ({} bytes)", target_slot, total_len);

        self.drain_hid();

        // 1. Upload Handshake (matches official Armoury Crate packet sequence)
        self.send_hid_packet(&upload::step1_prep())?;
        let _ = self.wait_for_report(Duration::from_millis(1000), |buf| {
            buf.len() >= 2 && buf[0] == 0xee && buf[1] == 0x12
        });

        self.send_hid_packet(&upload::step2_sync())?;
        sleep(Duration::from_millis(50));
        self.drain_hid();

        self.send_hid_packet(&upload::step3_enable(target_slot))?;
        sleep(Duration::from_millis(50));
        self.drain_hid();

        self.send_hid_packet(&upload::step4_start())?;
        let _ = self.wait_for_report(Duration::from_millis(1000), |buf| {
            buf.len() >= 4 && buf[0] == 0xee && buf[1] == 0x13 && buf[3] == 0x01
        });

        self.send_hid_packet(&upload::step5_size_header(total_len))?;
        sleep(Duration::from_millis(50));
        self.drain_hid();

        // 2. Pad payload to 4096-byte blocks for USB DMA controller
        let padded_len = (jpeg_data.len() + BULK_CHUNK_SIZE - 1) / BULK_CHUNK_SIZE * BULK_CHUNK_SIZE;
        let mut padded_buffer = Vec::with_capacity(padded_len);
        padded_buffer.extend_from_slice(jpeg_data);
        padded_buffer.resize(padded_len, 0);

        // 3. Stream data over Bulk Endpoint 2 OUT with lockstep ACK
        let mut offset = 0;
        let timeout = Duration::from_secs(5);
        while offset < padded_buffer.len() {
            let chunk = &padded_buffer[offset..offset + BULK_CHUNK_SIZE];
            let transferred = self.usb_handle.write_bulk(BULK_EP_OUT, chunk, timeout)?;
            if transferred != chunk.len() {
                return Err(LcdError::BulkTransferFailed {
                    transferred,
                    expected: chunk.len(),
                });
            }
            offset += BULK_CHUNK_SIZE;
            
            // Wait for MCU SPI flash write ACK (ee 14) for this chunk
            self.wait_for_report(Duration::from_millis(2000), |buf| {
                buf.len() >= 2 && buf[0] == 0xee && buf[1] == 0x14
            })?;
        }

        sleep(Duration::from_millis(50));

        // 4. Finalize upload & wait for flash write completion ACK (ee 13 00 ff)
        self.send_hid_packet(&upload::step6_finalize())?;
        self.wait_for_report(Duration::from_secs(5), |buf| {
            buf.len() >= 4 && buf[0] == 0xee && buf[1] == 0x13 && buf[3] == 0xff
        })?;

        // 5. Exit flash programming mode safely
        self.send_hid_packet(&upload::step7_exit())?;
        sleep(Duration::from_millis(50));

        self.send_hid_packet(&protocol::packet_sync())?;
        sleep(Duration::from_millis(50));

        // 6. Switch to the uploaded custom static image slot
        self.set_mode(DisplayMode::CustomSlot(target_slot))?;
        info!("JPEG upload completed successfully and activated on custom slot {}", target_slot);
        Ok(())
    }

    /// Switches the LCD panel to live uncompressed video frame streaming mode (Mode 0x20)
    ///
    /// Returns when the panel shows it. Unless patched, the firmware first clears two
    /// frames of memory, and refuses frames until that is done.
    pub fn enter_frame_stream(&mut self) -> Result<(), LcdError> {
        info!("Switching LCD panel to Live Frame Stream mode (0x20)...");
        let screen = protocol::packet_set_mode(DisplayMode::FrameStream)[2];
        // The command would build a screen that is already shown again.
        if query_screen(self)? != Some(screen) {
            self.set_mode(DisplayMode::FrameStream)?;
            let start = std::time::Instant::now();
            loop {
                sleep(Duration::from_millis(100));
                match query_screen(self)? {
                    Some(shown) if shown != screen => {}
                    // Without an answer to go by, the first frame has to show it.
                    _ => break,
                }
                if start.elapsed() > SCREEN_TIMEOUT {
                    return Err(LcdError::Panel("it does not show its stream screen".into()));
                }
            }
        }
        self.drain_hid();
        Ok(())
    }

    /// Sends a single raw 720x1280 BGRA8888 uncompressed video frame (3,686,400 bytes)
    /// to the LCD panel over USB Bulk Endpoint 2 with automatic safety pacing.
    pub fn send_stream_frame(&self, bgra_data: &[u8]) -> Result<(), LcdError> {
        check_feature(self.model, Feature::Streaming)?;
        if bgra_data.len() != protocol::FRAME_RAW_SIZE {
            return Err(LcdError::BulkTransferFailed {
                transferred: bgra_data.len(),
                expected: protocol::FRAME_RAW_SIZE,
            });
        }

        self.drain_hid();

        // 1. Announce frame size to LCD firmware
        let announce = protocol::packet_announce_stream_frame(protocol::FRAME_RAW_SIZE as u32);
        self.send_hid_packet(&announce)?;

        // 2. Wait for ACK from controller (0xec 0x7f 0x00 ...)
        let reply = self.wait_for_report(Duration::from_millis(500), |buf| {
            buf.len() >= 3 && buf[0] == 0xec && buf[1] == 0x7f
        })?;
        if reply[2] != 0 {
            return Err(LcdError::Panel(format!("it refused a raw frame (status {})", reply[2])));
        }

        // 3. Write raw 3.68 MB frame data via USB Bulk Endpoint 2 OUT
        let transferred = self.usb_handle.write_bulk(
            BULK_EP_OUT,
            bgra_data,
            Duration::from_secs(2),
        )?;

        if transferred != bgra_data.len() {
            return Err(LcdError::BulkTransferFailed {
                transferred,
                expected: bgra_data.len(),
            });
        }

        Ok(())
    }
}

/// Opens the USB bulk interface for the target product ID.
fn open_bulk_handle(target_pid: u16) -> Result<rusb::DeviceHandle<rusb::GlobalContext>, LcdError> {
    for dev in rusb::devices()?.iter() {
        let desc = match dev.device_descriptor() {
            Ok(d) => d,
            Err(_) => continue,
        };
        if desc.vendor_id() == ASUS_VENDOR_ID && desc.product_id() == target_pid {
            let handle = dev.open()?;
            let _ = handle.set_auto_detach_kernel_driver(true);
            handle.claim_interface(0)?;
            return Ok(handle);
        }
    }
    Err(LcdError::NotFound(ASUS_VENDOR_ID, target_pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXTREME: (u16, u16, i32) = (0x0b05, 0x1c83, 1);
    const GLACIAL: (u16, u16, i32) = (0x0b05, 0x1d93, 1);
    /// Another ASUS device, another vendor with the same product, the panel's update mode
    const OTHERS: [(u16, u16, i32); 3] = [(0x0b05, 0x19af, 1), (0x1234, 0x1d93, 1), (0x0b05, 0x1c82, 1)];

    #[test]
    fn the_panel_that_is_present_is_chosen() {
        let [a, b, c] = OTHERS;
        assert_eq!(choose_panel(&[a, b, EXTREME, c]), Some((2, LcdModel::Extreme)));
        assert_eq!(choose_panel(&[a, b, c, GLACIAL]), Some((3, LcdModel::Glacial)));
    }

    #[test]
    fn only_the_same_panel_is_opened_again() {
        let port = |bus, ports: &[u8]| Some(UsbPort(bus, ports.to_vec()));
        let before = UsbPort(8, vec![9]);
        let check = |found: &[Option<UsbPort>]| check_same_panel(found, &before, 0x1c83);
        assert!(check(&[port(8, &[9])]).is_ok());
        assert!(matches!(check(&[]), Err(LcdError::NotFound(0x0b05, 0x1c83))));
        for other in [port(8, &[9, 1]), port(1, &[9]), None] {
            assert!(check(&[other.clone()]).is_err());
            assert!(check(&[port(8, &[9]), other]).is_err());
        }
    }

    #[test]
    fn with_both_panels_the_extreme_is_chosen() {
        assert_eq!(choose_panel(&[EXTREME, GLACIAL]), Some((0, LcdModel::Extreme)));
        assert_eq!(choose_panel(&[GLACIAL, EXTREME]), Some((1, LcdModel::Extreme)));
        let unnumbered = (EXTREME.0, EXTREME.1, -1);
        assert_eq!(choose_panel(&[GLACIAL, unnumbered]), Some((1, LcdModel::Extreme)));
    }

    #[test]
    fn without_a_panel_nothing_is_chosen() {
        assert_eq!(choose_panel(&[]), None);
        assert_eq!(choose_panel(&OTHERS), None);
        let error = LcdError::NoPanel.to_string();
        assert!(error.contains("0b05:1c83") && error.contains("0b05:1d93"));
    }

    #[test]
    fn the_udev_rules_cover_all_panels() {
        // The number matters: systemd applies the uaccess tag in 73-seat-late.rules.
        let rules = include_str!("../../../udev/70-x870e-lcd.rules");
        let mut lines = rules.lines().filter(|l| !l.is_empty() && !l.starts_with('#'));
        assert!(lines.all(|l| l.ends_with(r#"TAG+="uaccess""#) && !l.contains("MODE")), "no access for everybody");
        for pid in SUPPORTED_PRODUCT_IDS {
            for rule in [format!("ATTR{{idProduct}}==\"{pid:04x}\""), format!("ATTRS{{idProduct}}==\"{pid:04x}\"")] {
                assert!(rules.contains(&rule), "{rule}");
            }
        }
    }

    #[test]
    fn the_control_interface_comes_first() {
        let bulk = (GLACIAL.0, GLACIAL.1, 0);
        assert_eq!(choose_panel(&[bulk, GLACIAL]), Some((1, LcdModel::Glacial)));
        assert_eq!(choose_panel(&[bulk]), Some((0, LcdModel::Glacial)));
    }

    #[test]
    fn the_glacial_has_only_what_asus_provides() {
        for feature in [Feature::Streaming, Feature::FlashBackup, Feature::Animations] {
            assert!(check_feature(LcdModel::Extreme, feature).is_ok());
            assert!(check_feature(LcdModel::Glacial, feature).is_err());
        }
        assert_eq!(
            check_feature(LcdModel::Glacial, Feature::Streaming).unwrap_err().to_string(),
            "Streaming is not available for the ROG Crosshair X870E Glacial (Experimental): it has \
             only been made for the panel of the ROG Crosshair X870E Extreme"
        );
    }

    #[test]
    fn slots_the_panel_does_not_have_are_refused() {
        assert!(check_slot(0).is_ok() && check_slot(31).is_ok());
        let error = check_slot(32).unwrap_err().to_string();
        assert_eq!(error, "Slot 32 does not exist: the panel has the custom image slots 0 to 31");
    }
}
