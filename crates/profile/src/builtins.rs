//! Conversions and parsers too odd for the declarative rules. Each says
//! which module needs it and why. Profiles name them (`bands:lte_bitmask`,
//! `parser: fibocom_gtact`).

use std::sync::OnceLock;

use regex_lite::Regex;
use serde_json::{Map, Value};

use crate::Record;
use crate::fieldspec::parse_band_list;
use crate::parse::split_fields;

/// A named field conversion (`name:<conv>` in a field spec).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conv {
    /// Quectel LTE modules (EC25 family) give LTE bands as a hex bitmask:
    /// bit n-1 = band n, e.g. 0x15 -> [1, 3, 5]. Can be wider than 64 bits.
    LteBitmask,
    /// One Fibocom band code -> band number: 103 -> 3, 5078 -> 78.
    FibocomBand,
    /// Fibocom band codes "103:5078" -> ["B3", "n78"].
    FibocomBands,
}

impl Conv {
    pub(crate) fn by_name(name: &str) -> Option<Conv> {
        match name {
            "lte_bitmask" => Some(Conv::LteBitmask),
            "fibocom_band" => Some(Conv::FibocomBand),
            "fibocom_bands" => Some(Conv::FibocomBands),
            _ => None,
        }
    }

    pub(crate) fn convert(self, raw: &str) -> Result<Value, String> {
        match self {
            Conv::LteBitmask => decode_lte_bitmask(raw).map(Value::from),
            Conv::FibocomBand => {
                let code: i64 = raw.trim().parse().map_err(|_| format!("{raw:?} is not a band code"))?;
                let name = fibocom_band_name(code).ok_or_else(|| format!("unknown band code {code}"))?;
                Ok(Value::from(band_number(&name)))
            }
            Conv::FibocomBands => {
                let mut out = Vec::new();
                for p in raw.split(':').map(str::trim).filter(|p| !p.is_empty()) {
                    let code: i64 = p.parse().map_err(|_| format!("{p:?} is not a band code"))?;
                    out.push(fibocom_band_name(code).ok_or_else(|| format!("unknown band code {code}"))?);
                }
                Ok(Value::from(out))
            }
        }
    }
}

/// Decodes one Fibocom band code: LTE `B<n>` = 100+n; NR `n<n>` = 500+n
/// (n<10), 5000+n (n<100), 50000+n (n>=100).
pub fn fibocom_band_name(code: i64) -> Option<String> {
    match code {
        50000.. => Some(format!("n{}", code - 50000)),
        5000.. => Some(format!("n{}", code - 5000)),
        500.. => Some(format!("n{}", code - 500)),
        101..=199 => Some(format!("B{}", code - 100)),
        _ => None,
    }
}

/// Encodes "B3" / "n78" / "U1" (UMTS band I) for AT+GTACT (103 / 5078 / 1).
pub fn fibocom_band_code(band: &str) -> Option<i64> {
    let mut chars = band.chars();
    let first = chars.next()?;
    let n: i64 = chars.as_str().parse().ok().filter(|n| *n > 0)?;
    match first {
        'U' | 'u' => (n < 100).then_some(n),
        'B' | 'b' => Some(100 + n),
        'n' | 'N' => Some(match n {
            1..=9 => 500 + n,
            10..=99 => 5000 + n,
            _ => 50000 + n,
        }),
        _ => None,
    }
}

/// The number of a decoded band name ("B3" -> 3, "n78" -> 78).
fn band_number(name: &str) -> i64 {
    name[1..].parse().unwrap_or(0)
}

/// Encodes band numbers as the hex mask EC25-class modules use
/// ([1, 3, 5] -> "0x15"). Band 0 is ignored.
pub fn lte_bitmask(bands: &[u32]) -> String {
    let mut nibbles: Vec<u8> = Vec::new(); // least significant first
    for &b in bands.iter().filter(|b| **b > 0) {
        let bit = (b - 1) as usize;
        if nibbles.len() <= bit / 4 {
            nibbles.resize(bit / 4 + 1, 0);
        }
        nibbles[bit / 4] |= 1 << (bit % 4);
    }
    while nibbles.len() > 1 && nibbles.last() == Some(&0) {
        nibbles.pop();
    }
    if nibbles.is_empty() {
        return "0x0".into();
    }
    let hex: String = nibbles.iter().rev().map(|n| char::from_digit(u32::from(*n), 16).unwrap_or('0')).collect();
    format!("0x{}", hex.to_uppercase())
}

