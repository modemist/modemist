use crate::udh::encode_user_data_header;
use crate::{
    Alphabet, Concatenation, Error, ErrorKind, InformationElement, Message, MessageType,
    ReassembledMessage, UserDataHeader,
};

/// Validates and joins one complete concatenated SMS. It accepts decoded
/// SMS-DELIVER or SMS-SUBMIT messages in any order, but never guesses
/// across missing, duplicate, or inconsistent parts.
pub fn reassemble(parts: &[Message]) -> Result<ReassembledMessage, Error> {
    let Some(first) = parts.first() else {
        return Err(ErrorKind::ReassemblyNoParts.into());
    };
    let (first_concat, first_elements) =
        reassembly_header(first).map_err(|e| e.context("part 1"))?;
    if usize::from(first_concat.total) != parts.len() {
        return Err(ErrorKind::ReassemblyIncomplete.into());
    }
    let mut ordered: Vec<Option<&Message>> = vec![None; parts.len()];
    for (index, part) in parts.iter().enumerate() {
        let context = || format!("part {}", index + 1);
        let (concat, elements) = reassembly_header(part).map_err(|e| e.context(context()))?;
        if !same_concatenation(&first_concat, &concat)
            || !same_reassembly_envelope(first, part)
            || first_elements != elements
        {
            return Err(Error::from(ErrorKind::ReassemblyMismatch).context(context()));
        }
        // The header check above keeps 1 <= sequence <= total.
        let Some(slot) = ordered.get_mut(usize::from(concat.sequence).wrapping_sub(1)) else {
            return Err(Error::from(ErrorKind::ReassemblyMismatch).context(context()));
        };
        if slot.is_some() {
            return Err(Error::from(ErrorKind::ReassemblyDuplicatePart)
                .context(format_args!("sequence {}", concat.sequence)));
        }
        *slot = Some(part);
    }
    let mut ordered_parts = Vec::with_capacity(ordered.len());
    for (sequence, part) in ordered.into_iter().enumerate() {
        match part {
            Some(p) => ordered_parts.push(p),
            None => {
                return Err(Error::from(ErrorKind::ReassemblyIncomplete)
                    .context(format_args!("sequence {}", sequence + 1)));
            }
        }
    }

    let mut message = ordered_parts[0].clone();
    message.header = (!first_elements.is_empty()).then_some(UserDataHeader {
        elements: first_elements,
        concatenation: None,
    });
    message.text.clear();
    message.binary.clear();
    for part in ordered_parts {
        if message.alphabet == Alphabet::EightBit {
            if !part.text.is_empty() {
                return Err(ErrorKind::ReassemblyMismatch.into());
            }
            message.binary.extend_from_slice(&part.binary);
            continue;
        }
        if !part.binary.is_empty() {
            return Err(ErrorKind::ReassemblyMismatch.into());
        }
        message.text.push_str(&part.text);
    }
    Ok(ReassembledMessage {
        message,
        reference: first_concat.reference,
        sixteen_bit: first_concat.sixteen_bit,
        original_parts: parts.len(),
    })
}

/// The part's concatenation and its other header elements.
fn reassembly_header(message: &Message) -> Result<(Concatenation, Vec<InformationElement>), Error> {
    if message.kind != MessageType::Deliver && message.kind != MessageType::Submit {
        return Err(ErrorKind::ReassemblyMismatch.into());
    }
    let Some((header, concat)) = message
        .header
        .as_ref()
        .and_then(|h| Some((h, h.concatenation?)))
    else {
        return Err(ErrorKind::ReassemblyNotConcatenated.into());
    };
    // Re-encoding applies the same duplicate, length, and structured-vs-IE
    // consistency checks as the wire decoder.
    encode_user_data_header(header).map_err(|e| Error::join(ErrorKind::ReassemblyMismatch, e))?;
    let elements = header
        .elements
        .iter()
        .filter(|e| e.identifier != 0x00 && e.identifier != 0x08)
        .cloned()
        .collect();
    Ok((concat, elements))
}

