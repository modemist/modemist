//! SMS PDUs (3GPP TS 23.040), a port of the Go `sms` package: decode
//! SMS-DELIVER, SMS-SUBMIT and SMS-STATUS-REPORT; GSM 7-bit (default and
//! extension tables), 8-bit and UCS2 user data; user data headers and
//! concatenated (long) messages; encode SMS-SUBMIT for sending and
//! SMS-DELIVER for a fake module.
//!
//! Decoding is lenient where modules differ (set fill bits, broken UCS2)
//! and strict where guessing would corrupt text (national language tables,
//! inconsistent long-message parts).

mod deliver;
mod error;
mod fields;
mod gsm7;
mod multipart;
mod pdu;
mod submit;
mod types;
mod udh;
mod userdata;

pub use deliver::{DeliverOptions, encode_deliver};
pub use error::{Error, ErrorKind};
pub use gsm7::{decode_gsm7, encode_gsm7};
pub use multipart::reassemble;
pub use pdu::{decode_hex_pdu, decode_pdu};
pub use submit::encode_submit;
pub use types::{
    Address, Alphabet, Concatenation, InformationElement, Message, MessageType, ReassembledMessage,
    SubmitOptions, SubmitPart, Timestamp, UserDataHeader,
};

#[cfg(test)]
mod json_tests {
    use super::*;

    #[test]
    fn message_json_matches_go() {
        let m =
            decode_hex_pdu("00040B912143658709F10000428062214365230AE8329BFD4697D9EC37").unwrap();
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"type":"deliver","service_center":{"value":"","type_of_address":0,"alphanumeric":false},"peer":{"value":"+12345678901","type_of_address":145,"alphanumeric":false},"protocol_identifier":0,"data_coding_scheme":0,"alphabet":"gsm7","text":"hellohello","service_center_time":{"time":"2024-08-26T12:34:56+08:00","offset_minutes":480},"message_reference":0,"status_report_request":false,"more_messages":false}"#
        );
        let parts = encode_submit(&SubmitOptions {
            destination: "10086".into(),
            text: "A".repeat(161),
            concat_reference: 7,
            ..SubmitOptions::default()
        })
        .unwrap();
        let m = decode_pdu(&parts[1].pdu).unwrap();
        let j = serde_json::to_value(&m).unwrap();
        assert_eq!(
            j["header"],
            serde_json::json!({"elements": [{"identifier": 0, "data": "BwIC"}], "concatenation": {"reference": 7, "sixteen_bit": false, "total": 2, "sequence": 2}})
        );
        let j = serde_json::to_value(&parts[0]).unwrap();
        assert_eq!(j["sequence"], 1);
    }

    #[test]
    fn go_json_edge_cases() {
        let binary = Message {
            binary: vec![1, 2, 3, 4],
            alphabet: Alphabet::EightBit,
            ..Message::default()
        };
        let j = serde_json::to_value(&binary).unwrap();
        assert_eq!(j["binary"], "AQIDBA==");
        assert_eq!(j["alphabet"], "8bit");
        let h = UserDataHeader {
            elements: vec![InformationElement {
                identifier: 0x70,
                data: vec![],
            }],
            concatenation: None,
        };
        assert_eq!(
            serde_json::to_string(&h).unwrap(),
            r#"{"elements":[{"identifier":112,"data":null}]}"#
        );
        assert_eq!(
            serde_json::to_string(&UserDataHeader::default()).unwrap(),
            r#"{"elements":null}"#
        );
        let utc =
            decode_hex_pdu("00040B912143658709F10000428062214365000AE8329BFD4697D9EC37").unwrap();
        assert_eq!(
            serde_json::to_value(utc.service_center_time.unwrap()).unwrap()["time"],
            "2024-08-26T12:34:56Z"
        );
        let report =
            decode_hex_pdu("00027A0B912143658709F1428062214365234280622153652300").unwrap();
        let j = serde_json::to_value(&report).unwrap();
        assert_eq!(j["type"], "status_report");
        assert_eq!(j["status"], 0);
        assert_eq!(j["discharge_time"]["time"], "2024-08-26T12:35:56+08:00");
    }
}
