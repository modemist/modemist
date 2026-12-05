//! Which network interface of this computer belongs to a USB module, and
//! whether it got an address: what "network works" means in the setup
//! wizard. macOS reads `ioreg`, Linux reads sysfs (both matched by USB bus
//! and address, so two modules of the same model are told apart), Windows
//! looks for network adapters under the device's instance ID
//! (`crate::windev`). Port of the Go `hostnet` package.

use serde::Serialize;

/// A network interface that belongs to a module.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Nic {
    pub name: String,
    pub up: bool,
    /// Without link-local 169.254.x.x.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ipv4: Vec<String>,
    /// Global ones only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ipv6: Vec<String>,
}

impl Nic {
    pub fn has_address(&self) -> bool {
        !self.ipv4.is_empty() || !self.ipv6.is_empty()
    }

    /// The module's own address as seen from here: by convention the first
    /// host of this interface's IPv4 /24 (x.y.z.1), where a capability
    /// inside the module listens.
    pub fn gateway_guess(&self) -> Option<std::net::Ipv4Addr> {
        let ip: std::net::Ipv4Addr = self.ipv4.first()?.parse().ok()?;
        let o = ip.octets();
        let gw = std::net::Ipv4Addr::new(o[0], o[1], o[2], 1);
        (gw != ip).then_some(gw)
    }
}

/// Network interfaces of the USB device with this Windows instance ID.
pub async fn for_instance(instance: &str) -> Result<Vec<Nic>, String> {
    let instance = instance.to_string();
    let rows = tokio::task::spawn_blocking(move || crate::windev::nic_rows(&instance)).await.map_err(|e| e.to_string())??;
    let mut names: Vec<&str> = vec![];
    for r in &rows {
        if !names.contains(&r.0.as_str()) {
            names.push(&r.0);
        }
    }
    Ok(names.iter().map(|n| describe(n, &rows)).collect())
}

/// Network interfaces of the USB device at `bus.addr` (`vid:pid` to be sure
/// on macOS). `Err` when this system is not supported yet.
pub async fn for_usb(bus: u32, addr: u8, vid: u16, pid: u16) -> Result<Vec<Nic>, String> {
    let names = names_for_usb(bus, addr, vid, pid).await?;
    let addrs = interface_addrs();
    Ok(names.into_iter().map(|n| describe(&n, &addrs)).collect())
}

fn is_net_name(s: &str) -> bool {
    ["en", "eth", "usb", "wwan", "rmnet", "wwp", "enx"].iter().any(|p| s.starts_with(p))
}

/// (name, up, address) for every address of every interface.
fn interface_addrs() -> Vec<(String, bool, std::net::IpAddr)> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut out = vec![];
    #[cfg(unix)]
    // SAFETY: getifaddrs fills a list we walk read-only and free once.
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut p = ifap;
        while !p.is_null() {
            let ifa = &*p;
            p = ifa.ifa_next;
            if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
            let up = ifa.ifa_flags & (libc::IFF_UP as u32) != 0;
            match (*ifa.ifa_addr).sa_family as i32 {
                libc::AF_INET => {
                    let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let ip = std::net::Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
                    out.push((name, up, ip.into()));
                }
                libc::AF_INET6 => {
                    let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    out.push((name, up, std::net::Ipv6Addr::from(sa.sin6_addr.s6_addr).into()));
                }
                _ => out.push((name, up, std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))),
            }
        }
        libc::freeifaddrs(ifap);
    }
    out
}

fn describe(name: &str, addrs: &[(String, bool, std::net::IpAddr)]) -> Nic {
    let mut nic = Nic { name: name.to_string(), ..Default::default() };
    for (n, up, ip) in addrs.iter().filter(|a| a.0 == name) {
        let _ = n;
        nic.up |= *up;
        match ip {
            std::net::IpAddr::V4(v4) if !v4.is_unspecified() && !v4.is_link_local() => nic.ipv4.push(v4.to_string()),
            std::net::IpAddr::V6(v6) if is_global_v6(v6) => nic.ipv6.push(v6.to_string()),
            _ => {}
        }
    }
    nic
}

/// This computer's global IPv6 addresses (interfaces that are up).
pub fn global_v6() -> Vec<std::net::Ipv6Addr> {
    let mut out: Vec<std::net::Ipv6Addr> = interface_addrs()
        .into_iter()
        .filter_map(|(_, up, ip)| match ip {
            std::net::IpAddr::V6(v6) if up && is_global_v6(&v6) => Some(v6),
            _ => None,
        })
        .collect();
    out.dedup();
    out
}

fn is_global_v6(ip: &std::net::Ipv6Addr) -> bool {
    let s = ip.segments()[0];
    !ip.is_loopback() && !ip.is_unspecified() && (s & 0xffc0) != 0xfe80 && (s & 0xfe00) != 0xfc00 && (s & 0xff00) != 0xff00
}

#[cfg(target_os = "macos")]
async fn names_for_usb(bus: u32, addr: u8, vid: u16, pid: u16) -> Result<Vec<String>, String> {
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new("/usr/sbin/ioreg").args(["-r", "-c", "IOUSBHostDevice", "-l", "-w0"]).output(),
    )
    .await
    .map_err(|_| "ioreg timed out".to_string())?
    .map_err(|e| e.to_string())?;
    Ok(parse_ioreg(&String::from_utf8_lossy(&out.stdout), bus, addr, vid, pid))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
