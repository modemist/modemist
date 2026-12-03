use crate::fields::{encode_service_center, encode_tp_address, normalize_numeric_address};
use crate::gsm7::{encode_gsm7, septets_for};
use crate::udh::concatenation_header;
use crate::userdata::{encode_text_user_data, validate_encoded_user_data};
use crate::{Alphabet, Error, ErrorKind, SubmitOptions, SubmitPart, UserDataHeader};

/// Builds the SMS-SUBMIT PDUs for a text, one per part (long texts get
/// concatenation headers).
pub fn encode_submit(options: &SubmitOptions) -> Result<Vec<SubmitPart>, Error> {
    if options.text.is_empty() {
        return Err(ErrorKind::SubmitEmptyText.into());
    }
    normalize_numeric_address(&options.destination)
        .map_err(|e| e.context("SMS-SUBMIT destination"))?;
    if !options.service_center.is_empty() {
        normalize_numeric_address(&options.service_center)
            .map_err(|e| e.context("SMS-SUBMIT service center"))?;
    }
    let alphabet = match options.force_alphabet {
        Some(a) => a,
        None if encode_gsm7(&options.text).is_ok() => Alphabet::Gsm7,
        None => Alphabet::Ucs2,
    };
    if alphabet == Alphabet::EightBit {
        return Err(ErrorKind::SubmitInvalidAlphabet.into());
    }
    if alphabet == Alphabet::Gsm7
        && let Err(e) = encode_gsm7(&options.text)
    {
        return Err(Error::join(ErrorKind::SubmitInvalidAlphabet, e));
    }

    let segments = split_submit_text(&options.text, alphabet, options.use_16bit_reference)?;
    if segments.len() > 255 {
        return Err(ErrorKind::SubmitTooManyParts.into());
    }
    let total = segments.len();
    let mut parts = Vec::with_capacity(total);
    for (index, segment) in segments.iter().enumerate() {
        let header = if total > 1 {
            Some(concatenation_header(
                options.concat_reference,
                options.use_16bit_reference,
                total,
                index + 1,
            )?)
        } else {
            None
        };
        let part = encode_submit_part(
            options,
            segment,
            alphabet,
            header.as_ref(),
            index + 1,
            total,
        )
        .map_err(|e| e.context(format_args!("encode SMS-SUBMIT part {}", index + 1)))?;
        parts.push(part);
    }
    Ok(parts)
}

fn encode_submit_part(
    options: &SubmitOptions,
    text: &str,
    alphabet: Alphabet,
    header: Option<&UserDataHeader>,
    sequence: usize,
    total: usize,
) -> Result<SubmitPart, Error> {
    let smsc = encode_service_center(&options.service_center)?;
    let destination = encode_tp_address(&options.destination)?;
    let mut first = 0x01;
    if options.request_status_report {
        first |= 0x20;
    }
    if header.is_some() {
        first |= 0x40;
    }
    let dcs = if alphabet == Alphabet::Ucs2 {
        0x08
    } else {
        0x00
    };
    let (udl, user_data) = encode_text_user_data(text, alphabet, header)?;
    validate_encoded_user_data(udl, &user_data, alphabet)?;
    let mut tpdu = vec![first, 0x00]; // TP-MR 0: the module assigns it
    tpdu.extend_from_slice(&destination);
    tpdu.extend_from_slice(&[0x00, dcs, udl]);
    tpdu.extend_from_slice(&user_data);
    let tpdu_length = tpdu.len();
    let mut pdu = smsc;
    pdu.extend_from_slice(&tpdu);
    Ok(SubmitPart {
        sequence,
        total,
        alphabet,
        hex: upper_hex(&pdu),
        pdu,
        tpdu_length,
    })
}

pub(crate) fn upper_hex(b: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789ABCDEF";
    b.iter()
        .flat_map(|x| {
            [
                H[usize::from(x >> 4)] as char,
                H[usize::from(x & 0x0f)] as char,
            ]
        })
        .collect()
}

