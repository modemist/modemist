//! The computer Modemist runs on, as far as USB network modes go.

use serde::{Deserialize, Serialize};

/// The computer Modemist runs on, as far as USB network modes go: which
/// interface types its own drivers handle without installing anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    /// macos, windows11, windows10, linux, android, openwrt.
    pub kind: String,
    /// For people.
    pub name: String,
    /// The key in a profile's `usb_prefer`.
    pub prefer: String,
    /// Usable USB network types (`usb_modes` net values).
    pub nets: Vec<String>,
}

impl Host {
    /// Whether this computer can use a USB network type.
    pub fn usable(&self, net: &str) -> bool {
        self.nets.iter().any(|n| n == net)
    }
}

/// Plan §3.4: what each system's own drivers can use (kind, name, prefer, nets).
const HOSTS: &[(&str, &str, &str, &[&str])] = &[
    ("android", "Android", "android", &["ecm", "ncm"]),
    ("linux", "Linux", "linux", &["qmi", "ecm", "ncm", "mbim", "rndis"]),
    ("macos", "macOS", "macos", &["ecm", "ncm"]),
    ("openwrt", "OpenWrt", "openwrt", &["qmi"]),
    ("windows10", "Windows 10", "windows", &["mbim", "rndis"]),
    ("windows11", "Windows 11", "windows", &["ncm", "mbim"]),
];

/// The known host kinds, sorted.
pub fn host_kinds() -> Vec<&'static str> {
    HOSTS.iter().map(|h| h.0).collect()
}

/// A host description by kind.
pub fn host_by_kind(kind: &str) -> Option<Host> {
    HOSTS.iter().find(|h| h.0 == kind).map(|(kind, name, prefer, nets)| Host {
        kind: kind.to_string(),
        name: name.to_string(),
        prefer: prefer.to_string(),
        nets: nets.iter().map(|n| n.to_string()).collect(),
    })
}

/// Works out what this computer is.
pub fn detect_host() -> Host {
    let kind = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "android") {
        "android"
    } else if cfg!(windows) {
        windows_kind()
    } else if cfg!(target_os = "linux") {
        if std::path::Path::new("/etc/openwrt_release").exists() { "openwrt" } else { "linux" }
    } else {
        let os = std::env::consts::OS;
        return Host { kind: os.into(), name: os.into(), prefer: os.into(), nets: Vec::new() };
    };
    host_by_kind(kind).unwrap_or_default()
}

/// Tells Windows 11 (build 22000 and later) from Windows 10.
#[cfg(windows)]
fn windows_kind() -> &'static str {
    #[repr(C)]
    struct OsVersionInfoW {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        csd: [u16; 128],
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
    }
    let mut v = OsVersionInfoW {
        size: std::mem::size_of::<OsVersionInfoW>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        csd: [0; 128],
    };
    // SAFETY: RtlGetVersion fills the OSVERSIONINFOW we own; its size field
    // is set as the call requires.
    let status = unsafe { RtlGetVersion(&mut v) };
    if status == 0 && v.build >= 22000 { "windows11" } else { "windows10" }
}

#[cfg(not(windows))]
fn windows_kind() -> &'static str {
    "windows10"
}
