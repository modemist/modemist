use serde::{Serialize, Serializer};
use std::fmt::Write;
use time::OffsetDateTime;

/// The TPDU kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
pub enum MessageType {
    #[default]
    #[serde(rename = "deliver")]
    Deliver,
    #[serde(rename = "submit")]
    Submit,
    #[serde(rename = "status_report")]
    StatusReport,
}

impl MessageType {
    /// The JSON / Go name.
    pub fn as_str(self) -> &'static str {
        match self {
            MessageType::Deliver => "deliver",
            MessageType::Submit => "submit",
            MessageType::StatusReport => "status_report",
        }
    }
}

/// The user-data alphabet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
pub enum Alphabet {
    #[default]
    #[serde(rename = "gsm7")]
    Gsm7,
    #[serde(rename = "8bit")]
    EightBit,
    #[serde(rename = "ucs2")]
    Ucs2,
}

impl Alphabet {
    /// The JSON / Go name.
    pub fn as_str(self) -> &'static str {
        match self {
            Alphabet::Gsm7 => "gsm7",
            Alphabet::EightBit => "8bit",
            Alphabet::Ucs2 => "ucs2",
        }
    }
}

/// A service-center or TP address.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Address {
    /// Digits ("+" first for international numbers) or alphanumeric text.
    pub value: String,
    pub type_of_address: u8,
    pub alphanumeric: bool,
}

/// A service-center timestamp, in its own UTC offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Timestamp {
    #[serde(serialize_with = "rfc3339")]
    pub time: OffsetDateTime,
    pub offset_minutes: i32,
}

/// One user-data-header information element.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct InformationElement {
    pub identifier: u8,
    #[serde(serialize_with = "base64_or_null")]
    pub data: Vec<u8>,
}

/// Concatenated-message information (IE 0x00 or 0x08).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
pub struct Concatenation {
    pub reference: u16,
    pub sixteen_bit: bool,
    pub total: u8,
    pub sequence: u8,
}

/// A user data header.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UserDataHeader {
    #[serde(serialize_with = "seq_or_null")]
    pub elements: Vec<InformationElement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concatenation: Option<Concatenation>,
}

/// A decoded SMS-DELIVER, SMS-SUBMIT or SMS-STATUS-REPORT.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Message {
    #[serde(rename = "type")]
    pub kind: MessageType,
    pub service_center: Address,
    /// Originator (deliver), destination (submit) or recipient (report).
    pub peer: Address,
    pub protocol_identifier: u8,
    pub data_coding_scheme: u8,
    pub alphabet: Alphabet,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// The user data of an 8-bit message.
    #[serde(skip_serializing_if = "Vec::is_empty", serialize_with = "base64")]
    pub binary: Vec<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<UserDataHeader>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_center_time: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discharge_time: Option<Timestamp>,
    pub message_reference: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u8>,
    pub status_report_request: bool,
    pub more_messages: bool,
}

/// What to send with [`encode_submit`](crate::encode_submit).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubmitOptions {
    /// Empty: the module's default service center.
    pub service_center: String,
    /// Digits, optionally with a leading "+".
    pub destination: String,
    pub text: String,
    /// None picks GSM 7-bit when the text fits it, else UCS2.
    pub force_alphabet: Option<Alphabet>,
    pub request_status_report: bool,
    pub concat_reference: u16,
    pub use_16bit_reference: bool,
}

/// One encoded SMS-SUBMIT.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SubmitPart {
    pub sequence: usize,
    pub total: usize,
    pub alphabet: Alphabet,
    /// Service-center prefix and TPDU.
    #[serde(serialize_with = "base64")]
    pub pdu: Vec<u8>,
    /// `pdu` in upper-case hex, for AT+CMGS.
    pub hex: String,
    /// The TPDU length that AT+CMGS wants.
    pub tpdu_length: usize,
}

/// A long message joined from its parts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReassembledMessage {
    pub message: Message,
    pub reference: u16,
    pub sixteen_bit: bool,
    pub original_parts: usize,
}

// ------------------------------------------------------------------ JSON as Go writes it

/// Bytes as standard base64, like Go's `[]byte`.
fn base64<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(v.len().div_ceil(3) * 4);
    for chunk in v.chunks(3) {
        let b = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let n = b(0) << 16 | b(1) << 8 | b(2);
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                T[(n >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    s.serialize_str(&out)
}

/// Empty bytes as null (what Go writes for a nil slice).
fn base64_or_null<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
    if v.is_empty() {
        s.serialize_none()
    } else {
        base64(v, s)
    }
}

fn seq_or_null<S: Serializer, T: Serialize>(v: &[T], s: S) -> Result<S::Ok, S::Error> {
    if v.is_empty() {
        s.serialize_none()
    } else {
        v.serialize(s)
    }
}

/// RFC 3339 with the time's own offset, like Go's `time.Time`.
fn rfc3339<S: Serializer>(t: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&format_rfc3339(t))
}

pub(crate) fn format_rfc3339(t: &OffsetDateTime) -> String {
    let mut out = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    );
    if t.nanosecond() != 0 {
        let frac = format!("{:09}", t.nanosecond());
        out.push('.');
        out.push_str(frac.trim_end_matches('0'));
    }
    let off = t.offset().whole_minutes();
    if off == 0 {
        out.push('Z');
    } else {
        let sign = if off < 0 { '-' } else { '+' };
        let off = off.unsigned_abs();
        let _ = write!(out, "{sign}{:02}:{:02}", off / 60, off % 60);
    }
    out
}
