//! Parsers for the standard 3GPP TS 27.007 / 27.005 answers that every
//! cellular module is supposed to understand (a port of the Go `baseline`
//! package). It is the "works with anything that has an AT port" layer;
//! vendor-specific details live in module profiles. Anything a module does
//! not support is simply left empty.
//!
//! Parsers take the information lines of a response (`&[String]` or
//! `&[&str]`). The JSON forms of the types match the Go backend's.

mod calls;
mod data;
mod sms;
#[cfg(test)]
mod tests;

pub use calls::{ClccCall, parse_clcc, parse_clip};
pub use data::{
    AUTH_NAMES, Auth, ContextAddrs, PdpContext, auth_name, auth_number, data_context, is_ims_apn,
    parse_cgact, parse_cgauth, parse_cgcontrdp, parse_cgdcont,
};
pub use sms::{ListedPdu, Storage, parse_cmgl, parse_cmgr, parse_cmti, parse_cnmi, parse_cpms};

use serde::{Deserialize, Serialize};
use std::fmt;

/// Why a parser gave no result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The expected "+XYZ:" line was not in the response.
    NoAnswer,
    /// A malformed +CLCC list; the text says what was wrong.
    Clcc(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoAnswer => f.write_str("baseline: expected line not found"),
            Error::Clcc(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {}

// ------------------------------------------------------------------ helpers

/// The text after `prefix` (compared ignoring ASCII case), or None.
pub(crate) fn strip_prefix_fold<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let n = prefix.len();
    (line.len() >= n
        && line.as_bytes()[..n].eq_ignore_ascii_case(prefix.as_bytes())
        && line.is_char_boundary(n))
    .then(|| &line[n..])
}

/// The trimmed text after `prefix` on the first line that has it.
pub(crate) fn field<'a, S: AsRef<str>>(lines: &'a [S], prefix: &str) -> Option<&'a str> {
    lines.iter().find_map(|l| line_field(l.as_ref(), prefix))
}

/// The trimmed text after `prefix` if this line has it.
pub(crate) fn line_field<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    strip_prefix_fold(line, prefix).map(str::trim)
}

/// Splits on commas outside double quotes and unquotes the parts.
pub(crate) fn split_csv(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    for c in s.chars() {
        match c {
            '"' => in_q = !in_q,
            ',' if !in_q => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    out.push(cur.trim().to_string());
    out
}

/// A decimal number with optional sign, surrounding space ignored (Go's
/// `strconv.Atoi` on a 64-bit build).
pub(crate) fn atoi(s: &str) -> Option<i64> {
    s.trim().parse().ok()
}

/// Like [`atoi`], but 0 for text and the nearest limit for numbers out of
/// range, as Go's `strconv.Atoi` returns them alongside the error.
fn atoi_or_clamped(s: &str) -> i64 {
    use std::num::IntErrorKind;
    match s.trim().parse::<i64>() {
        Ok(n) => n,
        Err(e) if *e.kind() == IntErrorKind::PosOverflow => i64::MAX,
        Err(e) if *e.kind() == IntErrorKind::NegOverflow => i64::MIN,
        Err(_) => 0,
    }
}

/// Upper case by single characters (characters whose upper case is longer,
/// such as ß, stay as they are).
pub(crate) fn upper(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut u = c.to_uppercase();
            match (u.next(), u.next()) {
                (Some(x), None) => x,
                _ => c,
            }
        })
        .collect()
}

/// Lower case by single characters (İ becomes i).
pub(crate) fn lower(s: &str) -> String {
    s.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Writes a float the way Go's encoding/json does for these values: whole
/// numbers without ".0".
fn go_float<S: serde::Serializer>(v: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
    match *v {
        Some(x) if x.fract() == 0.0 && x.abs() < 1e15 => s.serialize_i64(x as i64),
        Some(x) => s.serialize_f64(x),
        None => s.serialize_none(),
    }
}

// ------------------------------------------------------------------ +CSQ

/// The legacy signal report (`+CSQ: <rssi>,<ber>`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Csq {
    /// None when unknown (99).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rssi_dbm: Option<i64>,
    /// 0..7, None when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ber: Option<i64>,
}

/// Parses AT+CSQ.
pub fn parse_csq<S: AsRef<str>>(lines: &[S]) -> Result<Csq, Error> {
    let v = field(lines, "+CSQ:").ok_or(Error::NoAnswer)?;
    let p = split_csv(v);
    let mut c = Csq::default();
    if let Some(n) = atoi(&p[0]).filter(|n| (0..=31).contains(n)) {
        c.rssi_dbm = Some(-113 + 2 * n);
    }
    if let Some(n) = p
        .get(1)
        .and_then(|s| atoi(s))
        .filter(|n| (0..=7).contains(n))
    {
        c.ber = Some(n);
    }
    Ok(c)
}

// ------------------------------------------------------------------ +CESQ

