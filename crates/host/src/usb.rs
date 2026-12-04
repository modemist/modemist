//! USB: listing devices, guessing which interface is the AT port, and
//! opening a vendor-specific bulk interface as an AT byte stream from user
//! space (no driver, no root on macOS; Linux needs access to the device
//! node; Android hands over a file descriptor).
//!
//! Port of the Go `usb`, `modem` (candidates, probe) and `port` (USB part)
//! packages, on nusb instead of libusb.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use nusb::MaybeFuture;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Vendors whose USB devices are cellular modules. Only these are probed
/// automatically, so "AT" is never sent to an Arduino or a printer.
pub const VENDORS: &[(u16, &str)] = &[
    (0x2C7C, "Quectel"),
    (0x2CB7, "Fibocom"),
    (0x2CA3, "DJI"),
    (0x1508, "Fibocom"),
    (0x1E0E, "SIMCom"),
    (0x1BC7, "Telit"),
    (0x1199, "Sierra Wireless"),
    (0x05C6, "Qualcomm"),
    (0x12D1, "Huawei"),
    (0x19D2, "ZTE"),
    (0x2DEE, "MeiG"),
    (0x1782, "UNISOC"),
];

/// Flashing modes: known IDs with no AT port at all.
pub const DOWNLOAD_MODES: &[(u16, u16, &str)] = &[
    (0x05C6, 0x9008, "Qualcomm emergency download (EDL)"),
    (0x1782, 0x4D00, "UNISOC download mode"),
];

pub fn vendor_name(vid: u16) -> Option<&'static str> {
    VENDORS.iter().find(|v| v.0 == vid).map(|v| v.1)
}

pub fn is_cellular_vendor(vid: u16) -> bool {
    vendor_name(vid).is_some()
}

pub fn download_mode(vid: u16, pid: u16) -> Option<&'static str> {
    DOWNLOAD_MODES.iter().find(|m| m.0 == vid && m.1 == pid).map(|m| m.2)
}

const CLASS_CDC: u8 = 0x02;
const CLASS_VENDOR: u8 = 0xFF;
const SUBCLASS_ACM: u8 = 0x02;
const SUBCLASS_ADB: u8 = 0x42;
const PROTOCOL_ADB: u8 = 0x01;
const PROTOCOL_QCDIAG: u8 = 0x30;

/// One interface of a device (its first alternate setting).
#[derive(Clone, Debug, Serialize)]
pub struct Interface {
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

impl Interface {
    pub fn is_adb(&self) -> bool {
        self.class == CLASS_VENDOR && self.subclass == SUBCLASS_ADB && self.protocol == PROTOCOL_ADB
    }

    /// Our guess at what the interface is.
    pub fn role(&self) -> String {
        match (self.class, self.subclass, self.protocol) {
            _ if self.is_adb() => "adb".into(),
            (CLASS_VENDOR, 0xFF, PROTOCOL_QCDIAG) => "diag?".into(),
            (CLASS_VENDOR, _, _) => "vendor".into(),
            (CLASS_CDC, SUBCLASS_ACM, _) => "cdc-acm (OS serial driver)".into(),
            (CLASS_CDC, 0x06, _) => "cdc-ecm (network)".into(),
            (CLASS_CDC, 0x0D, _) => "cdc-ncm (network)".into(),
            (CLASS_CDC, 0x0E, _) => "cdc-mbim (network)".into(),
            (0xE0, 0x01, 0x03) | (0xEF, 0x04, 0x01) => "rndis (network)".into(),
            (0x0A, _, _) => "cdc-data".into(),
            (0x01, _, _) => "audio".into(),
            (c, _, _) => format!("class {c:02x}"),
        }
    }
}

/// A USB device as listed.
#[derive(Clone, Debug, Serialize)]
pub struct Device {
    /// "BBB.AAA": bus and address; changes when the device re-enumerates.
    pub key: String,
    pub bus: u32,
    pub address: u8,
    pub vid: u16,
    pub pid: u16,
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
    pub interfaces: Vec<Interface>,
    /// Windows: the device's instance ID; empty elsewhere.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instance: String,
    #[serde(skip)]
    info: Option<nusb::DeviceInfo>,
}

impl Device {
    /// Vendor-specific interfaces worth probing with "AT", best first: the
    /// documented AT interface, then other vendor interfaces in number
    /// order, network-looking ones (ff/ff/ff) later, DIAG last, ADB never.
    /// CDC ACM interfaces belong to the OS serial driver (open as a tty).
    pub fn at_candidates(&self, documented: Option<u8>) -> Vec<u8> {
        let mut cs: Vec<(u8, u8)> = self
            .interfaces
            .iter()
            .filter(|i| i.class == CLASS_VENDOR && !i.is_adb())
            .map(|i| {
                let score = if Some(i.number) == documented {
                    0
                } else if i.protocol == PROTOCOL_QCDIAG {
                    20
                } else if i.subclass == 0xFF && i.protocol == 0xFF {
                    15 // usually QMI / RMNET network on Qualcomm modules
                } else {
                    10
                };
                (score, i.number)
            })
            .collect();
        cs.sort();
        cs.into_iter().map(|c| c.1).collect()
    }

