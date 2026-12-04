//! Windows: modules, their drivers, and their network interfaces.
//!
//! On a Mac the app opens a module's AT and ADB interfaces from user space
//! (nusb). On Windows that only works for interfaces that use Microsoft's
//! WinUSB driver; an interface with no driver cannot be opened at all, and
//! one with the vendor's driver is reached through the COM port that driver
//! makes. So on Windows the AT port is a COM port (vendor driver) or a
//! WinUSB interface, and when it is neither the user is told and offered
//! two ways out: Modemist binds Windows' own WinUSB driver to that one
//! interface (one administrator approval, nothing downloaded), or the user
//! installs the vendor's driver (the profile links it; drivers are not
//! bundled). ADB, for installing into a module and noticing one installed,
//! needs WinUSB on the ADB interface the same way.
//!
//! The grouping, ordering and driver logic here need no Windows API and are
//! tested anywhere; the system calls are in `sys` (Windows only).

use std::io;

use serde::Serialize;

mod scan;
#[cfg(windows)]
mod sys;

pub use scan::WinScanner;

/// The device interface GUID Android's ADB drivers register; set on an ADB
/// interface that gets WinUSB here.
pub const ADB_GUID: &str = "{F72FE0D4-CBCB-407D-8814-9ED673D0DD6B}";
/// The device interface GUID Modemist gives an AT interface that gets
/// WinUSB here (WinUSB needs one to make the interface openable).
pub const AT_GUID: &str = "{E1DB5DD7-E7DE-4536-9FD4-27275CAFE320}";

/// One present USB device node: a device, or one interface of a composite
/// device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Node {
    pub vid: u16,
    pub pid: u16,
    /// Interface number (`MI_02`); None = not an interface of a composite
    /// device.
    pub mi: Option<u8>,
    /// Its own instance ID (`USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002`).
    pub instance: String,
    /// The device it belongs to: its own instance ID, or for an interface
    /// its parent's.
    pub parent: String,
    /// (class, subclass, protocol) from the compatible IDs.
    pub class: Option<(u8, u8, u8)>,
    /// The driver service ("WinUSB", "qcusbser", "usbser"); empty = no
    /// driver.
    pub service: String,
    /// A device interface GUID is set (WinUSB needs one to be opened).
    pub guid: bool,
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
    let mut n = Node { instance: up.clone(), ..Default::default() };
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

/// One interface of a device (or the device itself when it is not
/// composite).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Iface {
    pub mi: Option<u8>,
    pub instance: String,
    pub class: Option<(u8, u8, u8)>,
    pub service: String,
    pub guid: bool,
    /// "COM5" or empty.
    pub port: String,
    pub label: String,
}

impl Iface {
    fn words(&self) -> Vec<String> {
        self.label.to_ascii_uppercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
    }

    pub fn is_adb(&self) -> bool {
        self.class == Some((0xFF, 0x42, 0x01)) || self.words().iter().any(|w| w == "ADB")
    }

    pub fn no_driver(&self) -> bool {
        self.service.is_empty()
    }

    pub fn winusb(&self) -> bool {
        self.service.eq_ignore_ascii_case("winusb")
    }

    /// Openable from user space (nusb): WinUSB with an interface GUID.
    pub fn winusb_ready(&self) -> bool {
        self.winusb() && self.guid
    }
}

/// One USB device with its interfaces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    /// "2C7C:0801/6&2A9E1B&0&3": stays while the device is plugged in the
    /// same socket (Windows keeps instance IDs across a restart), changes
    /// with the USB mode (PID).
    pub key: String,
    /// The device's instance ID (what nusb calls it, and what its network
    /// interface hangs under).
    pub instance: String,
    pub vid: u16,
    pub pid: u16,
    /// In interface order.
    pub ifaces: Vec<Iface>,
}

impl Device {
    pub fn iface(&self, mi: u8) -> Option<&Iface> {
        self.ifaces.iter().find(|i| i.mi == Some(mi))
    }
}

/// Groups device nodes into devices (only those with a VID). The device's
/// own node is not listed among the interfaces of a composite device.
pub fn devices(nodes: &[Node]) -> Vec<Device> {
    let mut by: std::collections::BTreeMap<&str, Device> = std::collections::BTreeMap::new();
    for n in nodes {
        let d = by.entry(n.parent.as_str()).or_insert_with(|| {
            let inst = n.parent.rsplit('\\').next().unwrap_or_default();
            // No dots: the hub reads a dotted key as USB "BUS.ADDR".
            let key = format!("{:04X}:{:04X}/{}", n.vid, n.pid, inst.replace('.', "_"));
            Device { key, instance: n.parent.clone(), vid: n.vid, pid: n.pid, ifaces: vec![] }
        });
        let composite_parent = n.mi.is_none() && nodes.iter().any(|o| o.mi.is_some() && o.parent == n.instance);
        if !composite_parent {
            d.ifaces.push(Iface {
                mi: n.mi,
                instance: n.instance.clone(),
                class: n.class,
                service: n.service.clone(),
                guid: n.guid,
                port: n.port.clone(),
                label: n.label.clone(),
            });
        }
    }
    let mut out: Vec<Device> = by.into_values().collect();
    for d in &mut out {
        d.ifaces.sort_by_key(|i| i.mi);
    }
    out
}

