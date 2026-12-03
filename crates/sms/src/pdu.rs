use crate::fields::{
    Cursor, alphabet_from_dcs, decode_service_center, decode_timestamp, decode_tp_address,
};
use crate::userdata::decode_user_data;
use crate::{Alphabet, Error, ErrorKind, Message, MessageType};

/// Decodes a PDU given as hex (with the service-center prefix, as AT+CMGL /
/// AT+CMGR print it in PDU mode).
pub fn decode_hex_pdu(value: &str) -> Result<Message, Error> {
    if value.is_empty() || !value.len().is_multiple_of(2) || value.trim() != value {
        return Err(ErrorKind::PduEmpty.into());
    }
    decode_pdu(&decode_hex(value)?)
}

fn decode_hex(value: &str) -> Result<Vec<u8>, Error> {
    let nibble = |b: u8| -> Result<u8, Error> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            // Go: "encoding/hex: invalid byte: %#U"
            _ => {
                let printable = (0x20..=0x7e).contains(&b) || (b >= 0xa1 && b != 0xad);
                let detail = if printable {
                    format!("U+{:04X} '{}'", b, char::from(b))
                } else {
                    format!("U+{b:04X}")
                };
                Err(Error::detail(ErrorKind::PduHex, detail).context("decode SMS PDU hex"))
            }
        }
    };
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[hi, lo]| Ok((nibble(hi)? << 4) | nibble(lo)?))
        .collect()
}

/// Decodes a binary PDU (with the service-center prefix).
pub fn decode_pdu(value: &[u8]) -> Result<Message, Error> {
    if value.is_empty() {
        return Err(ErrorKind::PduEmpty.into());
    }
    if value.len() > 512 {
        return Err(ErrorKind::PduTooLarge.into());
    }
    let mut cursor = Cursor::new(value);
    let service_center =
        decode_service_center(&mut cursor).map_err(|e| e.context("decode SMS service center"))?;
    let first = cursor.byte()?;
    let mut message = match first & 0x03 {
        0 => decode_deliver(&mut cursor, first)?,
        1 => decode_submit(&mut cursor, first)?,
        2 => decode_status_report(&mut cursor, first)?,
        _ => return Err(ErrorKind::PduUnsupportedType.into()),
    };
    if cursor.remaining() != 0 {
        return Err(ErrorKind::PduTrailingData.into());
    }
    message.service_center = service_center;
    Ok(message)
}

fn decode_deliver(cursor: &mut Cursor, first: u8) -> Result<Message, Error> {
    let peer = decode_tp_address(cursor).map_err(|e| e.context("decode SMS-DELIVER originator"))?;
    let protocol_identifier = cursor.byte()?;
    let data_coding_scheme = cursor.byte()?;
    let alphabet = alphabet_from_dcs(data_coding_scheme)?;
    let timestamp = decode_timestamp(cursor)?;
    let udl = cursor.byte()?;
    let user_data = decode_user_data(cursor, alphabet, first & 0x40 != 0, udl)?;
    Ok(Message {
        kind: MessageType::Deliver,
        peer,
        protocol_identifier,
        data_coding_scheme,
        alphabet,
        text: user_data.text,
        binary: user_data.binary,
        header: user_data.header,
        service_center_time: Some(timestamp),
        more_messages: first & 0x04 == 0,
        ..Message::default()
    })
}

fn decode_submit(cursor: &mut Cursor, first: u8) -> Result<Message, Error> {
    let reference = cursor.byte()?;
    let peer = decode_tp_address(cursor).map_err(|e| e.context("decode SMS-SUBMIT destination"))?;
    let protocol_identifier = cursor.byte()?;
    let data_coding_scheme = cursor.byte()?;
    let alphabet = alphabet_from_dcs(data_coding_scheme)?;
    let validity_period = match (first >> 3) & 0x03 {
        1 | 3 => 7, // enhanced, absolute
        2 => 1,     // relative
        _ => 0,
    };
    cursor
        .take(validity_period)
        .map_err(|_| Error::from(ErrorKind::PduValidityPeriod))?;
    let udl = cursor.byte()?;
    let user_data = decode_user_data(cursor, alphabet, first & 0x40 != 0, udl)?;
    Ok(Message {
        kind: MessageType::Submit,
        peer,
        protocol_identifier,
        data_coding_scheme,
        alphabet,
        text: user_data.text,
        binary: user_data.binary,
        header: user_data.header,
        message_reference: reference,
        status_report_request: first & 0x20 != 0,
        ..Message::default()
    })
}

