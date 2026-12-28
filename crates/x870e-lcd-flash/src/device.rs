//! Access to the panel over USB, behind traits so that everything else can be tested
//! without a panel.

use std::cell::RefCell;
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use anyhow::ensure;
use anyhow::{bail, Context, Result};
use hidapi::{HidApi, HidDevice};
use rusb::{Device, DeviceHandle, GlobalContext};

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

/// A panel on the bus
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub product: u16,
    /// Where it is plugged in, as Linux names it, for example `8-9`. This stays the same when the
    /// panel restarts in another mode.
    pub port: String,
}

/// The panel that this run is about: the first one that was seen alone. Another panel never
/// takes its place, even if that is the only one after a restart.
#[derive(Debug, Default)]
pub struct Target(RefCell<Option<String>>);

impl Target {
    /// Product ids of what is on the bus. While the panel itself is away, others are left out,
    /// except for a Glacial.
    pub fn look(&self, found: &[Found]) -> Vec<u16> {
        let mut port = self.0.borrow_mut();
        if let (None, [only]) = (&*port, found) {
            *port = Some(only.port.clone());
        }
        let there = port.as_ref().is_none_or(|port| found.iter().any(|f| f.port == *port));
        let kept = found.iter().filter(|f| there || f.product == GLACIAL_PRODUCT_ID);
        kept.map(|f| f.product).collect()
    }

    fn port(&self) -> Result<String> {
        self.0.borrow().clone().context("no single panel was found yet")
    }
}

/// The USB bus and the clock.
pub trait Bus {
    /// Product ids of all panels on the bus as [`Target::look`] gives them, without opening any.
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
    target: Target,
}

/// The name of the port, as in `/sys/bus/usb/devices`
fn port(device: &Device<GlobalContext>) -> Result<String> {
    let ports: Vec<String> = device.port_numbers()?.iter().map(u8::to_string).collect();
    Ok(format!("{}-{}", device.bus_number(), ports.join(".")))
}

/// The control channel (`/dev/hidraw*`) of the panel at a port. `interface`: only this one.
/// `devices` is `/sys/bus/usb/devices`.
#[cfg(target_os = "linux")]
fn hidraw(devices: &Path, port: &str, product: u16, interface: Option<u8>) -> Result<PathBuf> {
    let list = |dir: &Path| -> Vec<PathBuf> {
        let mut paths: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
        paths.sort();
        paths
    };
    let number = |path: PathBuf| u16::from_str_radix(std::fs::read_to_string(path).ok()?.trim(), 16).ok();
    let device = devices.join(port);
    ensure!(
        number(device.join("idVendor")) == Some(ASUS_VENDOR_ID) && number(device.join("idProduct")) == Some(product),
        "there is no 0b05:{product:04x} at the USB port {port}"
    );
    list(&device)
        .iter()
        .filter(|dir| match (number(dir.join("bInterfaceNumber")), interface) {
            (Some(found), Some(wanted)) => found == u16::from(wanted),
            (found, _) => found.is_some(),
        })
        .flat_map(|dir| list(dir))
        .flat_map(|hid| list(&hid.join("hidraw")))
        .find_map(|path| Some(Path::new("/dev").join(path.file_name()?)))
        .with_context(|| format!("the control channel of the panel at the USB port {port} was not found"))
}

struct UsbLink {
    hid: HidDevice,
    usb: Option<DeviceHandle<GlobalContext>>,
}

impl UsbBus {
    pub fn new() -> Result<Self> {
        Ok(Self {
            hid: HidApi::new()?,
            start: Instant::now(),
            target: Target::default(),
        })
    }

    /// Opens the control channel of the panel at the port of the target, not of any panel.
    #[cfg(target_os = "linux")]
    fn open_hid(&self, product: u16, interface: Option<u8>) -> Result<HidDevice> {
        let path = hidraw(Path::new("/sys/bus/usb/devices"), &self.target.port()?, product, interface)?;
        let path = std::ffi::CString::new(path.into_os_string().into_encoded_bytes())?;
        self.hid.open_path(&path).context("cannot open the control channel")
    }

    #[cfg(not(target_os = "linux"))]
    fn open_hid(&self, product: u16, interface: Option<u8>) -> Result<HidDevice> {
        let api = HidApi::new()?;
        let fits = |number: i32| number == -1 || interface.is_none_or(|i| number == i32::from(i));
        api.device_list()
            .find(|d| d.vendor_id() == ASUS_VENDOR_ID && d.product_id() == product && fits(d.interface_number()))
            .context("the control channel was not found")?
            .open_device(&self.hid)
            .context("cannot open the control channel")
    }
}

