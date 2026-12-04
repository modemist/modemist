//! Windows: finding modules through the COM ports that their vendor driver
//! (or usbser.sys, for CDC ACM) creates. nusb only opens interfaces that use
//! the WinUSB driver, and an AT interface with the vendor driver installed
//! does not, so on Windows a module's AT port is a COM port. When the module
//! is plugged in but has no COM port, its driver is missing: the candidate
//! says so and where to get it (drivers are not bundled; the profile links
//! them). Port of the Go `COMScanner`.
//!
//! The grouping and ordering below need no Windows API and are tested
//! anywhere; listing the device nodes is Windows-only.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use modemist_profile::Registry;

use crate::scan::{BoxFuture, Candidate, Opened, Scanner};
use crate::usb;

/// One present USB device node: a device, or one interface of a composite
/// device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Node {
    pub vid: u16,
    pub pid: u16,
    /// Interface number (`MI_02`); None = not an interface of a composite
    /// device.
    pub mi: Option<u8>,
    /// The device this node belongs to: its own instance ID, or for an
    /// interface its parent's.
    pub parent: String,
    /// (class, subclass, protocol) from the compatible IDs.
    pub class: Option<(u8, u8, u8)>,
    /// "COM5", or empty when no COM port belongs to the node.
    pub port: String,
    /// What Windows calls it ("Quectel USB AT Port"), without "(COM5)".
    pub label: String,
}

/// Reads `USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002`. The parent is set
/// to the node's own instance ID with the interface's last `&nnnn` cut off;
/// on Windows the real parent replaces it.
pub fn parse_instance_id(id: &str) -> Option<Node> {
    let up = id.to_ascii_uppercase();
    let mut parts = up.split('\\');
    if parts.next()? != "USB" {
        return None;
    }
    let ids = parts.next()?;
    let inst = parts.next()?;
    let mut n = Node::default();
    for kv in ids.split('&') {
        if let Some(v) = kv.strip_prefix("VID_") {
            n.vid = u16::from_str_radix(v, 16).ok()?;
        } else if let Some(v) = kv.strip_prefix("PID_") {
            n.pid = u16::from_str_radix(v, 16).ok()?;
        } else if let Some(v) = kv.strip_prefix("MI_") {
            n.mi = Some(u8::from_str_radix(v, 16).ok()?);
        }
    }
    if n.vid == 0 {
        return None;
    }
    let base = match n.mi {
        Some(_) => inst.rsplit_once('&').map_or(inst, |(b, _)| b),
        None => inst,
    };
    n.parent = format!(r"USB\VID_{:04X}&PID_{:04X}\{base}", n.vid, n.pid);
    Some(n)
}

/// (class, subclass, protocol) from compatible IDs such as
/// `USB\Class_FF&SubClass_FF&Prot_30`.
pub fn parse_class(compatible: &[String]) -> Option<(u8, u8, u8)> {
    compatible.iter().find_map(|id| {
        let up = id.to_ascii_uppercase();
        let rest = up.strip_prefix(r"USB\")?;
        let (mut c, mut s, mut p) = (None, None, None);
        for kv in rest.split('&') {
            if let Some(v) = kv.strip_prefix("CLASS_") {
                c = u8::from_str_radix(v, 16).ok();
            } else if let Some(v) = kv.strip_prefix("SUBCLASS_") {
                s = u8::from_str_radix(v, 16).ok();
            } else if let Some(v) = kv.strip_prefix("PROT_") {
                p = u8::from_str_radix(v, 16).ok();
            }
        }
        Some((c?, s?, p?))
    })
}

/// "Quectel USB AT Port" for "Quectel USB AT Port (COM5)".
#[cfg_attr(not(windows), allow(dead_code))]
fn strip_port(label: &str) -> String {
    match label.rfind(" (COM") {
        Some(i) if label.ends_with(')') => label[..i].to_string(),
        _ => label.to_string(),
    }
}

/// One COM port of a device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Port {
    pub mi: Option<u8>,
    /// "COM5".
    pub name: String,
    pub label: String,
    pub class: Option<(u8, u8, u8)>,
}

/// One USB device with the COM ports of its interfaces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    /// "2C7C:0801/6&2A9E1B&0&3": stays while the device is plugged in the
    /// same socket (Windows keeps instance IDs across a restart), changes
    /// with the USB mode (PID).
    pub key: String,
    pub vid: u16,
    pub pid: u16,
    /// In interface order.
    pub ports: Vec<Port>,
}