fn same_concatenation(left: &Concatenation, right: &Concatenation) -> bool {
    left.reference == right.reference
        && left.sixteen_bit == right.sixteen_bit
        && left.total == right.total
}

fn same_reassembly_envelope(left: &Message, right: &Message) -> bool {
    if left.kind != right.kind
        || left.peer != right.peer
        || left.protocol_identifier != right.protocol_identifier
        || left.data_coding_scheme != right.data_coding_scheme
        || left.alphabet != right.alphabet
    {
        return false;
    }
    !(left.kind == MessageType::Submit
        && (left.message_reference != right.message_reference
            || left.status_report_request != right.status_report_request))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::udh::concatenation_header;
    use crate::{Address, SubmitOptions, decode_pdu, encode_submit};

    #[test]
    fn submit_parts_in_any_order() {
        let text = "part{}".repeat(40);
        let encoded = encode_submit(&SubmitOptions {
            destination: "+12345678901".into(),
            text: text.clone(),
            concat_reference: 0x42,
            ..SubmitOptions::default()
        })
        .unwrap();
        assert!(encoded.len() >= 2, "part count={}", encoded.len());
        let mut messages: Vec<Message> = encoded
            .iter()
            .map(|p| decode_pdu(&p.pdu).unwrap())
            .collect();
        messages.reverse();
        let r = reassemble(&messages).unwrap();
        assert!(
            r.message.text == text
                && r.reference == 0x42
                && !r.sixteen_bit
                && r.original_parts == messages.len()
                && r.message.header.is_none(),
            "{r:?}"
        );
    }

    #[test]
    fn binary_parts() {
        let part = |sequence, binary: Vec<u8>| Message {
            kind: MessageType::Deliver,
            peer: Address {
                value: "10086".into(),
                type_of_address: 0x81,
                alphanumeric: false,
            },
            alphabet: Alphabet::EightBit,
            data_coding_scheme: 0x04,
            binary,
            header: Some(concatenation_header(0x1234, true, 2, sequence).unwrap()),
            ..Message::default()
        };
        let got = reassemble(&[part(1, vec![1, 2]), part(2, vec![3, 4])]).unwrap();
        assert!(
            got.message.binary == [1, 2, 3, 4] && got.reference == 0x1234 && got.sixteen_bit,
            "{got:?}"
        );
    }

    #[test]
    fn rejects_incomplete_duplicate_and_mismatch() {
        let encoded = encode_submit(&SubmitOptions {
            destination: "10086".into(),
            text: "A".repeat(161),
            concat_reference: 7,
            ..SubmitOptions::default()
        })
        .unwrap();
        let first = decode_pdu(&encoded[0].pdu).unwrap();
        let mut second = decode_pdu(&encoded[1].pdu).unwrap();
        assert_eq!(
            reassemble(std::slice::from_ref(&first)).unwrap_err(),
            ErrorKind::ReassemblyIncomplete
        );
        let err = reassemble(&[first.clone(), first.clone()]).unwrap_err();
        assert_eq!(err, ErrorKind::ReassemblyDuplicatePart);
        assert_eq!(
            err.to_string(),
            "sequence 1: SMS reassembly contains a duplicate sequence"
        );
        second.peer.value = "10010".into();
        let err = reassemble(&[first, second]).unwrap_err();
        assert_eq!(err, ErrorKind::ReassemblyMismatch);
        assert_eq!(
            err.to_string(),
            "part 2: SMS reassembly parts do not belong to one message"
        );
        assert_eq!(reassemble(&[]).unwrap_err(), ErrorKind::ReassemblyNoParts);
        let err = reassemble(&[Message::default()]).unwrap_err();
        assert_eq!(err, ErrorKind::ReassemblyNotConcatenated);
        assert_eq!(
            err.to_string(),
            "part 1: SMS reassembly part has no concatenation header"
        );
    }
}
