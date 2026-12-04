//! Scanners: what may be a module on this computer, and opening its AT
//! port. USB (vendor-specific interfaces from user space), Windows (COM
//! ports or WinUSB, `crate::windev`), a fixed serial device (`--tty`), and fake modules
//! for development and tests. Port of the Go `device.Scanner` family.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use modemist_at::port::Stream;
use modemist_profile::Registry;
use serde::Serialize;

use crate::usb;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A device that may be a module, as a scanner sees it.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Candidate {
    /// Changes when the device is plugged in again or re-enumerates (USB
    /// BUS.ADDR, or the tty path); the hub opens each key once.
    pub key: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub vid: u16,
    #[serde(skip_serializing_if = "is_zero")]
    pub pid: u16,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// Known to have no AT port (flashing mode, or a USB mode without one):
    /// listed, never probed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_at: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// USB bus and address (0 when not USB): to find the module's network
    /// interface on this computer.
    #[serde(skip)]
    pub bus: u32,
    #[serde(skip)]
    pub address: u8,
    /// Windows: the device's instance ID (finds it for ADB, and its network
    /// interface); empty elsewhere.
    #[serde(skip)]
    pub instance: String,
    /// Windows: drivers this computer lacks for it, and what can be done.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub drivers: Vec<crate::windev::DriverNeed>,
}

fn is_zero(v: &u16) -> bool {
    *v == 0
}

/// An opened AT port.
pub struct Opened {
    pub stream: Box<dyn Stream>,
    /// "usb 001.004 if2", "/dev/cu.usbmodem1101", …
    pub port: String,
}

/// Finds devices that may be modules and opens their AT port.
pub trait Scanner: Send + Sync {
    fn scan(&self) -> BoxFuture<'_, io::Result<Vec<Candidate>>>;
    fn open<'a>(&'a self, c: &'a Candidate) -> BoxFuture<'a, io::Result<Opened>>;
}

/// USB devices of known module vendors (or one picked by `--dev`).
pub struct UsbScanner {
    pub profiles: Arc<Registry>,
    /// "VID:PID" or "BUS.ADDR"; None = every module of a known vendor.
    pub only: Option<String>,
    /// AT interface number; None = probe.
    pub iface: Option<u8>,
    pub probe_timeout: Duration,
}

impl UsbScanner {
    pub fn new(profiles: Arc<Registry>) -> UsbScanner {
        UsbScanner { profiles, only: None, iface: None, probe_timeout: Duration::from_millis(800) }
    }

    fn selected(&self, d: &usb::Device) -> bool {
        match &self.only {
            Some(sel) => {
                d.key == *sel
                    || format!("{}.{}", d.bus, d.address) == *sel
                    || format!("{:04x}:{:04x}", d.vid, d.pid).eq_ignore_ascii_case(sel)
            }
            None => usb::is_cellular_vendor(d.vid),
        }
    }

    fn describe(&self, d: &usb::Device) -> Candidate {
        let mut c = Candidate { key: d.key.clone(), vid: d.vid, pid: d.pid, bus: d.bus, address: d.address, ..Default::default() };
        if let Some(name) = usb::download_mode(d.vid, d.pid) {
            c.name = name.to_string();
            c.no_at = true;
            c.reason = "flashing mode: no AT port".into();
        } else if let Some((p, mode)) = self.profiles.lookup_usb(d.vid, d.pid) {
            c.name = p.name.clone();
            if let Some(m) = mode {
                c.mode = format!("{} ({})", m.name, m.value);
                if m.no_at && self.iface.is_none() {
                    c.no_at = true;
                    c.reason = "this USB mode has no AT port".into();
                }
            }
        } else if let Some(v) = usb::vendor_name(d.vid) {
            c.name = v.to_string();
        }
        c
    }
}

