use crate::fields::{encode_service_center, encode_timestamp, encode_tp_address};
use crate::gsm7::encode_gsm7;
use crate::submit::{split_submit_text, upper_hex};
use crate::udh::concatenation_header;
use crate::userdata::encode_text_user_data;
use crate::{Alphabet, Error, ErrorKind};
use time::OffsetDateTime;

/// An incoming message to build as SMS-DELIVER PDUs. Real modules never
/// need this; it lets tests and the fake module produce incoming messages,
/// including long and Chinese ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliverOptions {
    /// Empty: no service-center address.
    pub service_center: String,
    /// Numeric, e.g. "10086" or "+8613800138000".
    pub sender: String,
    pub text: String,
    /// The service-center time stamp, in the offset it should carry.
    pub time: OffsetDateTime,
    pub concat_reference: u16,
}

impl Default for DeliverOptions {
    /// Empty texts and the Unix epoch.
    fn default() -> Self {
        DeliverOptions {
            service_center: String::new(),
            sender: String::new(),
            text: String::new(),
            time: OffsetDateTime::UNIX_EPOCH,
            concat_reference: 0,
        }
    }
}

/// Returns the hex PDUs (with service-center prefix) of the message, one
/// per part.
pub fn encode_deliver(o: &DeliverOptions) -> Result<Vec<String>, Error> {
    if o.text.is_empty() {
        return Err(ErrorKind::SubmitEmptyText.into());
    }
    let alphabet = if encode_gsm7(&o.text).is_ok() {
        Alphabet::Gsm7
    } else {
        Alphabet::Ucs2
    };
    let segments = split_submit_text(&o.text, alphabet, false)?;
    let smsc = encode_service_center(&o.service_center)?;
    let oa = encode_tp_address(&o.sender)?;
    let dcs = if alphabet == Alphabet::Ucs2 {
        0x08
    } else {
        0x00
    };
    let timestamp = encode_timestamp(o.time);
    let mut out = Vec::with_capacity(segments.len());
    for (i, segment) in segments.iter().enumerate() {
        let mut first = 0x04; // SMS-DELIVER, no more messages waiting
        let header = if segments.len() > 1 {
            first |= 0x40;
            Some(concatenation_header(
                o.concat_reference,
                false,
                segments.len(),
                i + 1,
            )?)
        } else {
            None
        };
        let (udl, ud) = encode_text_user_data(segment, alphabet, header.as_ref())?;
        let mut pdu = smsc.clone();
        pdu.push(first);
        pdu.extend_from_slice(&oa);
        pdu.extend_from_slice(&[0x00, dcs]);
        pdu.extend_from_slice(&timestamp);
        pdu.push(udl);
        pdu.extend_from_slice(&ud);
        out.push(upper_hex(&pdu));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MessageType, decode_hex_pdu, reassemble};
    use time::{Date, Month, Time, UtcOffset};

    #[test]
    fn round_trip() {
        let cst = UtcOffset::from_hms(8, 0, 0).unwrap();
        let when = Date::from_calendar_date(2026, Month::December, 2)
            .unwrap()
            .with_time(Time::from_hms(18, 30, 5).unwrap())
            .assume_offset(cst);
        let long = "您的流量余额为 1.2 GB，".repeat(6); // > 70 UCS2 characters: 2 parts
        let pdus = encode_deliver(&DeliverOptions {
            sender: "10086".into(),
            text: long.clone(),
            time: when,
            concat_reference: 7,
            ..DeliverOptions::default()
        })
        .unwrap();
        assert_eq!(pdus.len(), 2);
        let mut parts = Vec::new();
        for p in &pdus {
            let m = decode_hex_pdu(p).unwrap();
            let ts = m.service_center_time.unwrap();
            assert!(
                m.kind == MessageType::Deliver
                    && m.peer.value == "10086"
                    && ts.time == when
                    && ts.offset_minutes == 480,
                "{m:?}"
            );
            parts.push(m);
        }
        let whole = reassemble(&[parts[1].clone(), parts[0].clone()]).unwrap();
        assert_eq!(whole.message.text, long);

        let west = UtcOffset::from_hms(-5, 0, 0).unwrap();
        let short = encode_deliver(&DeliverOptions {
            sender: "+8613800138000".into(),
            text: "Hello".into(),
            time: when.to_offset(west),
            ..DeliverOptions::default()
        })
        .unwrap();
        let m = decode_hex_pdu(&short[0]).unwrap();
        assert!(
            m.text == "Hello"
                && m.alphabet == Alphabet::Gsm7
                && m.service_center_time.unwrap().offset_minutes == -300,
            "{m:?}"
        );
        assert_eq!(m.peer.value, "+8613800138000");
        assert!(m.service_center.value.is_empty());
    }

    #[test]
    fn rejects_empty_text_and_bad_sender() {
        assert_eq!(
            encode_deliver(&DeliverOptions::default()).unwrap_err(),
            ErrorKind::SubmitEmptyText
        );
        let o = DeliverOptions {
            sender: "INFO".into(),
            text: "x".into(),
            ..DeliverOptions::default()
        };
        assert_eq!(encode_deliver(&o).unwrap_err(), ErrorKind::PduAddress);
    }
}