fn decode_status_report(cursor: &mut Cursor, first: u8) -> Result<Message, Error> {
    let reference = cursor.byte()?;
    let peer =
        decode_tp_address(cursor).map_err(|e| e.context("decode SMS-STATUS-REPORT recipient"))?;
    let service_center_time = decode_timestamp(cursor)?;
    let discharge_time = decode_timestamp(cursor)?;
    let status = cursor.byte()?;
    let mut message = Message {
        kind: MessageType::StatusReport,
        peer,
        message_reference: reference,
        status: Some(status),
        service_center_time: Some(service_center_time),
        discharge_time: Some(discharge_time),
        more_messages: first & 0x04 == 0,
        alphabet: Alphabet::Gsm7,
        ..Message::default()
    };
    if cursor.remaining() == 0 {
        return Ok(message);
    }
    let parameter_indicator = cursor.byte()?;
    if parameter_indicator & 0x80 != 0 || parameter_indicator & 0x78 != 0 {
        return Err(ErrorKind::StatusReportParameter.into());
    }
    if parameter_indicator & 0x01 != 0 {
        message.protocol_identifier = cursor.byte()?;
    }
    if parameter_indicator & 0x02 != 0 {
        message.data_coding_scheme = cursor.byte()?;
        message.alphabet = alphabet_from_dcs(message.data_coding_scheme)?;
    }
    if parameter_indicator & 0x04 != 0 {
        let udl = cursor.byte()?;
        let user_data = decode_user_data(cursor, message.alphabet, first & 0x40 != 0, udl)?;
        message.text = user_data.text;
        message.binary = user_data.binary;
        message.header = user_data.header;
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::format_rfc3339;

    #[test]
    fn known_sms_deliver_pdu() {
        // SMSC absent; +12345678901; GSM7 "hellohello"; 2024-08-26 12:34:56 +08:00.
        let m =
            decode_hex_pdu("00040B912143658709F10000428062214365230AE8329BFD4697D9EC37").unwrap();
        assert!(
            m.kind == MessageType::Deliver
                && m.peer.value == "+12345678901"
                && m.text == "hellohello"
                && m.alphabet == Alphabet::Gsm7,
            "{m:?}"
        );
        assert_eq!(
            format_rfc3339(&m.service_center_time.unwrap().time),
            "2024-08-26T12:34:56+08:00"
        );
    }

    #[test]
    fn known_status_report_pdu() {
        let m = decode_hex_pdu("00027A0B912143658709F1428062214365234280622153652300").unwrap();
        assert!(
            m.kind == MessageType::StatusReport
                && m.message_reference == 0x7a
                && m.peer.value == "+12345678901"
                && m.status == Some(0),
            "{m:?}"
        );
        assert_eq!(
            format_rfc3339(&m.discharge_time.unwrap().time),
            "2024-08-26T12:35:56+08:00"
        );
    }

    #[test]
    fn rejects_malformed_envelope() {
        for value in ["", "0", " 00", "GG"] {
            assert!(
                decode_hex_pdu(value).is_err(),
                "malformed hex accepted: {value:?}"
            );
        }
        let valid = "00040B912143658709F10000428062214365230AE8329BFD4697D9EC37";
        assert_eq!(
            decode_hex_pdu(&format!("{valid}00")).unwrap_err(),
            ErrorKind::PduTrailingData
        );
        assert_eq!(decode_pdu(&[0; 513]).unwrap_err(), ErrorKind::PduTooLarge);
    }

    #[test]
    fn error_texts_carry_go_context() {
        assert_eq!(
            decode_hex_pdu("GG").unwrap_err().to_string(),
            "decode SMS PDU hex: encoding/hex: invalid byte: U+0047 'G'"
        );
        assert_eq!(
            decode_hex_pdu("0\n").unwrap_err().to_string(),
            "SMS PDU is empty"
        );
        assert_eq!(
            decode_hex_pdu("01").unwrap_err().to_string(),
            "decode SMS service center: SMS PDU address is invalid"
        );
        assert_eq!(
            decode_hex_pdu("0004").unwrap_err().to_string(),
            "decode SMS-DELIVER originator: SMS PDU is truncated"
        );
        assert_eq!(
            decode_hex_pdu("0003").unwrap_err(),
            ErrorKind::PduUnsupportedType
        );
    }
}