/// How an AT port candidate is opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    /// Through the COM port the vendor's driver (or usbser.sys) made.
    Com(String),
    /// Through WinUSB, like on a Mac.
    WinUsb(u8),
}

/// An interface that may be the AT port and can be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtPort {
    pub mi: Option<u8>,
    pub access: Access,
    pub label: String,
    pub class: Option<(u8, u8, u8)>,
}

impl AtPort {
    /// "COM5 if2", "usb if2".
    pub fn name(&self) -> String {
        let base = match &self.access {
            Access::Com(c) => c.clone(),
            Access::WinUsb(_) => "usb".into(),
        };
        match self.mi {
            Some(n) => format!("{base} if{n}"),
            None => base,
        }
    }
}

/// The interfaces of `d` that can be opened as an AT port: COM ports, and
/// vendor-class interfaces with WinUSB (never ADB).
pub fn at_ports(d: &Device) -> Vec<AtPort> {
    d.ifaces
        .iter()
        .filter_map(|i| {
            let access = if !i.port.is_empty() {
                Access::Com(i.port.clone())
            } else {
                Access::WinUsb(i.mi.filter(|_| i.winusb_ready() && !i.is_adb() && i.class.is_some_and(|c| c.0 == 0xFF))?)
            };
            Some(AtPort { mi: i.mi, access, label: i.label.clone(), class: i.class })
        })
        .collect()
}

/// How likely a port is the AT port (lower first). The documented AT
/// interface first, then what the driver names an AT port or modem, then
/// by interface class like `usb::Device::at_candidates`; DIAG and NMEA
/// ports last (they ignore "AT" and only cost a probe timeout).
fn score(p: &AtPort, documented: Option<u8>) -> u8 {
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
pub fn probe_order(ports: &[AtPort], documented: Option<u8>) -> Vec<AtPort> {
    let mut v = ports.to_vec();
    v.sort_by_key(|p| (score(p, documented), p.mi));
    v
}

/// A driver this computer lacks for a module, and what can be done about
/// it (`POST /api/v1/app/driver`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DriverNeed {
    /// The device (its candidate key).
    pub key: String,
    /// "at": the AT port (nothing works without it); "adb": installing
    /// Modemist into the module, and noticing it is installed there.
    pub part: String,
    /// "no_driver"; "no_guid" (WinUSB picked by hand, without the interface
    /// GUID it needs); "other_driver" (a driver that Modemist cannot use).
    pub state: String,
    /// The USB interface, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface: Option<u8>,
    /// What can be done, best first: "winusb" (Modemist binds Windows' own
    /// WinUSB driver to that interface; Windows asks for administrator
    /// approval), "download" (the vendor's driver page), "update" (Windows
    /// Update's optional updates), "devmgmt" (Device Manager).
    pub fixes: Vec<String>,
    /// The vendor's driver: download page, where it comes from (vendor,
    /// microsoft, thirdparty), a note.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// The interface's instance ID (what WinUSB gets bound to).
    #[serde(skip)]
    pub instance: String,
}

impl DriverNeed {
    /// The interface GUID WinUSB gets for this part.
    pub fn guid(&self) -> &'static str {
        if self.part == "adb" { ADB_GUID } else { AT_GUID }
    }
}

fn state_of(i: &Iface) -> &'static str {
    if i.no_driver() {
        "no_driver"
    } else if i.winusb() {
        "no_guid"
    } else {
        "other_driver"
    }
}

/// The drivers `d` lacks here. `documented` is the profile's AT interface
/// (WinUSB is only offered for that one: binding it to a guessed interface
/// could take the network interface away); `wants_adb` when Modemist can be
/// installed into this module (its profile says how).
pub fn driver_needs(d: &Device, documented: Option<u8>, wants_adb: bool, vendor: Option<&modemist_profile::Driver>) -> Vec<DriverNeed> {
    let mut out = vec![];
    if at_ports(d).is_empty() {
        let mut n = DriverNeed { key: d.key.clone(), part: "at".into(), state: "no_driver".into(), interface: documented, ..Default::default() };
        // Not seen (still starting) or not documented: only the vendor's
        // driver is offered.
        if let Some(i) = documented.and_then(|mi| d.iface(mi)) {
            n.state = state_of(i).into();
            n.instance = i.instance.clone();
            if n.state != "other_driver" {
                n.fixes.push("winusb".into());
            }
        }
        if let Some(v) = vendor.filter(|v| v.url.starts_with("https://")) {
            n.fixes.push("download".into());
            if v.source == "microsoft" {
                n.fixes.push("update".into());
            }
            n.url = v.url.clone();
            n.source = v.source.clone();
            n.note = v.note.clone();
        }
        if n.state == "other_driver" {
            n.fixes.push("devmgmt".into());
        }
        out.push(n);
    }
    if wants_adb && let Some(i) = d.ifaces.iter().find(|i| i.is_adb() && !i.winusb_ready()) {
        let state = state_of(i);
        out.push(DriverNeed {
            key: d.key.clone(),
            part: "adb".into(),
            state: state.into(),
            interface: i.mi,
            fixes: vec![if state == "other_driver" { "devmgmt".into() } else { "winusb".into() }],
            instance: i.instance.clone(),
            ..Default::default()
        });
    }
    out
}