/// Groups device nodes into devices (only those with a VID).
pub fn devices(nodes: &[Node]) -> Vec<Device> {
    let mut by: BTreeMap<&str, Device> = BTreeMap::new();
    for n in nodes {
        let d = by.entry(n.parent.as_str()).or_insert_with(|| {
            let inst = n.parent.rsplit('\\').next().unwrap_or_default();
            // No dots: the hub reads a dotted key as USB "BUS.ADDR".
            let key = format!("{:04X}:{:04X}/{}", n.vid, n.pid, inst.replace('.', "_"));
            Device { key, vid: n.vid, pid: n.pid, ports: vec![] }
        });
        if !n.port.is_empty() {
            d.ports.push(Port { mi: n.mi, name: n.port.clone(), label: n.label.clone(), class: n.class });
        }
    }
    let mut out: Vec<Device> = by.into_values().collect();
    for d in &mut out {
        d.ports.sort_by_key(|p| (p.mi, p.name.clone()));
    }
    out
}

/// How likely a COM port is the AT port (lower first). The documented AT
/// interface first, then what the driver names an AT port or modem, then
/// by interface class like `usb::Device::at_candidates`; DIAG and NMEA
/// ports last (they ignore "AT" and only cost a probe timeout).
fn score(p: &Port, documented: Option<u8>) -> u8 {
    let label = p.label.to_ascii_uppercase();
    if p.mi.is_some() && p.mi == documented {
        return 0;
    }
    if label.contains("DIAG") || label.contains(" DM ") || label.ends_with(" DM") || p.class.is_some_and(|c| c.0 == 0xFF && c.2 == 0x30) {
        return 30;
    }
    if label.contains("NMEA") || label.contains("GPS") || label.contains("GNSS") {
        return 25;
    }
    if label.contains("AT PORT") || label.contains("AT INTERFACE") {
        return 1;
    }
    if label.contains("MODEM") {
        return 3;
    }
    match p.class {
        Some((0x02, 0x02, _)) => 5,
        Some((0xFF, 0xFF, 0xFF)) => 15,
        Some((0xFF, _, _)) => 10,
        _ => 12,
    }
}

/// The ports to probe with "AT", best first.
pub fn probe_order(ports: &[Port], documented: Option<u8>) -> Vec<Port> {
    let mut v = ports.to_vec();
    v.sort_by_key(|p| (score(p, documented), p.mi));
    v
}

/// Modules on Windows, through their COM ports.
pub struct ComScanner {
    pub profiles: Arc<Registry>,
    /// "VID:PID", a device key, or a COM port ("COM5"); None = every module
    /// of a known vendor.
    pub only: Option<String>,
    /// AT interface number; None = probe.
    pub iface: Option<u8>,
    pub probe_timeout: Duration,
}

impl ComScanner {
    pub fn new(profiles: Arc<Registry>) -> ComScanner {
        ComScanner { profiles, only: None, iface: None, probe_timeout: Duration::from_millis(800) }
    }

    fn only_port(&self) -> Option<String> {
        self.only.as_deref().and_then(modemist_at::port::com_port_name)
    }

    fn selected(&self, d: &Device) -> bool {
        match &self.only {
            Some(sel) => match self.only_port() {
                Some(com) => d.ports.iter().any(|p| p.name == com),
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
        let mut c = Candidate { key: d.key.clone(), vid: d.vid, pid: d.pid, ..Default::default() };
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
        if d.ports.is_empty() {
            c.no_at = true;
            c.reason = match self.documented(d) {
                Some(n) => format!("interface {n} (the AT port) has no driver, so Windows made no COM port for it"),
                None => "no COM port: the module's serial driver is not installed".into(),
            };
            match found.and_then(|(p, _)| p.windows_driver.as_ref()) {
                Some(drv) => {
                    c.reason += &format!("; install the vendor's driver: {}", drv.url);
                    if !drv.note.is_empty() {
                        c.reason += &format!(" ({})", drv.note);
                    }
                }
                None => c.reason += "; install the vendor's USB serial driver",
            }
        }
        c
    }

    /// The ports of `d` to try, best first.
    fn ports_to_try(&self, d: &Device) -> Vec<Port> {
        if let Some(com) = self.only_port() {
            return d.ports.iter().filter(|p| p.name == com).cloned().collect();
        }
        if let Some(n) = self.iface {
            return d.ports.iter().filter(|p| p.mi == Some(n)).cloned().collect();
        }
        probe_order(&d.ports, self.documented(d))
    }
}

impl Scanner for ComScanner {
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
            let label = |p: &Port| match p.mi {
                Some(n) => format!("{} if{n}", p.name),
                None => p.name.clone(),
            };
            // A port picked by hand is used as it is, like `--if` on USB.
            if self.only_port().is_some() || self.iface.is_some() {
                let p = ports.first().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{}: no such COM port on this device", c.key)))?;
                let stream = modemist_at::port::open(&p.name).await?;
                return Ok(Opened { stream, port: label(p) });
            }
            let mut tried = vec![];
            for p in &ports {
                let mut stream = match modemist_at::port::open(&p.name).await {
                    Ok(s) => s,
                    Err(e) => {
                        tried.push(format!("{} ({e})", p.name));
                        continue;
                    }
                };
                if usb::answers_at(&mut stream, self.probe_timeout).await {
                    return Ok(Opened { stream, port: label(p) });
                }
                tried.push(format!("{} (no answer)", p.name));
            }
            Err(io::Error::new(io::ErrorKind::NotFound, format!("no AT answer on COM ports: {}", tried.join(", "))))
        })
    }
}

