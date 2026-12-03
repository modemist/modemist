//! Field specs: how to read one comma-separated field of an answer line.
//!
//! ```text
//! _                    skip
//! name                 number if it looks like one, else text
//! name:str             always text (keeps leading zeros, e.g. MNC "01")
//! name:int             integer
//! name:hex             hexadecimal integer
//! name:float           number
//! name:bands           "1:3:8" -> [1, 3, 8]
//! name:<builtin>       a named conversion (see builtins.rs)
//! name=enum            look the raw value up in the profile's enums
//! name:int*0.5-23.5    arithmetic after the conversion, left to right
//! ```
//!
//! Values listed as invalid ("-", "", "255" ...) leave the field out.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex_lite::Regex;
use serde_json::Value;

use crate::builtins::Conv;
use crate::value::{float, normalize_number};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Auto,
    Str,
    Int,
    Hex,
    Float,
    Bands,
    Conv(Conv),
}

/// One parsed field spec.
#[derive(Clone, Debug)]
pub(crate) struct FieldSpec {
    pub skip: bool,
    pub name: String,
    pub enum_name: String,
    kind: Kind,
    ops: Vec<(u8, f64)>,
}

fn spec_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([a-z][a-z0-9_]*)(?::([a-z][a-z0-9_]*))?(?:=([a-z][a-z0-9_]*))?((?:[*/+-][0-9.]+)*)$")
            .expect("field spec regex")
    })
}

fn op_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"([*/+-])([0-9.]+)").expect("op regex"))
}

impl FieldSpec {
    /// Parses a spec such as `rsrp:int-141` or `bw_mhz=nr_bw`.
    pub(crate) fn parse(s: &str) -> Result<FieldSpec, String> {
        let s = s.trim();
        if s.is_empty() || s == "_" {
            return Ok(FieldSpec {
                skip: true,
                name: String::new(),
                enum_name: String::new(),
                kind: Kind::Auto,
                ops: vec![],
            });
        }
        let caps = spec_re().captures(s).ok_or_else(|| format!("bad field spec {s:?}"))?;
        let group = |i| caps.get(i).map_or("", |m| m.as_str());
        let kind = match group(2) {
            "" | "auto" => Kind::Auto,
            "str" => Kind::Str,
            "int" => Kind::Int,
            "hex" => Kind::Hex,
            "float" => Kind::Float,
            "bands" => Kind::Bands,
            other => Kind::Conv(Conv::by_name(other).ok_or_else(|| format!("field {s:?}: unknown type {other:?}"))?),
        };
        let mut ops = Vec::new();
        for o in op_re().captures_iter(group(4)) {
            let num = o.get(2).map_or("", |m| m.as_str());
            let v: f64 = num.parse().map_err(|_| format!("field {s:?}: bad number {num:?}"))?;
            ops.push((o.get(1).map_or(b'+', |m| m.as_str().as_bytes()[0]), v));
        }
        let enum_name = group(3).to_string();
        if !ops.is_empty() && (kind == Kind::Str || kind == Kind::Bands || !enum_name.is_empty()) {
            return Err(format!("field {s:?}: arithmetic needs a number type"));
        }
        Ok(FieldSpec { skip: false, name: group(1).to_string(), enum_name, kind, ops })
    }