/// Reads a hex band mask of any width ("0x80800C5" -> [1, 3, 7, 8, 20, 28]).
fn decode_lte_bitmask(raw: &str) -> Result<Vec<i64>, String> {
    let lower = raw.trim().to_ascii_lowercase();
    let hex = lower.strip_prefix("0x").unwrap_or(&lower);
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{raw:?} is not a hex band mask"));
    }
    let mut out = Vec::new();
    for (pos, c) in hex.chars().rev().enumerate() {
        let n = c.to_digit(16).unwrap_or(0);
        for bit in 0..4 {
            if n & (1 << bit) != 0 {
                out.push((pos * 4 + bit + 1) as i64);
            }
        }
    }
    Ok(out)
}

/// A parser for whole answers that line rules cannot describe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Parser {
    /// Fibocom AT+GTACT?: "+GTACT: <rat>,<pref1>,<pref2>,<band>,<band>,..."
    /// with UMTS (<100), LTE (100+n) and NR codes in one flat list. One
    /// "locked" record per network type with its band numbers, and one
    /// "act" record with the first three fields as read (pref2 is empty in
    /// dual mode), because a band lock has to send them back unchanged.
    FibocomGtact,
    /// Fibocom AT+GTACT=?: "(rats),(pref1),(pref2),(gsm),(umts),(lte),
    /// (cdma),(evdo),(nr)" with LTE / NR as GTACT band codes. One
    /// "supported" record per network type. The lists are told apart by
    /// position only (GSM 850 would read as an NR code), so fewer than nine
    /// lists is an error.
    FibocomGtactSupported,
}

impl Parser {
    pub(crate) fn by_name(name: &str) -> Option<Parser> {
        match name {
            "fibocom_gtact" => Some(Parser::FibocomGtact),
            "fibocom_gtact_supported" => Some(Parser::FibocomGtactSupported),
            _ => None,
        }
    }

    pub(crate) fn parse(self, lines: &[String]) -> Result<Vec<Record>, String> {
        let Some(line) = lines.iter().find(|l| l.to_uppercase().starts_with("+GTACT:")) else {
            return Ok(Vec::new());
        };
        match self {
            Parser::FibocomGtact => gtact(line),
            Parser::FibocomGtactSupported => gtact_supported(line),
        }
    }
}

fn band_record(kind: &str, rat: &str, bands: Vec<i64>) -> Record {
    let mut r = Map::new();
    r.insert("kind".into(), kind.into());
    r.insert("rat".into(), rat.into());
    r.insert("bands".into(), bands.into());
    r
}

fn gtact(line: &str) -> Result<Vec<Record>, String> {
    let parts = split_fields(line.get("+GTACT:".len()..).unwrap_or("").trim(), ",");
    let (mut umts, mut lte, mut nr) = (Vec::new(), Vec::new(), Vec::new());
    for p in parts.iter().skip(3) {
        let Ok(code) = p.parse::<i64>() else { continue };
        if code > 0 && code < 100 {
            umts.push(code);
            continue;
        }
        let name = fibocom_band_name(code).ok_or_else(|| format!("unknown band code {code}"))?;
        if name.starts_with('n') { &mut nr } else { &mut lte }.push(band_number(&name));
    }
    let mut out: Vec<Record> = [("umts", umts), ("lte", lte), ("nr", nr)]
        .into_iter()
        .filter(|(_, b)| !b.is_empty())
        .map(|(rat, b)| band_record("locked", rat, b))
        .collect();
    if let Ok(act) = parts.first().map_or("", |s| s.trim()).parse::<i64>() {
        let field = |i: usize| parts.get(i).map_or("", |s| s.trim()).to_string();
        let mut r = Map::new();
        r.insert("kind".into(), "act".into());
        r.insert("act".into(), act.into());
        r.insert("pref1".into(), field(1).into());
        r.insert("pref2".into(), field(2).into());
        out.push(r);
    }
    Ok(out)
}