impl Scanner for UsbScanner {
    fn scan(&self) -> BoxFuture<'_, io::Result<Vec<Candidate>>> {
        Box::pin(async move {
            let devs = tokio::task::spawn_blocking(|| usb::list(None)).await.map_err(io::Error::other)??;
            Ok(devs.iter().filter(|d| self.selected(d)).map(|d| self.describe(d)).collect())
        })
    }

    fn open<'a>(&'a self, c: &'a Candidate) -> BoxFuture<'a, io::Result<Opened>> {
        Box::pin(async move {
            let devs = tokio::task::spawn_blocking(|| usb::list(None)).await.map_err(io::Error::other)??;
            let d = devs
                .into_iter()
                .find(|d| d.key == c.key)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{}: gone", c.key)))?;
            let dev = d.open()?;
            let label = format!("usb {}", d.key);
            if let Some(n) = self.iface {
                let s = usb::UsbStream::open(&dev, n, format!("{label} if{n}"))?;
                let port = s.name.clone();
                return Ok(Opened { stream: Box::new(s), port });
            }
            let documented = self
                .profiles
                .lookup_usb(d.vid, d.pid)
                .and_then(|(_, m)| m.and_then(|m| m.at_interface))
                .and_then(|n| u8::try_from(n).ok());
            let cands = d.at_candidates(documented);
            let (s, _n) = usb::find_at(&dev, &label, &cands, self.probe_timeout).await?;
            let port = s.name.clone();
            Ok(Opened { stream: Box::new(s), port })
        })
    }
}

/// One serial device given by path (CDC ACM modules, Linux option driver
/// ports, a fake module's pseudo-terminal) or a COM port on Windows.
pub struct TtyScanner {
    pub path: String,
}

impl Scanner for TtyScanner {
    fn scan(&self) -> BoxFuture<'_, io::Result<Vec<Candidate>>> {
        Box::pin(async move {
            let com = modemist_at::port::com_port_name(&self.path).is_some();
            if com || self.path.starts_with("tcp://") || std::path::Path::new(&self.path).exists() {
                Ok(vec![Candidate { key: self.path.clone(), ..Default::default() }])
            } else {
                Ok(vec![])
            }
        })
    }

    fn open<'a>(&'a self, c: &'a Candidate) -> BoxFuture<'a, io::Result<Opened>> {
        Box::pin(async move {
            let stream = modemist_at::port::open(&c.key).await?;
            Ok(Opened { stream, port: c.key.clone() })
        })
    }
}

/// Fake modules on a fake USB bus (development and tests): they restart
/// like real ones (off the bus for a while, back under a new key).
pub struct FakeScanner {
    pub bus: modemist_fakemodem::fakeusb::FakeBus,
}

impl FakeScanner {
    /// `n` fake RM520N modules, as `modemist serve --fake N` sets them up:
    /// the second fresh from the shop (QMI, IMS and auto dial off), the third
    /// with an IoT SIM whose data needs the APN "cmiot". Outgoing calls are
    /// answered after 3 s.
    pub fn with_modules(n: usize) -> FakeScanner {
        use modemist_fakemodem::{Modem, fakeusb};
        let bus = fakeusb::FakeBus::new();
        for i in 1..=n {
            let imei = format!("8600000000000{i:02}");
            let m = match i {
                2 => {
                    let m = Modem::new_fresh();
                    m.set("AT+CGSN", [imei.as_str(), "OK"]);
                    m.set_iccid(&format!("8986000000000000{i:04}"));
                    m
                }
                3 => {
                    let m = fakeusb::with_imei(&imei);
                    m.set(r#"AT+QCFG="usbnet""#, [r#"+QCFG: "usbnet",1"#, "OK"]);
                    m.set(r#"AT+QMAP="MPDN_rule""#, [r#"+QMAP: "MPDN_rule",0,1,0,0,1"#, "OK"]);
                    m.set_iccid(&format!("8986000000000000{i:04}"));
                    m.require_apn("cmiot");
                    m.boot();
                    m
                }
                _ => fakeusb::with_imei(&imei),
            };
            m.set_auto_answer(Duration::from_secs(3));
            bus.reboot_on_command(&m, Duration::from_secs(3));
            bus.plug(&m);
        }
        FakeScanner { bus }
    }
}

impl Scanner for FakeScanner {
    fn scan(&self) -> BoxFuture<'_, io::Result<Vec<Candidate>>> {
        Box::pin(async move {
            Ok(self
                .bus
                .devices()
                .into_iter()
                .map(|d| Candidate { key: d.key.clone(), vid: d.vid, pid: d.pid, name: d.name.clone(), ..Default::default() })
                .collect())
        })
    }

    fn open<'a>(&'a self, c: &'a Candidate) -> BoxFuture<'a, io::Result<Opened>> {
        Box::pin(async move {
            let s = self.bus.open(&c.key)?;
            Ok(Opened { stream: Box::new(s), port: format!("fake:{}", c.key) })
        })
    }
}
