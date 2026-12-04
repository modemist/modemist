//! The Windows scanner: modules by their USB device nodes, the AT port
//! through a COM port or WinUSB, and the drivers each one lacks.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use modemist_profile::Registry;

use super::{Access, AtPort, Device, Node, at_ports, devices, driver_needs, list_nodes, probe_order};
use crate::scan::{BoxFuture, Candidate, Opened, Scanner};
use crate::usb;

/// Modules on Windows.
pub struct WinScanner {
    pub profiles: Arc<Registry>,
    /// "VID:PID", a device key, or a COM port ("COM5"); None = every module
    /// of a known vendor.
    pub only: Option<String>,
    /// AT interface number; None = probe.
    pub iface: Option<u8>,
    pub probe_timeout: Duration,
}

impl WinScanner {
    pub fn new(profiles: Arc<Registry>) -> WinScanner {
        WinScanner { profiles, only: None, iface: None, probe_timeout: Duration::from_millis(800) }
    }

    fn only_port(&self) -> Option<String> {
        self.only.as_deref().and_then(modemist_at::port::com_port_name)
    }

    fn selected(&self, d: &Device) -> bool {
        match &self.only {
            Some(sel) => match self.only_port() {
                Some(com) => d.ifaces.iter().any(|i| i.port == com),
                None => d.key.eq_ignore_ascii_case(sel) || format!("{:04x}:{:04x}", d.vid, d.pid).eq_ignore_ascii_case(sel),
            },
            None => usb::is_cellular_vendor(d.vid),
        }
    }

    fn documented(&self, d: &Device) -> Option<u8> {
        self.profiles.lookup_usb(d.vid, d.pid).and_then(|(_, m)| m.and_then(|m| m.at_interface)).and_then(|n| u8::try_from(n).ok())
    }

    /// The candidates for these device nodes.
    pub fn candidates(&self, nodes: &[Node]) -> Vec<Candidate> {
        devices(nodes).iter().filter(|d| self.selected(d)).map(|d| self.describe(d)).collect()
    }

    fn describe(&self, d: &Device) -> Candidate {
        let mut c = Candidate { key: d.key.clone(), vid: d.vid, pid: d.pid, instance: d.instance.clone(), ..Default::default() };
        let found = self.profiles.lookup_usb(d.vid, d.pid);
        if let Some(name) = usb::download_mode(d.vid, d.pid) {
            c.name = name.to_string();
            c.no_at = true;
            c.reason = "flashing mode: no AT port".into();
            return c;
        }
        if let Some((p, mode)) = found {
            c.name = p.name.clone();
            if let Some(m) = mode {
                c.mode = format!("{} ({})", m.name, m.value);
                if m.no_at && self.iface.is_none() {
                    c.no_at = true;
                    c.reason = "this USB mode has no AT port".into();
                    return c;
                }
            }
        } else if let Some(v) = usb::vendor_name(d.vid) {
            c.name = v.to_string();
        }
        let wants_adb = found.is_some_and(|(p, _)| p.install.is_some());
        c.drivers = driver_needs(d, self.documented(d), wants_adb, found.and_then(|(p, _)| p.windows_driver.as_ref()));
        if let Some(at) = c.drivers.iter().find(|n| n.part == "at") {
            c.no_at = true;
            c.reason = match at.interface {
                Some(n) => format!("interface {n} (the AT port) has no driver Modemist can use on this computer"),
                None => "no AT port: the module's driver is not installed on this computer".into(),
            };
            if at.fixes.iter().any(|f| f == "winusb") {
                c.reason += "; Modemist can set up Windows' own WinUSB driver for it";
            }
            if !at.url.is_empty() {
                c.reason += &format!("; or install the vendor's driver: {}", at.url);
            }
        }
        c
    }

    /// The ports of `d` to try, best first.
    fn ports_to_try(&self, d: &Device) -> Vec<AtPort> {
        let ports = at_ports(d);
        if let Some(com) = self.only_port() {
            return ports.into_iter().filter(|p| p.access == Access::Com(com.clone())).collect();
        }
        if let Some(n) = self.iface {
            return ports.into_iter().filter(|p| p.mi == Some(n)).collect();
        }
        probe_order(&ports, self.documented(d))
    }
}

/// Opens one AT port candidate of `d`.
async fn open_port(d: &Device, p: &AtPort) -> io::Result<Box<dyn modemist_at::port::Stream>> {
    match &p.access {
        Access::Com(name) => modemist_at::port::open(name).await,
        Access::WinUsb(mi) => {
            let (instance, mi, name) = (d.instance.clone(), *mi, p.name());
            tokio::task::spawn_blocking(move || -> io::Result<Box<dyn modemist_at::port::Stream>> {
                let ud = usb::find("", &instance)?.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{instance}: not on USB")))?;
                let dev = ud.open()?;
                Ok(Box::new(usb::UsbStream::open(&dev, mi, name)?))
            })
            .await
            .map_err(io::Error::other)?
        }
    }
}

impl Scanner for WinScanner {
    fn scan(&self) -> BoxFuture<'_, io::Result<Vec<Candidate>>> {
        Box::pin(async move {
            let nodes = tokio::task::spawn_blocking(list_nodes).await.map_err(io::Error::other)??;
            Ok(self.candidates(&nodes))
        })
    }

    fn open<'a>(&'a self, c: &'a Candidate) -> BoxFuture<'a, io::Result<Opened>> {
        Box::pin(async move {
            let nodes = tokio::task::spawn_blocking(list_nodes).await.map_err(io::Error::other)??;
            let d = devices(&nodes)
                .into_iter()
                .find(|d| d.key == c.key)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{}: gone", c.key)))?;
            let ports = self.ports_to_try(&d);
            // A port picked by hand is used as it is, like `--if` on USB.
            if self.only_port().is_some() || self.iface.is_some() {
                let p = ports.first().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{}: no such AT port on this device", c.key)))?;
                let stream = open_port(&d, p).await?;
                return Ok(Opened { stream, port: p.name() });
            }
            let mut tried = vec![];
            for p in &ports {
                let mut stream = match open_port(&d, p).await {
                    Ok(s) => s,
                    Err(e) => {
                        tried.push(format!("{} ({e})", p.name()));
                        continue;
                    }
                };
                if usb::answers_at(&mut stream, self.probe_timeout).await {
                    return Ok(Opened { stream, port: p.name() });
                }
                tried.push(format!("{} (no answer)", p.name()));
            }
            Err(io::Error::new(io::ErrorKind::NotFound, format!("no AT answer on: {}", tried.join(", "))))
        })
    }
}