    /// Whether the device has a CDC ACM interface (AT may live there; the OS
    /// shows it as /dev/cu.usbmodem… or /dev/ttyACM…).
    pub fn has_acm(&self) -> bool {
        self.interfaces.iter().any(|i| i.class == CLASS_CDC && i.subclass == SUBCLASS_ACM)
    }

    /// Opens the device (shared; nothing is claimed yet).
    pub fn open(&self) -> io::Result<nusb::Device> {
        let info = self.info.as_ref().ok_or_else(|| io::Error::other("device was not listed on this system"))?;
        info.open().wait().map_err(io::Error::other)
    }
}

#[cfg(not(target_os = "android"))]
fn bus_of(d: &nusb::DeviceInfo) -> u32 {
    #[cfg(target_os = "macos")]
    {
        d.location_id() >> 24
    }
    #[cfg(target_os = "linux")]
    {
        d.busnum() as u32
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        u32::from_str_radix(d.bus_id(), 16).unwrap_or(0)
    }
}

/// Lists USB devices; `keep` filters by VID:PID (None = all). Not on
/// Android, where the app lists devices through the system (Kotlin).
#[cfg(target_os = "android")]
pub fn list(_keep: Option<&dyn Fn(u16, u16) -> bool>) -> io::Result<Vec<Device>> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "on Android the app lists USB devices through the system"))
}

/// Lists USB devices; `keep` filters by VID:PID (None = all).
#[cfg(not(target_os = "android"))]
pub fn list(keep: Option<&dyn Fn(u16, u16) -> bool>) -> io::Result<Vec<Device>> {
    let devs = nusb::list_devices().wait().map_err(io::Error::other)?;
    let mut out = vec![];
    for d in devs {
        if let Some(k) = keep {
            if !k(d.vendor_id(), d.product_id()) {
                continue;
            }
        }
        let bus = bus_of(&d);
        out.push(Device {
            key: format!("{:03}.{:03}", bus, d.device_address()),
            bus,
            address: d.device_address(),
            vid: d.vendor_id(),
            pid: d.product_id(),
            manufacturer: d.manufacturer_string().unwrap_or("").to_string(),
            product: d.product_string().unwrap_or("").to_string(),
            serial: d.serial_number().unwrap_or("").to_string(),
            interfaces: d
                .interfaces()
                .map(|i| Interface { number: i.interface_number(), class: i.class(), subclass: i.subclass(), protocol: i.protocol() })
                .collect(),
            #[cfg(windows)]
            instance: d.instance_id().to_string_lossy().into_owned(),
            #[cfg(not(windows))]
            instance: String::new(),
            info: Some(d),
        });
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

/// The interfaces of an opened device (first alternate setting of each), read
/// from its active configuration: for a device that was not listed here,
/// e.g. one Android opened and handed over as a file descriptor.
pub fn interfaces_of(dev: &nusb::Device) -> Vec<Interface> {
    let Ok(cfg) = dev.active_configuration() else { return vec![] };
    cfg.interfaces()
        .filter_map(|i| {
            let alt = i.alt_settings().next()?;
            Some(Interface { number: i.interface_number(), class: alt.class(), subclass: alt.subclass(), protocol: alt.protocol() })
        })
        .collect()
}

/// A device known only by its ids and interfaces (Android hands over a
/// file descriptor; the app lists it with these).
pub fn described(key: String, vid: u16, pid: u16, product: String, interfaces: Vec<Interface>) -> Device {
    Device { key, bus: 0, address: 0, vid, pid, manufacturer: String::new(), product, serial: String::new(), interfaces, instance: String::new(), info: None }
}

/// The listed device with this Windows instance ID, or else this key.
pub fn find(key: &str, instance: &str) -> io::Result<Option<Device>> {
    Ok(list(None)?.into_iter().find(|d| if instance.is_empty() { d.key == key } else { d.instance.eq_ignore_ascii_case(instance) }))
}

/// A claimed vendor-specific interface used as a byte stream.
pub struct UsbStream {
    r: nusb::io::EndpointRead<nusb::transfer::Bulk>,
    w: nusb::io::EndpointWrite<nusb::transfer::Bulk>,
    _intf: nusb::Interface,
    pub name: String,
}

impl UsbStream {
    /// Claims interface `number` (detaching a kernel driver on Linux) and
    /// uses its first bulk IN / OUT pair.
    pub fn open(dev: &nusb::Device, number: u8, name: String) -> io::Result<UsbStream> {
        use nusb::descriptors::TransferType;
        use nusb::transfer::{Bulk, Direction, In, Out};
        let intf = dev.detach_and_claim_interface(number).wait().map_err(io::Error::other)?;
        let (mut ep_in, mut ep_out) = (None, None);
        if let Some(d) = intf.descriptor() {
            for ep in d.endpoints() {
                if ep.transfer_type() == TransferType::Bulk {
                    match ep.direction() {
                        Direction::In => ep_in = ep_in.or(Some(ep.address())),
                        Direction::Out => ep_out = ep_out.or(Some(ep.address())),
                    }
                }
            }
        }
        let (Some(i), Some(o)) = (ep_in, ep_out) else {
            return Err(io::Error::other(format!("interface {number} has no bulk in/out pair")));
        };
        let r = intf.endpoint::<Bulk, In>(i).map_err(io::Error::other)?.reader(4096);
        let w = intf.endpoint::<Bulk, Out>(o).map_err(io::Error::other)?.writer(512);
        Ok(UsbStream { r, w, _intf: intf, name })
    }
}

impl AsyncRead for UsbStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.r).poll_read(cx, buf)
    }
}

