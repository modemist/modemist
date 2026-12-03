use crate::{atoi, is_false, line_field, lower, split_csv, upper};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

// ------------------------------------------------------------------ PDP contexts

/// One data context (27.007 +CGDCONT / +CGACT / +CGCONTRDP).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PdpContext {
    pub cid: i64,
    /// IP, IPV6, IPV4V6.
    #[serde(rename = "type", skip_serializing_if = "String::is_empty")]
    pub pdp_type: String,
    pub apn: String,
    pub active: bool,
    /// The module's addresses (+CGCONTRDP).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub addrs: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dns: Vec<String>,
    /// An IMS / emergency context, not for data.
    #[serde(skip_serializing_if = "is_false")]
    pub ims: bool,
}

/// Reports APNs that carry IMS or emergency calls rather than data.
pub fn is_ims_apn(apn: &str) -> bool {
    matches!(
        lower(apn.trim()).as_str(),
        "ims" | "sos" | "emergency" | "ims.mnc" | "xcap"
    ) || lower(apn).starts_with("ims.")
}

/// The context used for data: the active non-IMS one, else the
/// lowest-listed non-IMS one (usually cid 1). From Go's
/// `DataState.DataContext`.
pub fn data_context(contexts: &[PdpContext]) -> Option<&PdpContext> {
    let mut usable = contexts.iter().filter(|c| !c.ims);
    let first = usable.clone().next();
    usable.find(|c| c.active).or(first)
}

/// Parses `+CGDCONT: <cid>,"<type>","<apn>",...` lines.
pub fn parse_cgdcont<S: AsRef<str>>(lines: &[S]) -> Vec<PdpContext> {
    let mut out = Vec::new();
    for l in lines {
        let Some(v) = line_field(l.as_ref(), "+CGDCONT:") else {
            continue;
        };
        let p = split_csv(v);
        let Some(cid) = atoi(&p[0]) else {
            continue;
        };
        if p.len() < 3 {
            continue;
        }
        out.push(PdpContext {
            cid,
            pdp_type: upper(&p[1]),
            apn: p[2].clone(),
            ims: is_ims_apn(&p[2]),
            ..PdpContext::default()
        });
    }
    out
}

/// A context's login: AT+CGAUTH? or a vendor equivalent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Auth {
    pub cid: i64,
    /// 0 none, 1 PAP, 2 CHAP, 3 PAP or CHAP (vendors).
    pub protocol: i64,
    pub username: String,
    /// Most modules do not give it back.
    pub password: String,
}

/// The API names of the login protocols, indexed by number.
pub const AUTH_NAMES: [&str; 4] = ["none", "pap", "chap", "pap_chap"];

/// The API name of a protocol number.
pub fn auth_name(protocol: i64) -> Option<&'static str> {
    usize::try_from(protocol)
        .ok()
        .and_then(|i| AUTH_NAMES.get(i).copied())
}

/// The protocol number for an API name.
pub fn auth_number(name: &str) -> Option<i64> {
    AUTH_NAMES.iter().position(|s| *s == name).map(|i| i as i64)
}

/// Parses `+CGAUTH: <cid>,<auth_prot>[,<userid>[,<password>]]` lines
/// (27.007 10.1.31; Fibocom also gives the password back): cid -> login.
pub fn parse_cgauth<S: AsRef<str>>(lines: &[S]) -> BTreeMap<i64, Auth> {
    let mut out = BTreeMap::new();
    for l in lines {
        let Some(v) = line_field(l.as_ref(), "+CGAUTH:") else {
            continue;
        };
        let p = split_csv(v);
        let Some(cid) = atoi(&p[0]) else {
            continue;
        };
        let Some(protocol) = p.get(1).and_then(|s| atoi(s)) else {
            continue;
        };
        out.insert(
            cid,
            Auth {
                cid,
                protocol,
                username: p.get(2).cloned().unwrap_or_default(),
                password: p.get(3).cloned().unwrap_or_default(),
            },
        );
    }
    out
}

/// Parses `+CGACT: <cid>,<state>` lines: cid -> active.
pub fn parse_cgact<S: AsRef<str>>(lines: &[S]) -> BTreeMap<i64, bool> {
    let mut out = BTreeMap::new();
    for l in lines {
        let Some(v) = line_field(l.as_ref(), "+CGACT:") else {
            continue;
        };
        let p = split_csv(v);
        if p.len() < 2 {
            continue;
        }
        if let (Some(cid), Some(st)) = (atoi(&p[0]), atoi(&p[1])) {
            out.insert(cid, st == 1);
        }
    }
    out
}

/// What +CGCONTRDP says about one context.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextAddrs {
    pub apn: String,
    pub addrs: Vec<String>,
    pub dns: Vec<String>,
}

/// Parses `+CGCONTRDP: <cid>,<bearer>,<apn>,<addr and mask>,<gw>,<dns1>,<dns2>,...`
/// lines (one per address family): cid -> addresses.
pub fn parse_cgcontrdp<S: AsRef<str>>(lines: &[S]) -> BTreeMap<i64, ContextAddrs> {
    let mut out: BTreeMap<i64, ContextAddrs> = BTreeMap::new();
    for l in lines {
        let Some(v) = line_field(l.as_ref(), "+CGCONTRDP:") else {
            continue;
        };
        let p = split_csv(v);
        let Some(cid) = atoi(&p[0]) else {
            continue;
        };
        let c = out.entry(cid).or_default();
        if p.len() > 2 && c.apn.is_empty() {
            c.apn = p[2].clone();
        }
        if let Some(a) = p.get(3).map(|s| addr_only(s)).filter(|a| !a.is_empty()) {
            c.addrs.push(a);
        }
        for s in p.iter().take(7).skip(5) {
            let a = addr_only(s);
            if !a.is_empty() && a != "0.0.0.0" && a != "::" {
                c.dns.push(a);
            }
        }
    }
    out
}

/// Turns the 27.007 forms into an address: "10.1.2.3.255.255.255.0"
/// (address and mask, dotted), 16 / 32 dotted bytes for IPv6, or a plain
/// address (with +CGPIAF set, "addr mask" separated by a space).
fn addr_only(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() {
        return String::new();
    }
    if let Some(a) = s.split_whitespace().next().and_then(parse_addr) {
        return a;
    }
    let parts: Vec<&str> = s.split('.').collect();
    let bytes_of = |n: usize| -> Option<Vec<u8>> {
        parts[..n]
            .iter()
            .map(|p| p.parse::<i64>().ok().and_then(|v| u8::try_from(v).ok()))
            .collect()
    };
    match parts.len() {
        // IPv4 + mask
        8 => bytes_of(4).map(|b| Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string()),
        // IPv6 (+ mask)
        16 | 32 => bytes_of(16).map(|b| {
            let mut a = [0u8; 16];
            a.copy_from_slice(&b);
            Ipv6Addr::from(a).to_string()
        }),
        _ => None,
    }
    .unwrap_or_default()
}

/// An address in its canonical text form, as Go's netip parses and prints
/// it (IPv6 may carry a zone: "fe80::1%wwan0").
fn parse_addr(s: &str) -> Option<String> {
    if let Some((addr, zone)) = s.split_once('%') {
        if zone.is_empty() {
            return None;
        }
        let a: Ipv6Addr = addr.parse().ok()?;
        return Some(format!("{a}%{zone}"));
    }
    s.parse::<IpAddr>().ok().map(|a| a.to_string())
}
