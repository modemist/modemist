use crate::{Error, atoi, is_false, line_field, split_csv};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write;

/// One call from AT+CLCC (27.007 7.18):
/// `+CLCC: <idx>,<dir>,<stat>,<mode>,<mpty>[,<number>,<type>[,<alpha>]]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClccCall {
    pub index: i64,
    /// `<dir>` 1 = mobile terminated.
    pub incoming: bool,
    /// 0 active, 1 held, 2 dialing, 3 alerting, 4 incoming, 5 waiting.
    pub state: i64,
    /// 0 voice, 1 data, 2 fax, 9 unknown.
    pub mode: i64,
    #[serde(skip_serializing_if = "is_false")]
    pub multiparty: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub number: String,
}

impl ClccCall {
    /// A voice call (mode 0, or 9 that some modules give VoLTE).
    pub fn voice(&self) -> bool {
        self.mode == 0 || self.mode == 9
    }
}

/// Parses the +CLCC lines of a successful AT+CLCC. Malformed lines are an
/// error: a call list read wrongly would end or invent calls.
pub fn parse_clcc<S: AsRef<str>>(lines: &[S]) -> Result<Vec<ClccCall>, Error> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for l in lines {
        let l = l.as_ref();
        let Some(v) = line_field(l, "+CLCC:") else {
            continue;
        };
        let p = split_csv(v);
        if p.len() < 5 || p.len() > 8 {
            return Err(Error::Clcc(format!(
                "+CLCC: {} fields in {}",
                p.len(),
                go_quote(l)
            )));
        }
        let mut n = [0i64; 5];
        for (i, x) in n.iter_mut().enumerate() {
            *x = atoi(&p[i]).ok_or_else(|| {
                Error::Clcc(format!(
                    "+CLCC: field {} of {} is not a number",
                    i + 1,
                    go_quote(l)
                ))
            })?;
        }
        if !(1..=255).contains(&n[0])
            || !(0..=1).contains(&n[1])
            || !(0..=5).contains(&n[2])
            || !(0..=1).contains(&n[4])
        {
            return Err(Error::Clcc(format!(
                "+CLCC: out of range in {}",
                go_quote(l)
            )));
        }
        if !seen.insert(n[0]) {
            return Err(Error::Clcc(format!("+CLCC: index {} twice", n[0])));
        }
        out.push(ClccCall {
            index: n[0],
            incoming: n[1] == 1,
            state: n[2],
            mode: n[3],
            multiparty: n[4] == 1,
            number: p.get(5).map(|s| clean_number(s)).unwrap_or_default(),
        });
    }
    Ok(out)
}

/// Reads the number from `+CLIP: "<number>",<type>,...`. None for other
/// lines; an empty number means it was withheld.
pub fn parse_clip(line: &str) -> Option<String> {
    let v = line_field(line, "+CLIP:")?;
    Some(clean_number(&split_csv(v)[0]))
}

/// Keeps what a phone number may hold; anything else gives "".
fn clean_number(s: &str) -> String {
    let s = s.trim();
    if s.len() > 40 || !s.chars().all(|c| "+0123456789*#".contains(c)) {
        return String::new();
    }
    s.to_string()
}

/// Quotes like Go's `%q`, for error texts.
fn go_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c == '\x7f' => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c if c.is_control() || (c.is_whitespace() && c != ' ') => {
                let _ = if (c as u32) < 0x10000 {
                    write!(out, "\\u{:04x}", c as u32)
                } else {
                    write!(out, "\\U{:08x}", c as u32)
                };
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