fn gtact_supported(line: &str) -> Result<Vec<Record>, String> {
    static GROUPS: OnceLock<Regex> = OnceLock::new();
    let re = GROUPS.get_or_init(|| Regex::new(r"\(([^)]*)\)").expect("groups regex"));
    let groups: Vec<&str> = re.captures_iter(line).map(|c| c.get(1).map_or("", |m| m.as_str())).collect();
    if groups.len() < 9 {
        return Err(format!("expected 9 bracketed lists, got {}", groups.len()));
    }
    let mut out = Vec::new();
    for (rat, index, coded) in [("umts", 4, false), ("lte", 5, true), ("nr", 8, true)] {
        let codes = parse_band_list(groups[index])
            .ok_or_else(|| format!("{rat} list {:?} is not a band list", groups[index]))?;
        let mut bands = Vec::new();
        for c in codes {
            if !coded {
                bands.push(c);
                continue;
            }
            match fibocom_band_name(c) {
                Some(name) if (rat == "lte") == name.starts_with('B') => bands.push(band_number(&name)),
                _ => return Err(format!("band code {c} does not belong in the {rat} list")),
            }
        }
        if !bands.is_empty() {
            out.push(band_record("supported", rat, bands));
        }
    }
    Ok(out)
}

/// Values computed from the records of well-known features.
pub(crate) fn derive(feature: &str, records: &[Record]) -> Option<Map<String, Value>> {
    if feature != "serving_cell" {
        return None;
    }
    let (mut lte, mut nr) = (false, false);
    let mut state = "";
    for r in records {
        if state.is_empty()
            && let Some(s) = r.get("state").and_then(Value::as_str)
        {
            state = s;
        }
        if r.get("role").and_then(Value::as_str) != Some("serving") {
            continue;
        }
        match r.get("rat").and_then(Value::as_str) {
            Some("LTE") => lte = true,
            Some("NR") => nr = true,
            _ => {}
        }
    }
    let mode = match (lte, nr) {
        (true, true) => "NSA",
        (false, true) => "SA",
        (true, false) => "LTE",
        (false, false) => "none",
    };
    let mut d = Map::new();
    d.insert("mode".into(), mode.into());
    if !state.is_empty() {
        d.insert("state".into(), state.into());
    }
    Some(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fibocom_bands() {
        for (code, want) in [(103, "B3"), (141, "B41"), (501, "n1"), (5041, "n41"), (5078, "n78"), (50258, "n258")] {
            assert_eq!(fibocom_band_name(code).as_deref(), Some(want), "{code}");
            assert_eq!(fibocom_band_code(want), Some(code), "{want}");
        }
        assert_eq!(Conv::FibocomBand.convert("5078"), Ok(Value::from(78)));
        assert_eq!(fibocom_band_code("x9"), None);
        assert_eq!(fibocom_band_code("B0"), None);
        assert_eq!(fibocom_band_code("é3"), None);
        assert_eq!(Conv::FibocomBands.convert("103:5078"), Ok(serde_json::json!(["B3", "n78"])));
    }

    #[test]
    fn lte_bitmasks() {
        assert_eq!(lte_bitmask(&[1, 3, 5]), "0x15");
        assert_eq!(lte_bitmask(&[66]), "0x20000000000000000");
        assert_eq!(lte_bitmask(&[64]), "0x8000000000000000");
        assert_eq!(lte_bitmask(&[]), "0x0");
        let v = Conv::LteBitmask.convert("0x80800C5").unwrap();
        assert_eq!(crate::value::sprint(&v), "[1 3 7 8 20 28]");
        assert!(Conv::LteBitmask.convert("0xZZ").is_err());
        assert!(Conv::LteBitmask.convert("").is_err());
    }
}