/// Splits text into the parts of a (possibly long) message.
pub(crate) fn split_submit_text(
    text: &str,
    alphabet: Alphabet,
    sixteen_bit_reference: bool,
) -> Result<Vec<String>, Error> {
    let ucs2 = alphabet == Alphabet::Ucs2;
    let single_limit = if ucs2 { 70 } else { 160 };
    let concat_limit = match (ucs2, sixteen_bit_reference) {
        (false, false) => 153,
        (false, true) => 152,
        (true, false) => 67,
        (true, true) => 66,
    };
    let measure = |c: char| -> Result<usize, Error> {
        if ucs2 {
            Ok(if u32::from(c) > 0xffff { 2 } else { 1 })
        } else {
            septets_for(c)
        }
    };
    let mut total_units = 0;
    for c in text.chars() {
        total_units += measure(c)?;
    }
    if total_units <= single_limit {
        return Ok(vec![text.to_string()]);
    }
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut used = 0;
    for c in text.chars() {
        let units = measure(c)?;
        if units > concat_limit {
            return Err(ErrorKind::PduUserDataTooLong.into());
        }
        if used != 0 && used + units > concat_limit {
            segments.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push(c);
        used += units;
    }
    if !current.is_empty() {
        segments.push(current);
    }
    if segments.len() > 255 {
        return Err(ErrorKind::SubmitTooManyParts.into());
    }
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MessageType, decode_pdu};

    fn opts(destination: &str, text: &str) -> SubmitOptions {
        SubmitOptions {
            destination: destination.into(),
            text: text.into(),
            ..SubmitOptions::default()
        }
    }

    #[test]
    fn known_sms_submit_pdu() {
        let parts = encode_submit(&opts("+12345678901", "hellohello")).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(
            parts[0].hex,
            "0001000B912143658709F100000AE8329BFD4697D9EC37"
        );
        assert_eq!(parts[0].tpdu_length, 22);
        let decoded = decode_pdu(&parts[0].pdu).unwrap();
        assert!(
            decoded.kind == MessageType::Submit
                && decoded.peer.value == "+12345678901"
                && decoded.text == "hellohello",
            "{decoded:?}"
        );
    }

    #[test]
    fn segmentation_boundaries() {
        let tests = [
            ("gsm single", "A".repeat(160), Alphabet::Gsm7, 1),
            ("gsm multipart", "A".repeat(161), Alphabet::Gsm7, 2),
            ("gsm extension single", "{".repeat(80), Alphabet::Gsm7, 1),
            ("gsm extension multipart", "{".repeat(81), Alphabet::Gsm7, 2),
            ("ucs2 single", "中".repeat(70), Alphabet::Ucs2, 1),
            ("ucs2 multipart", "中".repeat(71), Alphabet::Ucs2, 2),
            ("surrogate single", "🙂".repeat(35), Alphabet::Ucs2, 1),
            ("surrogate multipart", "🙂".repeat(36), Alphabet::Ucs2, 2),
        ];
        for (name, text, alphabet, part_count) in tests {
            let parts = encode_submit(&SubmitOptions {
                concat_reference: 0x7a,
                ..opts("10086", &text)
            })
            .unwrap();
            assert_eq!(parts.len(), part_count, "{name}");
            let mut decoded_text = String::new();
            for (index, part) in parts.iter().enumerate() {
                assert!(
                    part.sequence == index + 1
                        && part.total == parts.len()
                        && part.alphabet == alphabet,
                    "{name}: part[{index}]={part:?}"
                );
                let decoded = decode_pdu(&part.pdu).unwrap();
                decoded_text.push_str(&decoded.text);
                if parts.len() > 1 {
                    let c = decoded.header.as_ref().and_then(|h| h.concatenation);
                    assert!(
                        c.is_some_and(
                            |c| c.reference == 0x7a && usize::from(c.sequence) == index + 1
                        ),
                        "{name}: part[{index}] header={:?}",
                        decoded.header
                    );
                }
            }
            assert_eq!(
                decoded_text, text,
                "{name}: decoded segments differ from input"
            );
        }
    }

    #[test]
    fn uses_16bit_reference_and_status_request() {
        let parts = encode_submit(&SubmitOptions {
            concat_reference: 0x7abc,
            use_16bit_reference: true,
            request_status_report: true,
            ..opts("+8613800138000", &"A".repeat(161))
        })
        .unwrap();
        assert_eq!(parts.len(), 2);
        for part in &parts {
            let decoded = decode_pdu(&part.pdu).unwrap();
            let c = decoded.header.as_ref().and_then(|h| h.concatenation);
            assert!(
                decoded.status_report_request
                    && c.is_some_and(|c| c.sixteen_bit && c.reference == 0x7abc),
                "{decoded:?}"
            );
        }
    }

    #[test]
    fn rejects_invalid_inputs() {
        assert_eq!(
            encode_submit(&opts("10086", "")).unwrap_err(),
            ErrorKind::SubmitEmptyText
        );
        let err = encode_submit(&opts("bad", "x")).unwrap_err();
        assert_eq!(err, ErrorKind::PduAddress);
        assert_eq!(
            err.to_string(),
            "SMS-SUBMIT destination: SMS PDU address is invalid"
        );
        let err = encode_submit(&SubmitOptions {
            force_alphabet: Some(Alphabet::Gsm7),
            ..opts("10086", "中文")
        })
        .unwrap_err();
        assert_eq!(err, ErrorKind::SubmitInvalidAlphabet);
        assert_eq!(
            err.to_string(),
            "SMS-SUBMIT forced alphabet is invalid for text\n\
             text contains a rune outside the GSM 7-bit default and extension alphabets: U+4E2D"
        );
        let err = encode_submit(&SubmitOptions {
            force_alphabet: Some(Alphabet::EightBit),
            ..opts("10086", "x")
        })
        .unwrap_err();
        assert_eq!(err, ErrorKind::SubmitInvalidAlphabet);
    }

    #[test]
    fn too_many_parts() {
        let err = encode_submit(&opts("10086", &"A".repeat(153 * 255 + 1))).unwrap_err();
        assert_eq!(err, ErrorKind::SubmitTooManyParts);
        assert_eq!(
            encode_submit(&opts("10086", &"A".repeat(153 * 255)))
                .unwrap()
                .len(),
            255
        );
    }
}
