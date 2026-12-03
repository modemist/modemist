use crate::{Error, atoi, field, split_csv, strip_prefix_fold};
use serde::{Deserialize, Serialize};

/// One +CPMS memory: name, messages used, capacity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Storage {
    pub name: String,
    pub used: i64,
    pub total: i64,
}

/// Parses AT+CPMS? (27.005):
/// `+CPMS: "ME",3,180,"ME",3,180,"ME",3,180` — the first triple is
/// `<mem1>`, the storage that AT+CMGL / AT+CMGR / AT+CMGD act on.
pub fn parse_cpms<S: AsRef<str>>(lines: &[S]) -> Result<Storage, Error> {
    let v = field(lines, "+CPMS:").ok_or(Error::NoAnswer)?;
    let p = split_csv(v);
    if p.len() < 3 {
        return Err(Error::NoAnswer);
    }
    match (atoi(&p[1]), atoi(&p[2])) {
        (Some(used), Some(total)) => Ok(Storage {
            name: p[0].clone(),
            used,
            total,
        }),
        _ => Err(Error::NoAnswer),
    }
}

/// Parses AT+CNMI? ("+CNMI: 2,1,0,0,0") into `(mode, mt)`; `mt` 1 means
/// new messages are stored and announced with +CMTI.
pub fn parse_cnmi<S: AsRef<str>>(lines: &[S]) -> Result<(i64, i64), Error> {
    let v = field(lines, "+CNMI:").ok_or(Error::NoAnswer)?;
    let p = split_csv(v);
    if p.len() < 2 {
        return Err(Error::NoAnswer);
    }
    match (atoi(&p[0]), atoi(&p[1])) {
        (Some(mode), Some(mt)) => Ok((mode, mt)),
        _ => Err(Error::NoAnswer),
    }
}

/// Parses the new-message URC `+CMTI: "ME",4` into `(memory, index)`.
pub fn parse_cmti(line: &str) -> Option<(String, i64)> {
    let rest = strip_prefix_fold(line, "+CMTI:")?;
    let mut p = split_csv(rest.trim());
    if p.len() < 2 {
        return None;
    }
    let index = atoi(&p[1])?;
    Some((p.swap_remove(0), index))
}

/// One message from AT+CMGL=4 in PDU mode.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListedPdu {
    pub index: i64,
    /// 0 received unread, 1 received read, 2 stored unsent, 3 stored sent.
    pub stat: i64,
    pub pdu: String,
}

/// Parses the PDU-mode listing:
///
/// ```text
/// +CMGL: <index>,<stat>,[<alpha>],<length>
/// <pdu>
/// ```
pub fn parse_cmgl<S: AsRef<str>>(lines: &[S]) -> Vec<ListedPdu> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i].as_ref();
        i += 1;
        let Some(rest) = strip_prefix_fold(l, "+CMGL:") else {
            continue;
        };
        let p = split_csv(rest.trim());
        if p.len() < 2 || i >= lines.len() {
            continue;
        }
        let next = lines[i].as_ref().trim();
        let (Some(index), Some(stat)) = (atoi(&p[0]), atoi(&p[1])) else {
            continue;
        };
        if next.starts_with("+CMGL:") || !is_hex(next) {
            continue;
        }
        out.push(ListedPdu {
            index,
            stat,
            pdu: next.to_string(),
        });
        i += 1;
    }
    out
}

fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parses a PDU-mode read, `+CMGR: <stat>,[<alpha>],<length>` then the PDU
/// line, into `(stat, pdu)`.
pub fn parse_cmgr<S: AsRef<str>>(lines: &[S]) -> Option<(i64, String)> {
    for (i, l) in lines.iter().enumerate() {
        let Some(rest) = strip_prefix_fold(l.as_ref(), "+CMGR:") else {
            continue;
        };
        let Some(next) = lines.get(i + 1).map(|n| n.as_ref().trim()) else {
            continue;
        };
        let p = split_csv(rest.trim());
        if let Some(stat) = atoi(&p[0])
            && is_hex(next)
        {
            return Some((stat, next.to_string()));
        }
    }
    None
}