async fn names_for_usb(bus: u32, addr: u8, _vid: u16, _pid: u16) -> Result<Vec<String>, String> {
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).ok().and_then(|s| s.trim().parse::<u32>().ok());
    let mut out = vec![];
    let ents = std::fs::read_dir("/sys/class/net").map_err(|e| e.to_string())?;
    for e in ents.flatten() {
        let Ok(dev) = std::fs::canonicalize(e.path().join("device")) else { continue };
        let mut d = dev.as_path();
        loop {
            if let (Some(b), Some(a)) = (read(d.join("busnum")), read(d.join("devnum"))) {
                if b == bus && a == addr as u32 {
                    out.push(e.file_name().to_string_lossy().into_owned());
                }
                break;
            }
            match d.parent() {
                Some(p) if p != std::path::Path::new("/") => d = p,
                _ => break,
            }
        }
    }
    Ok(out)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
async fn names_for_usb(_bus: u32, _addr: u8, _vid: u16, _pid: u16) -> Result<Vec<String>, String> {
    Err("finding a USB device's network interface is not supported on this system yet".into())
}

struct Node {
    depth: usize,
    class: String,
    props: Vec<(String, String)>,
    children: Vec<usize>,
}

/// Finds the device in `ioreg -r -c IOUSBHostDevice -l -w0` output and the
/// BSD names of the network interfaces under it (not under nested USB
/// devices of a hub).
pub fn parse_ioreg(text: &str, bus: u32, addr: u8, vid: u16, pid: u16) -> Vec<String> {
    let mut nodes: Vec<Node> = vec![];
    let mut roots = vec![];
    let mut stack: Vec<usize> = vec![];
    for line in text.lines() {
        if let Some(i) = line.find("+-o ") {
            let class = line[i..]
                .find("<class ")
                .map(|c| line[i + c + 7..].chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_').collect())
                .unwrap_or_default();
            while stack.last().is_some_and(|&s| nodes[s].depth >= i) {
                stack.pop();
            }
            let id = nodes.len();
            nodes.push(Node { depth: i, class, props: vec![], children: vec![] });
            match stack.last() {
                Some(&p) => nodes[p].children.push(id),
                None => roots.push(id),
            }
            stack.push(id);
            continue;
        }
        let Some(&cur) = stack.last() else { continue };
        let t = line.trim_start_matches([' ', '|']).trim();
        if let Some(rest) = t.strip_prefix('"') {
            if let Some((k, v)) = rest.split_once("\" = ") {
                if !nodes[cur].props.iter().any(|p| p.0 == k) {
                    nodes[cur].props.push((k.to_string(), v.trim_matches('"').to_string()));
                }
            }
        }
    }
    let prop = |n: &Node, k: &str| n.props.iter().find(|p| p.0 == k).map(|p| p.1.clone());
    let num = |n: &Node, k: &str| prop(n, k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(-1);
    fn names(nodes: &[Node], id: usize, top: bool, out: &mut Vec<String>) {
        let n = &nodes[id];
        if !top && n.class == "IOUSBHostDevice" {
            return;
        }
        if let Some(b) = n.props.iter().find(|p| p.0 == "BSD Name").map(|p| &p.1) {
            if is_net_name(b) {
                out.push(b.clone());
            }
        }
        for &c in &n.children {
            names(nodes, c, false, out);
        }
    }
    let mut todo: Vec<usize> = roots.clone();
    while let Some(id) = todo.pop() {
        let n = &nodes[id];
        if n.class == "IOUSBHostDevice"
            && num(n, "idVendor") == vid as i64
            && num(n, "idProduct") == pid as i64
            && num(n, "USB Address") == addr as i64
            && (num(n, "locationID") >> 24) == bus as i64
        {
            let mut out = vec![];
            names(&nodes, id, true, &mut out);
            return out;
        }
        todo.extend(n.children.iter().rev());
    }
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;

    const IOREG: &str = r#"+-o RM520N-GL@01100000  <class IOUSBHostDevice, id 0x1000a1b2c, registered, matched, active, busy 0 (5 ms), retain 30>
  | {
  |   "idProduct" = 2049
  |   "USB Address" = 4
  |   "idVendor" = 11388
  |   "locationID" = 17825792
  | }
  |
  +-o IOUSBHostInterface@4  <class IOUSBHostInterface, id 0x1000a1b40>
  | +-o AppleUSBECMData  <class AppleUSBECMData>
  |   +-o en9  <class IOEthernetInterface>
  |       {
  |         "BSD Name" = "en9"
  |       }
  +-o Hub@01120000  <class IOUSBHostDevice>
    | {
    |   "idProduct" = 1
    | }
    +-o en10  <class IOEthernetInterface>
        {
          "BSD Name" = "en10"
        }
"#;

    #[test]
    fn finds_the_interface_under_the_device() {
        assert_eq!(parse_ioreg(IOREG, 1, 4, 0x2C7C, 0x0801), vec!["en9"]);
        assert!(parse_ioreg(IOREG, 1, 5, 0x2C7C, 0x0801).is_empty());
        assert!(parse_ioreg(IOREG, 2, 4, 0x2C7C, 0x0801).is_empty());
    }

    #[test]
    fn gateway() {
        let n = Nic { name: "en9".into(), up: true, ipv4: vec!["192.168.225.34".into()], ipv6: vec![] };
        assert_eq!(n.gateway_guess(), Some("192.168.225.1".parse().unwrap()));
        assert!(n.has_address());
    }
}