/// What the app asks Windows to do about a driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverAction {
    /// Bind WinUSB to the interface with this instance ID and give it this
    /// interface GUID (an elevated copy of this program does it).
    BindWinUsb { instance: String, guid: String },
    /// Open a web page, `ms-settings:` page or `devmgmt.msc`.
    Open(String),
}

/// Windows Update's optional updates (where Microsoft-catalogue drivers
/// show up).
pub const OPTIONAL_UPDATES: &str = "ms-settings:windowsupdate-optionalupdates";
/// Device Manager.
pub const DEVICE_MANAGER: &str = "devmgmt.msc";

/// Does `action`; returns what to tell the user.
pub fn run_action(action: &DriverAction) -> Result<String, String> {
    match action {
        DriverAction::BindWinUsb { instance, guid } => bind_winusb_elevated(instance, guid),
        DriverAction::Open(target) => open_target(target).map(|_| String::new()),
    }
}

/// The present USB device nodes.
pub fn list_nodes() -> io::Result<Vec<Node>> {
    #[cfg(windows)]
    {
        sys::list_nodes()
    }
    #[cfg(not(windows))]
    {
        Err(io::Error::new(io::ErrorKind::Unsupported, "USB device nodes are listed on Windows only"))
    }
}

/// (adapter name, up, address) for every address of the network adapters
/// under the device with this instance ID.
pub fn nic_rows(instance: &str) -> Result<Vec<(String, bool, std::net::IpAddr)>, String> {
    #[cfg(windows)]
    {
        sys::nic_rows(instance)
    }
    #[cfg(not(windows))]
    {
        let _ = instance;
        Err("finding a network adapter by device instance works on Windows only".into())
    }
}

/// Runs this program again with administrator rights (Windows asks the
/// user) to bind WinUSB to an interface; returns what happened.
pub fn bind_winusb_elevated(instance: &str, guid: &str) -> Result<String, String> {
    if !helper_args_ok(instance, guid) {
        return Err(format!("not a USB interface and GUID: {instance} {guid}"));
    }
    #[cfg(windows)]
    {
        sys::bind_winusb_elevated(instance, guid)
    }
    #[cfg(not(windows))]
    {
        Err("drivers are set up on Windows only".into())
    }
}

/// Opens a web page (or on Windows an `ms-settings:` page or Device
/// Manager) with the system.
pub fn open_target(target: &str) -> Result<(), String> {
    let ok = target.starts_with("https://") || target == OPTIONAL_UPDATES || target == DEVICE_MANAGER;
    if !ok {
        return Err(format!("{target}: not something Modemist opens"));
    }
    #[cfg(windows)]
    {
        sys::open_target(target)
    }
    #[cfg(not(windows))]
    {
        if !target.starts_with("https://") {
            return Err(format!("{target}: opens on Windows only"));
        }
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        std::process::Command::new(opener).arg(target).spawn().map(|_| ()).map_err(|e| e.to_string())
    }
}

/// The command-line switch that makes this program the elevated driver
/// helper.
pub const HELPER_ARG: &str = "--modemist-bind-winusb";

/// When this process was started as the elevated driver helper (see
/// [`bind_winusb_elevated`]): does the job and returns the exit code. The
/// app and `modemist` call this first thing in `main`.
pub fn helper_main() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some(HELPER_ARG) {
        return None;
    }
    #[cfg(windows)]
    {
        Some(sys::helper(&args[2..]))
    }
    #[cfg(not(windows))]
    {
        Some(2)
    }
}

/// Checks the helper's arguments: a USB interface's instance ID and a GUID
/// (it runs with administrator rights, so nothing else is accepted).
pub fn helper_args_ok(instance: &str, guid: &str) -> bool {
    let inst_ok = parse_instance_id(instance).is_some_and(|n| n.mi.is_some())
        && instance.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '\\' | '&' | '_' | '.' | '-' | '{' | '}' | '#'));
    let g = guid.as_bytes();
    let guid_ok = g.len() == 38
        && g[0] == b'{'
        && g[37] == b'}'
        && guid[1..37].char_indices().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() });
    inst_ok && guid_ok
}

#[cfg(test)]
mod tests;