/// The extended signal report. LTE and NR values are in dBm / dB; None
/// means the module reported "not known" (255) or did not send the field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cesq {
    #[serde(serialize_with = "go_float", skip_serializing_if = "Option::is_none")]
    pub rsrp_dbm: Option<f64>,
    #[serde(serialize_with = "go_float", skip_serializing_if = "Option::is_none")]
    pub rsrq_db: Option<f64>,
    #[serde(serialize_with = "go_float", skip_serializing_if = "Option::is_none")]
    pub ss_rsrp_dbm: Option<f64>,
    #[serde(serialize_with = "go_float", skip_serializing_if = "Option::is_none")]
    pub ss_rsrq_db: Option<f64>,
    #[serde(serialize_with = "go_float", skip_serializing_if = "Option::is_none")]
    pub ss_sinr_db: Option<f64>,
}

/// Parses AT+CESQ:
/// `+CESQ: <rxlev>,<ber>,<rscp>,<ecno>,<rsrq>,<rsrp>[,<ss_rsrq>,<ss_rsrp>,<ss_sinr>]`.
/// Each value is the lower edge of the 27.007 range it encodes.
pub fn parse_cesq<S: AsRef<str>>(lines: &[S]) -> Result<Cesq, Error> {
    let v = field(lines, "+CESQ:").ok_or(Error::NoAnswer)?;
    let p = split_csv(v);
    let get = |i: usize, max: i64| {
        p.get(i)
            .and_then(|s| atoi(s))
            .filter(|n| (0..=max).contains(n))
            .map(|n| n as f64)
    };
    Ok(Cesq {
        rsrq_db: get(4, 34).map(|n| -20.0 + 0.5 * n),
        rsrp_dbm: get(5, 97).map(|n| -141.0 + n),
        ss_rsrq_db: get(6, 127).map(|n| -43.0 + 0.5 * n),
        ss_rsrp_dbm: get(7, 127).map(|n| -157.0 + n),
        ss_sinr_db: get(8, 127).map(|n| -23.0 + 0.5 * n),
    })
}

// ------------------------------------------------------------------ +COPS

/// What AT+COPS? reports.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Operator {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// 0 long alphanumeric, 1 short, 2 numeric.
    #[serde(skip_serializing_if = "is_zero")]
    pub format: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub act: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub act_name: String,
}

/// Names a 27.007 access technology value ("" when unknown).
pub fn act_name(act: i64) -> &'static str {
    match act {
        0 | 1 | 3 | 8 => "2G",
        2 | 4 | 5 | 6 => "3G",
        7 => "LTE",
        9 => "NB-IoT",
        10 => "LTE (5G core)",
        11 | 12 => "5G SA",
        13 => "5G NSA",
        _ => "",
    }
}

/// Parses AT+COPS?: `+COPS: <mode>[,<format>,<oper>[,<AcT>]]`.
pub fn parse_cops<S: AsRef<str>>(lines: &[S]) -> Result<Operator, Error> {
    let v = field(lines, "+COPS:").ok_or(Error::NoAnswer)?;
    let p = split_csv(v);
    let mut o = Operator::default();
    if p.len() >= 3 {
        o.format = atoi_or_clamped(&p[1]);
        o.name = p[2].clone();
    }
    if let Some(n) = p.get(3).and_then(|s| atoi(s)) {
        o.act = Some(n);
        o.act_name = act_name(n).to_string();
    }
    Ok(o)
}

// ------------------------------------------------------------------ +CREG / +CEREG / +C5GREG

/// The `<stat>` of a +CxREG answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Registration {
    pub stat: i64,
    pub name: String,
}

/// Names a 27.007 registration status.
pub fn reg_name(stat: i64) -> String {
    match stat {
        0 => "not registered",
        1 => "home",
        2 => "searching",
        3 => "denied",
        4 => "unknown",
        5 => "roaming",
        6 | 7 => "SMS only",
        8 => "emergency only",
        10 => "home (CSFB not preferred)",
        11 => "roaming (CSFB not preferred)",
        _ => return format!("stat {stat}"),
    }
    .to_string()
}

impl Registration {
    /// Home or roaming (including SMS-only variants).
    pub fn is_registered(&self) -> bool {
        matches!(self.stat, 1 | 5 | 6 | 7 | 10 | 11)
    }
}

/// Parses the read form `+CEREG: <n>,<stat>[,...]` for the given prefix
/// ("+CREG:", "+CGREG:", "+CEREG:", "+C5GREG:").
pub fn parse_reg<S: AsRef<str>>(lines: &[S], prefix: &str) -> Result<Registration, Error> {
    let v = field(lines, prefix).ok_or(Error::NoAnswer)?;
    let p = split_csv(v);
    let stat = p.get(1).and_then(|s| atoi(s)).ok_or(Error::NoAnswer)?;
    Ok(Registration {
        stat,
        name: reg_name(stat),
    })
}

// ------------------------------------------------------------------ SIM, radio, identity