impl Bus for UsbBus {
    fn panels(&self) -> Result<Vec<u16>> {
        let mut found = Vec::new();
        for device in rusb::devices()?.iter() {
            let Ok(desc) = device.device_descriptor() else { continue };
            let product = desc.product_id();
            let ours = [EXTREME_PRODUCT_ID, GLACIAL_PRODUCT_ID, UPDATE_PRODUCT_ID].contains(&product);
            if desc.vendor_id() == ASUS_VENDOR_ID && ours {
                found.push(Found { product, port: port(&device)? });
            }
        }
        Ok(self.target.look(&found))
    }

    fn open_normal(&self) -> Result<Box<dyn Link>> {
        let hid = self.open_hid(EXTREME_PRODUCT_ID, None)?;
        Ok(Box::new(UsbLink { hid, usb: None }))
    }

    fn open_update(&self) -> Result<Box<dyn Link>> {
        // HID control channel (interface 1)
        let hid = self.open_hid(UPDATE_PRODUCT_ID, Some(1))?;

        // Bulk channel (interface 0)
        let wanted = self.target.port()?;
        let device = rusb::devices()?
            .iter()
            .find(|dev| {
                dev.device_descriptor().is_ok_and(|desc| {
                    desc.vendor_id() == ASUS_VENDOR_ID && desc.product_id() == UPDATE_PRODUCT_ID
                }) && port(dev).is_ok_and(|port| port == wanted)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn at(product: u16, port: &str) -> Found {
        Found { product, port: port.into() }
    }

    #[test]
    fn another_panel_never_takes_the_place_of_the_first() {
        let target = Target::default();
        let (ours, other) = (at(EXTREME_PRODUCT_ID, "8-9"), at(UPDATE_PRODUCT_ID, "8-2"));
        assert!(target.port().is_err());
        // Two at once: neither of them is meant
        assert_eq!(target.look(&[ours.clone(), other.clone()]).len(), 2);
        assert!(target.port().is_err());
        assert_eq!(target.look(std::slice::from_ref(&ours)), [EXTREME_PRODUCT_ID]);
        assert_eq!(target.look(&[]), []);
        assert_eq!(target.look(std::slice::from_ref(&other)), [], "the only one, but not ours");
        assert_eq!(target.look(&[at(UPDATE_PRODUCT_ID, "8-9")]), [UPDATE_PRODUCT_ID]);
        assert_eq!(target.look(&[other, ours]).len(), 2, "still unclear");
        assert_eq!(target.look(&[at(GLACIAL_PRODUCT_ID, "1-1")]), [GLACIAL_PRODUCT_ID]);
        assert_eq!(target.port().unwrap(), "8-9");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_control_channel_is_that_of_the_port() {
        let root = std::env::temp_dir().join(format!("x870e-sysfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (port, product, raw) in [("8-2", "1c82", 3), ("8-9", "1c82", 7), ("8-9.1", "1c83", 9)] {
            let interface = root.join(port).join(format!("{port}:1.1"));
            std::fs::create_dir_all(interface.join(format!("0003:0B05:1C82.0001/hidraw/hidraw{raw}"))).unwrap();
            std::fs::create_dir_all(root.join(port).join(format!("{port}:1.0"))).unwrap();
            for (file, text) in [("idVendor", "0b05"), ("idProduct", product)] {
                std::fs::write(root.join(port).join(file), format!("{text}\n")).unwrap();
            }
            std::fs::write(interface.join("bInterfaceNumber"), "01\n").unwrap();
            std::fs::write(root.join(port).join(format!("{port}:1.0/bInterfaceNumber")), "00\n").unwrap();
        }
        let path = |port, product, interface| hidraw(&root, port, product, interface);
        assert_eq!(path("8-9", UPDATE_PRODUCT_ID, Some(1)).unwrap(), Path::new("/dev/hidraw7"));
        assert_eq!(path("8-2", UPDATE_PRODUCT_ID, Some(1)).unwrap(), Path::new("/dev/hidraw3"));
        assert_eq!(path("8-9.1", EXTREME_PRODUCT_ID, None).unwrap(), Path::new("/dev/hidraw9"));
        assert!(path("8-9", UPDATE_PRODUCT_ID, Some(0)).is_err());
        assert!(path("8-9", EXTREME_PRODUCT_ID, None).is_err());
        assert!(path("8-7", UPDATE_PRODUCT_ID, None).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Only looks at what the system lists, and opens nothing.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a panel in normal mode"]
    fn the_real_panel_is_found() {
        let bus = UsbBus::new().unwrap();
        assert_eq!(bus.panels().unwrap(), [EXTREME_PRODUCT_ID]);
        let port = bus.target.port().unwrap();
        let path = hidraw(Path::new("/sys/bus/usb/devices"), &port, EXTREME_PRODUCT_ID, None).unwrap();
        println!("{port} {}", path.display());
        assert!(path.exists());
    }
}