/// The present USB device nodes, each with its COM port.
#[cfg(windows)]
pub fn list_nodes() -> io::Result<Vec<Node>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_Device_IDW, CM_Get_Parent, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW,
        SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDevRegKey, CR_SUCCESS, DICS_FLAG_GLOBAL, DIGCF_ALLCLASSES, DIGCF_PRESENT, DIREG_DEV, HDEVINFO,
        SPDRP_COMPATIBLEIDS, SPDRP_DEVICEDESC, SPDRP_FRIENDLYNAME, SP_DEVINFO_DATA,
    };
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegQueryValueExW, KEY_READ, REG_SZ};

    struct Set(HDEVINFO);
    impl Drop for Set {
        fn drop(&mut self) {
            // SAFETY: a list we created and destroy once.
            unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    /// The strings of a REG_SZ / REG_MULTI_SZ buffer.
    fn strings(buf: &[u16]) -> Vec<String> {
        buf.split(|c| *c == 0).take_while(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    }
    /// A device registry property as strings.
    fn property(set: &Set, data: &SP_DEVINFO_DATA, prop: u32) -> Vec<String> {
        let mut buf = vec![0u16; 256];
        let mut need = 0u32;
        loop {
            // SAFETY: buf is writable for its length in bytes.
            let ok = unsafe {
                SetupDiGetDeviceRegistryPropertyW(set.0, data, prop, null_mut(), buf.as_mut_ptr().cast(), (buf.len() * 2) as u32, &mut need)
            };
            if ok != 0 {
                return strings(&buf);
            }
            // SAFETY: plain call.
            if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || need as usize <= buf.len() * 2 {
                return vec![];
            }
            buf = vec![0u16; need as usize / 2 + 1];
        }
    }
    /// The COM port in the device's registry key ("PortName").
    fn port_name(set: &Set, data: &SP_DEVINFO_DATA) -> String {
        // SAFETY: a key of this device, opened for reading and closed below.
        let key = unsafe { SetupDiOpenDevRegKey(set.0, data, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_READ) };
        if key == INVALID_HANDLE_VALUE || key.is_null() {
            return String::new();
        }
        let name = wide("PortName");
        let mut buf = [0u16; 64];
        let mut len = (buf.len() * 2 - 2) as u32;
        let mut ty = 0u32;
        // SAFETY: buf has room for len bytes (one u16 kept for the NUL).
        let r = unsafe { RegQueryValueExW(key, name.as_ptr(), null(), &mut ty, buf.as_mut_ptr().cast(), &mut len) };
        // SAFETY: closing the key opened above.
        unsafe { RegCloseKey(key) };
        if r != ERROR_SUCCESS || ty != REG_SZ {
            return String::new();
        }
        strings(&buf).first().and_then(|s| modemist_at::port::com_port_name(s)).unwrap_or_default()
    }
    /// The instance ID of a device node's parent.
    fn parent_id(devinst: u32) -> Option<String> {
        let mut parent = 0u32;
        // SAFETY: plain call with a pointer to our local.
        if unsafe { CM_Get_Parent(&mut parent, devinst, 0) } != CR_SUCCESS {
            return None;
        }
        let mut buf = [0u16; 512];
        // SAFETY: buf is writable for its length.
        if unsafe { CM_Get_Device_IDW(parent, buf.as_mut_ptr(), buf.len() as u32 - 1, 0) } != CR_SUCCESS {
            return None;
        }
        strings(&buf).into_iter().next()
    }

    let usb = wide("USB");
    // SAFETY: every present device under the USB enumerator, any class.
    let set = unsafe { SetupDiGetClassDevsW(null(), usb.as_ptr(), null_mut(), DIGCF_PRESENT | DIGCF_ALLCLASSES) };
    if set == INVALID_HANDLE_VALUE as HDEVINFO {
        return Err(io::Error::last_os_error());
    }
    let set = Set(set);
    let mut out = vec![];
    for i in 0.. {
        // SAFETY: an all-zero SP_DEVINFO_DATA is valid once its size is set.
        let mut data: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        // SAFETY: valid pointer to our data.
        if unsafe { SetupDiEnumDeviceInfo(set.0, i, &mut data) } == 0 {
            // SAFETY: plain call.
            if unsafe { GetLastError() } == ERROR_NO_MORE_ITEMS {
                break;
            }
            continue;
        }
        let mut id = [0u16; 512];
        // SAFETY: id is writable for its length.
        if unsafe { SetupDiGetDeviceInstanceIdW(set.0, &data, id.as_mut_ptr(), id.len() as u32 - 1, null_mut()) } == 0 {
            continue;
        }
        let Some(mut n) = strings(&id).first().and_then(|s| parse_instance_id(s)) else { continue };
        if n.mi.is_some()
            && let Some(p) = parent_id(data.DevInst)
        {
            n.parent = p.to_ascii_uppercase();
        }
        n.class = parse_class(&property(&set, &data, SPDRP_COMPATIBLEIDS));
        let label = property(&set, &data, SPDRP_FRIENDLYNAME).into_iter().next().or_else(|| property(&set, &data, SPDRP_DEVICEDESC).into_iter().next());
        n.label = strip_port(&label.unwrap_or_default());
        n.port = port_name(&set, &data);
        out.push(n);
    }
    Ok(out)
}

#[cfg(not(windows))]
pub fn list_nodes() -> io::Result<Vec<Node>> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "COM ports are listed on Windows only"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, class: Option<(u8, u8, u8)>, port: &str, label: &str) -> Node {
        let mut n = parse_instance_id(id).unwrap();
        n.class = class;
        n.port = port.into();
        n.label = label.into();
        n
    }

    fn registry() -> Arc<Registry> {
        Arc::new(modemist_cap::Profiles::builtin().registry().clone())
    }

    /// RM520N in its default QMI mode (2c7c:0801) with Quectel's driver:
    /// DM on 0, NMEA on 1, AT on 2, modem on 3, network on 4.
    fn rm520n(driver: bool) -> Vec<Node> {
        let p = |s: &str| if driver { s.to_string() } else { String::new() };
        vec![
            node(r"USB\VID_2C7C&PID_0801\5&1A2B3C4D&0&3", None, "", "USB Composite Device"),
            node(r"USB\VID_2C7C&PID_0801&MI_00\6&2A9E1B&0&0000", Some((0xFF, 0xFF, 0x30)), &p("COM3"), "Quectel USB DM Port (COM3)"),
            node(r"USB\VID_2C7C&PID_0801&MI_01\6&2A9E1B&0&0001", Some((0xFF, 0x00, 0x00)), &p("COM4"), "Quectel USB NMEA Port (COM4)"),
            node(r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002", Some((0xFF, 0x00, 0x00)), &p("COM5"), "Quectel USB AT Port (COM5)"),
            node(r"USB\VID_2C7C&PID_0801&MI_03\6&2A9E1B&0&0003", Some((0xFF, 0x00, 0x00)), &p("COM6"), "Quectel USB Modem"),
            node(r"USB\VID_2C7C&PID_0801&MI_04\6&2A9E1B&0&0004", Some((0xFF, 0xFF, 0xFF)), "", "Quectel Wireless Ethernet Adapter"),
        ]
        .into_iter()
        .map(|mut n| {
            // What CM_Get_Parent gives on Windows.
            if n.mi.is_some() {
                n.parent = r"USB\VID_2C7C&PID_0801\5&1A2B3C4D&0&3".into();
            }
            n
        })
        .collect()
    }

    #[test]
    fn instance_ids() {
        let n = parse_instance_id(r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002").unwrap();
        assert_eq!((n.vid, n.pid, n.mi), (0x2C7C, 0x0801, Some(2)));
        assert_eq!(n.parent, r"USB\VID_2C7C&PID_0801\6&2A9E1B&0");
        let n = parse_instance_id(r"usb\vid_2c7c&pid_0801\0123456789").unwrap();
        assert_eq!((n.mi, n.parent.as_str()), (None, r"USB\VID_2C7C&PID_0801\0123456789"));
        assert!(parse_instance_id(r"USB\ROOT_HUB30\4&1B2C3D&0&0").is_none());
        assert!(parse_instance_id(r"HID\VID_046D&PID_C52B\7&1").is_none());
    }

    #[test]
    fn classes_and_labels() {
        let ids = vec![r"USB\Class_FF&SubClass_FF&Prot_30".to_string(), r"USB\Class_FF&SubClass_FF".into(), r"USB\Class_FF".into()];
        assert_eq!(parse_class(&ids), Some((0xFF, 0xFF, 0x30)));
        assert_eq!(parse_class(&[r"USB\Class_02".to_string()]), None);
        assert_eq!(strip_port("Quectel USB AT Port (COM5)"), "Quectel USB AT Port");
        assert_eq!(strip_port("Quectel USB Modem"), "Quectel USB Modem");
    }

    #[test]
    fn one_device_with_its_ports() {
        let ds = devices(&rm520n(true));
        assert_eq!(ds.len(), 1, "the composite parent and its interfaces are one device");
        let d = &ds[0];
        assert_eq!(d.key, "2C7C:0801/5&1A2B3C4D&0&3");
        assert_eq!(d.ports.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["COM3", "COM4", "COM5", "COM6"]);
        // Documented AT interface first, DIAG and NMEA last.
        let order: Vec<_> = probe_order(&d.ports, Some(2)).into_iter().map(|p| p.name).collect();
        assert_eq!(order, ["COM5", "COM6", "COM4", "COM3"]);
        // Undocumented: the driver's names still lead to the AT port.
        let order: Vec<_> = probe_order(&d.ports, None).into_iter().map(|p| p.name).collect();
        assert_eq!(order, ["COM5", "COM6", "COM4", "COM3"]);
    }

    #[test]
    fn plain_names_order_by_class() {
        let ports = vec![
            Port { mi: Some(0), name: "COM7".into(), label: "USB Serial Device".into(), class: Some((0xFF, 0xFF, 0x30)) },
            Port { mi: Some(2), name: "COM8".into(), label: "USB Serial Device".into(), class: Some((0x02, 0x02, 0x01)) },
            Port { mi: Some(4), name: "COM9".into(), label: "USB Serial Device".into(), class: Some((0xFF, 0x00, 0x00)) },
        ];
        let order: Vec<_> = probe_order(&ports, None).into_iter().map(|p| p.name).collect();
        assert_eq!(order, ["COM8", "COM9", "COM7"]);
    }

    #[test]
    fn candidates_with_and_without_driver() {
        let s = ComScanner::new(registry());
        let c = s.candidates(&rm520n(true));
        assert_eq!(c.len(), 1);
        assert!(!c[0].no_at, "{c:?}");
        assert_eq!((c[0].vid, c[0].pid), (0x2C7C, 0x0801));
        assert!(!c[0].key.contains('.'));

        let c = s.candidates(&rm520n(false));
        assert_eq!(c.len(), 1);
        assert!(c[0].no_at);
        assert!(c[0].reason.contains("no driver"), "{}", c[0].reason);
        assert!(c[0].reason.contains("quectel.com"), "the profile's driver link: {}", c[0].reason);
    }

    #[test]
    fn other_vendors_are_left_alone() {
        let s = ComScanner::new(registry());
        let nodes = vec![node(r"USB\VID_1A86&PID_7523\5&2&0&1", Some((0xFF, 0x01, 0x02)), "COM10", "USB-SERIAL CH340 (COM10)")];
        assert!(s.candidates(&nodes).is_empty(), "no AT to an Arduino");
        let mut s = ComScanner::new(registry());
        s.only = Some("COM10".into());
        assert_eq!(s.candidates(&nodes).len(), 1, "unless picked by hand");
        s.only = Some("1a86:7523".into());
        assert_eq!(s.candidates(&nodes).len(), 1);
    }

    #[test]
    fn picked_by_hand() {
        let mut s = ComScanner::new(registry());
        let d = &devices(&rm520n(true))[0];
        s.only = Some("com6".into());
        assert_eq!(s.ports_to_try(d).iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["COM6"]);
        s.only = None;
        s.iface = Some(1);
        assert_eq!(s.ports_to_try(d).iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["COM4"]);
    }
}
