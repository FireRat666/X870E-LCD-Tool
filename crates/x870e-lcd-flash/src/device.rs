//! Access to the panel over USB, behind traits so that everything else can be tested
//! without a panel.

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use hidapi::{HidApi, HidDevice};
use rusb::{DeviceHandle, GlobalContext};

pub const ASUS_VENDOR_ID: u16 = 0x0b05;
/// Panel of the ROG Crosshair X870E Extreme in normal mode ("Motherboard LCD Panel")
pub const EXTREME_PRODUCT_ID: u16 = 0x1c83;
/// Panel of the ROG Crosshair X870E Glacial in normal mode
pub const GLACIAL_PRODUCT_ID: u16 = 0x1d93;
/// Bootloader ("Motherboard LCD Panel Update Mode"). Does not tell which board it is.
pub const UPDATE_PRODUCT_ID: u16 = 0x1c82;

const BULK_EP_OUT: u8 = 0x02;

/// An open connection to the panel.
pub trait Link {
    fn write(&self, report: &[u8]) -> Result<()>;
    /// Returns the number of bytes, 0 when nothing came in time.
    fn read(&self, buf: &mut [u8], timeout: Duration) -> Result<usize>;
    fn write_bulk(&self, data: &[u8], timeout: Duration) -> Result<usize>;
}

/// The USB bus and the clock.
pub trait Bus {
    /// Product ids of all panels on the bus, without opening any of them.
    fn panels(&self) -> Result<Vec<u16>>;
    /// Opens the control channel of an Extreme's panel in normal mode.
    fn open_normal(&self) -> Result<Box<dyn Link>>;
    /// Opens the control and the bulk channel of a panel in Update Mode.
    fn open_update(&self) -> Result<Box<dyn Link>>;
    fn now(&self) -> Duration;
    fn sleep(&self, time: Duration);
}

pub struct UsbBus {
    hid: HidApi,
    start: Instant,
}

struct UsbLink {
    hid: HidDevice,
    usb: Option<DeviceHandle<GlobalContext>>,
}

impl UsbBus {
    pub fn new() -> Result<Self> {
        Ok(Self {
            hid: HidApi::new_without_enumerate()?,
            start: Instant::now(),
        })
    }
}

impl Bus for UsbBus {
    fn panels(&self) -> Result<Vec<u16>> {
        Ok(rusb::devices()?
            .iter()
            .filter_map(|device| device.device_descriptor().ok())
            .filter(|desc| desc.vendor_id() == ASUS_VENDOR_ID)
            .map(|desc| desc.product_id())
            .filter(|id| [EXTREME_PRODUCT_ID, GLACIAL_PRODUCT_ID, UPDATE_PRODUCT_ID].contains(id))
            .collect())
    }

    fn open_normal(&self) -> Result<Box<dyn Link>> {
        let hid = self.hid.open(ASUS_VENDOR_ID, EXTREME_PRODUCT_ID)?;
        Ok(Box::new(UsbLink { hid, usb: None }))
    }

    fn open_update(&self) -> Result<Box<dyn Link>> {
        // HID control channel (interface 1)
        let api = HidApi::new()?;
        let hid = api
            .device_list()
            .find(|dev| {
                dev.vendor_id() == ASUS_VENDOR_ID
                    && dev.product_id() == UPDATE_PRODUCT_ID
                    && [1, -1].contains(&dev.interface_number())
            })
            .context("the control channel of the update mode was not found")?
            .open_device(&api)
            .context("cannot open the control channel")?;

        // Bulk channel (interface 0)
        let device = rusb::devices()?
            .iter()
            .find(|dev| {
                dev.device_descriptor().is_ok_and(|desc| {
                    desc.vendor_id() == ASUS_VENDOR_ID && desc.product_id() == UPDATE_PRODUCT_ID
                })
            })
            .context("the bulk channel of the update mode was not found")?;
        let usb = device.open().context("cannot open the bulk channel")?;
        let _ = usb.set_auto_detach_kernel_driver(true);
        usb.claim_interface(0)?;
        Ok(Box::new(UsbLink { hid, usb: Some(usb) }))
    }

    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

impl Link for UsbLink {
    fn write(&self, report: &[u8]) -> Result<()> {
        self.hid.write(report)?;
        Ok(())
    }

    fn read(&self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
        Ok(self.hid.read_timeout(buf, timeout.as_millis() as i32)?)
    }

    fn write_bulk(&self, data: &[u8], timeout: Duration) -> Result<usize> {
        match &self.usb {
            Some(usb) => Ok(usb.write_bulk(BULK_EP_OUT, data, timeout)?),
            None => bail!("no bulk channel in normal mode"),
        }
    }
}