impl AsyncWrite for UsbStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.w).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.w).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.w).poll_shutdown(cx)
    }
}

/// Sends "AT" on each candidate interface until one answers OK; returns the
/// open stream (the same one that answered: macOS gives an interface to one
/// opener at a time, and a release takes a moment) and the interface number.
/// Interfaces that fail to open or stay silent are released again.
pub async fn find_at(dev: &nusb::Device, label: &str, candidates: &[u8], timeout: Duration) -> io::Result<(UsbStream, u8)> {
    let mut tried = vec![];
    for &n in candidates {
        let mut stream = match UsbStream::open(dev, n, format!("{label} if{n}")) {
            Ok(s) => s,
            Err(e) => {
                tried.push(format!("{n} ({e})"));
                continue;
            }
        };
        if answers_at(&mut stream, timeout).await {
            return Ok((stream, n));
        }
        tried.push(format!("{n} (no answer)"));
    }
    Err(io::Error::new(io::ErrorKind::NotFound, format!("no AT answer on interfaces: {}", tried.join(", "))))
}

/// Writes "AT" and waits for OK (echo and other lines are skipped).
pub(crate) async fn answers_at<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, timeout: Duration) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if s.write_all(b"AT\r").await.is_err() || s.flush().await.is_err() {
        return false;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut fr = modemist_at::Framer::default();
    let mut buf = [0u8; 256];
    loop {
        let Ok(Ok(n)) = tokio::time::timeout_at(deadline, s.read(&mut buf)).await else { return false };
        if n == 0 {
            return false;
        }
        let mut verdict = None;
        fr.feed(&buf[..n], |ev| {
            if let modemist_at::Event::Line(l) = ev {
                if l == "OK" {
                    verdict = Some(true);
                } else if l.contains("ERROR") {
                    verdict = Some(false);
                }
            }
        });
        if let Some(v) = verdict {
            return v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(itfs: &[(u8, u8, u8, u8)]) -> Device {
        Device {
            key: "001.004".into(),
            bus: 1,
            address: 4,
            vid: 0x2C7C,
            pid: 0x0801,
            manufacturer: String::new(),
            product: String::new(),
            serial: String::new(),
            interfaces: itfs.iter().map(|&(number, class, subclass, protocol)| Interface { number, class, subclass, protocol }).collect(),
            instance: String::new(),
            info: None,
        }
    }

    #[test]
    fn candidates_in_order() {
        // RM520N in QMI mode: 0 DIAG, 1 NMEA, 2 AT, 3 modem, 4 QMI, ADB on 5.
        let d = dev(&[(0, 0xFF, 0xFF, 0x30), (1, 0xFF, 0, 0), (2, 0xFF, 0, 0), (3, 0xFF, 0, 0), (4, 0xFF, 0xFF, 0xFF), (5, 0xFF, 0x42, 0x01)]);
        assert_eq!(d.at_candidates(Some(2)), vec![2, 1, 3, 4, 0]);
        assert_eq!(d.at_candidates(None), vec![1, 2, 3, 4, 0]);
        assert!(!d.has_acm());
        assert_eq!(d.interfaces[5].role(), "adb");
    }

    #[tokio::test]
    async fn probe_reads_ok_past_echo() {
        let (mut a, b) = tokio::io::duplex(256);
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut r, mut w) = tokio::io::split(b);
            let mut x = [0u8; 8];
            let _ = r.read(&mut x).await;
            w.write_all(b"AT\r\r\nOK\r\n").await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        assert!(answers_at(&mut a, Duration::from_secs(1)).await);
        let (mut silent, _keep) = tokio::io::duplex(64);
        assert!(!answers_at(&mut silent, Duration::from_millis(100)).await);
    }

    #[test]
    fn vendors() {
        assert!(is_cellular_vendor(0x2C7C));
        assert!(!is_cellular_vendor(0x2341)); // Arduino
        assert!(download_mode(0x05C6, 0x9008).is_some());
    }
}