/// Reads AT+CPIN? from its information lines and final result code:
/// "READY", "SIM PIN", …, "NOT INSERTED", "FAILURE", "BUSY", the final
/// result itself for other errors, or "".
pub fn sim_state<S: AsRef<str>>(lines: &[S], final_result: &str) -> String {
    if let Some(v) = field(lines, "+CPIN:") {
        return v.to_string(); // READY, SIM PIN, SIM PUK, ...
    }
    if let Some(code) = final_result.strip_prefix("+CME ERROR:") {
        return match code.trim() {
            "10" | "SIM not inserted" => "NOT INSERTED",
            "13" | "SIM failure" => "FAILURE",
            "14" | "SIM busy" => "BUSY",
            _ => final_result,
        }
        .to_string();
    }
    String::new()
}

/// Parses AT+CFUN? ("+CFUN: 1" or "+CFUN: 1,0").
pub fn parse_cfun<S: AsRef<str>>(lines: &[S]) -> Result<i64, Error> {
    let v = field(lines, "+CFUN:").ok_or(Error::NoAnswer)?;
    atoi(&split_csv(v)[0]).ok_or(Error::NoAnswer)
}

/// The information text of a simple query such as AT+CGMI, accepting both
/// the bare form and the "+CGMI: ..." form.
pub fn text<S: AsRef<str>>(lines: &[S], prefix: &str) -> String {
    if let Some(v) = field(lines, prefix) {
        return v.trim_matches('"').to_string();
    }
    lines
        .iter()
        .map(|l| l.as_ref().trim())
        .find(|s| !s.is_empty())
        .map(|s| s.trim_matches('"').to_string())
        .unwrap_or_default()
}

/// Finds the IMEI in the answer to AT+CGSN ("" when there is none).
pub fn parse_imei<S: AsRef<str>>(lines: &[S]) -> String {
    for l in lines {
        let l = l.as_ref();
        let s = l
            .strip_prefix("+CGSN:")
            .unwrap_or(l)
            .trim()
            .trim_matches(|c| c == '"' || c == ' ');
        if (14..=17).contains(&s.len()) && all_digits(s) {
            return s.to_string();
        }
    }
    String::new()
}

/// Reads EF_ICCID (file 2FE2) through the standard restricted SIM access
/// command; [`parse_iccid`] decodes the answer.
pub const ICCID_COMMAND: &str = "AT+CRSM=176,12258,0,0,10";

/// Decodes `+CRSM: 144,0,"98680021436587092143"` (swapped BCD); "" when
/// the answer is not a successful read of digits.
pub fn parse_iccid<S: AsRef<str>>(lines: &[S]) -> String {
    let Some(v) = field(lines, "+CRSM:") else {
        return String::new();
    };
    let p = split_csv(v);
    if p.len() < 3 || p[0] != "144" {
        return String::new();
    }
    let hex = p[2].as_bytes();
    let mut b = Vec::with_capacity(hex.len());
    for &[first, second] in hex.as_chunks::<2>().0 {
        b.push(second.to_ascii_uppercase());
        b.push(first.to_ascii_uppercase());
    }
    while b.last() == Some(&b'F') {
        b.pop();
    }
    match String::from_utf8(b) {
        Ok(s) if all_digits(&s) => s,
        _ => String::new(),
    }
}

// ------------------------------------------------------------------ +CIREG

/// The IMS registration state (AT+CIREG?, 27.007 §8.71). IMS carries VoLTE
/// calls and, on 5G SA and some LTE networks, SMS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ims {
    pub registered: bool,
    /// Voice accepted by the network, when the module reports services
    /// (`<ext_info>`, only with AT+CIREG=2 on most modules).
    #[serde(skip_serializing_if = "is_false")]
    pub voice: bool,
    /// SMS over IMS accepted by the network (from `<ext_info>`).
    #[serde(skip_serializing_if = "is_false")]
    pub sms: bool,
    /// The raw `<ext_info>` bits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ext: Option<i64>,
}

/// Parses `+CIREG: <n>,<reg_info>[,<ext_info>]`. Some firmware (Fibocom
/// FM650) prints "+ CIREG:" with a space.
pub fn parse_cireg<S: AsRef<str>>(lines: &[S]) -> Result<Ims, Error> {
    for l in lines {
        let u = upper(&l.as_ref().split_whitespace().collect::<String>());
        let Some(rest) = u.strip_prefix("+CIREG:") else {
            continue;
        };
        let p = split_csv(rest);
        let reg = p.get(1).and_then(|s| atoi(s)).ok_or(Error::NoAnswer)?;
        let mut ims = Ims {
            registered: reg == 1,
            ..Ims::default()
        };
        if let Some(ext) = p.get(2).and_then(|s| atoi(s)) {
            ims.ext = Some(ext);
            ims.voice = ext & 1 != 0;
            ims.sms = ext & 4 != 0;
        }
        return Ok(ims);
    }
    Err(Error::NoAnswer)
}