    /// Converts one raw field.
    pub(crate) fn value(&self, raw: &str, enums: &BTreeMap<String, BTreeMap<String, Value>>) -> Result<Value, String> {
        let name = &self.name;
        if !self.enum_name.is_empty() {
            return enums
                .get(&self.enum_name)
                .and_then(|t| t.get(raw))
                .map(normalize_number)
                .ok_or_else(|| format!("{name}: {raw:?} not in enum {}", self.enum_name));
        }
        let v = match self.kind {
            Kind::Str => return Ok(Value::String(raw.to_string())),
            Kind::Auto => {
                if !numberish(raw) {
                    return Ok(Value::String(raw.to_string()));
                }
                match raw.parse::<i64>() {
                    Ok(n) => Value::from(n),
                    Err(_) => float(raw.parse::<f64>().map_err(|_| format!("{name}: {raw:?} is not a number"))?),
                }
            }
            Kind::Int => Value::from(raw.parse::<i64>().map_err(|_| format!("{name}: {raw:?} is not an integer"))?),
            Kind::Hex => {
                let lower = raw.to_lowercase();
                let digits = lower.strip_prefix("0x").unwrap_or(&lower);
                Value::from(i64::from_str_radix(digits, 16).map_err(|_| format!("{name}: {raw:?} is not hexadecimal"))?)
            }
            Kind::Float => float(raw.parse::<f64>().map_err(|_| format!("{name}: {raw:?} is not a number"))?),
            Kind::Bands => {
                let bands = parse_band_list(raw).ok_or_else(|| format!("{name}: {raw:?} is not a band list"))?;
                return Ok(Value::from(bands));
            }
            Kind::Conv(c) => c.convert(raw).map_err(|e| format!("{name}: {e}"))?,
        };
        if self.ops.is_empty() {
            return Ok(v);
        }
        let mut x = v.as_f64().ok_or_else(|| format!("{name}: arithmetic on non-number {v}"))?;
        for (sym, val) in &self.ops {
            match sym {
                b'*' => x *= val,
                b'/' => x /= val,
                b'+' => x += val,
                _ => x -= val,
            }
        }
        Ok(normalize_number(&float((x * 1000.0).round() / 1000.0)))
    }
}

/// Whether `s` is a plain decimal number (`[+-]?[0-9]+(\.[0-9]+)?`).
fn numberish(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (int, frac) = match s.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (s, None),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    digits(int) && frac.is_none_or(digits)
}

/// Reads "1:3:5", "1,3,5", "(1-3,7)" and the like.
pub(crate) fn parse_band_list(raw: &str) -> Option<Vec<i64>> {
    let raw = raw.trim().trim_matches(['(', ')']);
    let mut out = Vec::new();
    for p in raw.split([':', ',']).map(str::trim).filter(|p| !p.is_empty()) {
        let (lo, hi) = match p.split_once('-') {
            Some((lo, hi)) => (lo, Some(hi)),
            None => (p, None),
        };
        let a: i64 = lo.trim().parse().ok()?;
        let b = match hi {
            None => a,
            Some(hi) => {
                let b: i64 = hi.trim().parse().ok()?;
                if b < a || b - a > 512 {
                    return None;
                }
                b
            }
        };
        out.extend(a..=b);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::sprint;

    #[test]
    fn band_lists() {
        for (input, want) in [
            ("1:3:5", "[1 3 5]"),
            ("(1,3,5)", "[1 3 5]"),
            ("(38-41,78)", "[38 39 40 41 78]"),
            ("()", "[]"),
            (" 1 : 3 ", "[1 3]"),
        ] {
            let got = parse_band_list(input).unwrap_or_else(|| panic!("{input:?} refused"));
            assert_eq!(sprint(&Value::from(got)), want, "{input:?}");
        }
        for input in ["1;AT", "5-3", "1-9999", "B3"] {
            assert!(parse_band_list(input).is_none(), "{input:?} accepted");
        }
    }

    #[test]
    fn specs() {
        let no_enums = BTreeMap::new();
        let f = FieldSpec::parse("sinr:int*0.5-23.5").unwrap();
        assert_eq!(f.value("70", &no_enums), Ok(Value::from(11.5)));
        let f = FieldSpec::parse("rsrp:int-141").unwrap();
        assert_eq!(f.value("63", &no_enums), Ok(Value::from(-78)));
        let f = FieldSpec::parse("tx:int*0.1").unwrap();
        assert_eq!(f.value("230", &no_enums), Ok(Value::from(23)));
        let f = FieldSpec::parse("cell:hex").unwrap();
        assert_eq!(f.value("0x52BF337", &no_enums), Ok(Value::from(86766391)));
        let f = FieldSpec::parse("v").unwrap();
        assert_eq!(f.value("007", &no_enums), Ok(Value::from(7)));
        assert_eq!(f.value("1.5", &no_enums), Ok(Value::from(1.5)));
        assert_eq!(f.value("TDD", &no_enums), Ok(Value::from("TDD")));
        let f = FieldSpec::parse("mnc:str").unwrap();
        assert_eq!(f.value("01", &no_enums), Ok(Value::from("01")));
        assert!(FieldSpec::parse("_").unwrap().skip);
        for bad in ["v:int*x", "v:str*2", "v:nope", "V", "v=e*2", "1v"] {
            assert!(FieldSpec::parse(bad).is_err(), "{bad} accepted");
        }
    }
}
