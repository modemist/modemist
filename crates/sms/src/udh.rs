use crate::{Concatenation, Error, ErrorKind, InformationElement, UserDataHeader};

/// Parses a user data header; returns it and how many bytes it took.
pub(crate) fn parse_user_data_header(data: &[u8]) -> Result<(UserDataHeader, usize), Error> {
    let malformed = || Error::from(ErrorKind::UdhMalformed);
    let invalid = || Error::from(ErrorKind::UdhInvalidConcatenation);
    let Some(&first) = data.first() else {
        return Err(malformed());
    };
    let header_bytes = usize::from(first) + 1;
    if header_bytes > data.len() || header_bytes == 1 {
        return Err(malformed());
    }
    let mut result = UserDataHeader::default();
    let mut offset = 1;
    while offset < header_bytes {
        if header_bytes - offset < 2 {
            return Err(malformed());
        }
        let (identifier, length) = (data[offset], usize::from(data[offset + 1]));
        offset += 2;
        if length > header_bytes - offset {
            return Err(malformed());
        }
        let value = data[offset..offset + length].to_vec();
        offset += length;
        let concatenation = match identifier {
            0x00 => {
                if length != 3 {
                    return Err(invalid());
                }
                Some(Concatenation {
                    reference: u16::from(value[0]),
                    sixteen_bit: false,
                    total: value[1],
                    sequence: value[2],
                })
            }
            0x08 => {
                if length != 4 {
                    return Err(invalid());
                }
                Some(Concatenation {
                    reference: u16::from_be_bytes([value[0], value[1]]),
                    sixteen_bit: true,
                    total: value[2],
                    sequence: value[3],
                })
            }
            // Decoding these IEs with the default alphabet would silently
            // corrupt text. Support is deliberately closed until the 23.038
            // national locking/single-shift tables are implemented.
            0x24 | 0x25 => return Err(ErrorKind::UdhUnsupportedLanguage.into()),
            _ => None,
        };
        result.elements.push(InformationElement {
            identifier,
            data: value,
        });
        if let Some(c) = concatenation {
            if result.concatenation.is_some() {
                return Err(ErrorKind::UdhDuplicateConcat.into());
            }
            if c.total < 2 || c.sequence < 1 || c.sequence > c.total {
                return Err(invalid());
            }
            result.concatenation = Some(c);
        }
    }
    Ok((result, header_bytes))
}

/// Encodes a header, checking it the way the decoder would.
pub(crate) fn encode_user_data_header(header: &UserDataHeader) -> Result<Vec<u8>, Error> {
    let malformed = || Error::from(ErrorKind::UdhMalformed);
    if header.elements.is_empty() {
        return Err(malformed());
    }
    let mut encoded = vec![0u8];
    let mut parsed_concat: Option<Concatenation> = None;
    for element in &header.elements {
        if element.data.len() > 255 {
            return Err(malformed());
        }
        if element.identifier == 0x24 || element.identifier == 0x25 {
            return Err(ErrorKind::UdhUnsupportedLanguage.into());
        }
        encoded.extend_from_slice(&[element.identifier, element.data.len() as u8]);
        encoded.extend_from_slice(&element.data);
        if encoded.len() - 1 > 255 {
            return Err(malformed());
        }
        if element.identifier == 0x00 || element.identifier == 0x08 {
            if parsed_concat.is_some() {
                return Err(ErrorKind::UdhDuplicateConcat.into());
            }
            let mut single = vec![
                (2 + element.data.len()) as u8,
                element.identifier,
                element.data.len() as u8,
            ];
            single.extend_from_slice(&element.data);
            parsed_concat = parse_user_data_header(&single)?.0.concatenation;
        }
    }
    encoded[0] = (encoded.len() - 1) as u8;
    match (header.concatenation, parsed_concat) {
        (Some(want), Some(got)) if want == got => {}
        (Some(_), _) => {
            return Err(Error::detail(
                ErrorKind::UdhInvalidConcatenation,
                "structured concatenation differs from its IE",
            ));
        }
        (None, Some(_)) => {
            return Err(Error::detail(
                ErrorKind::UdhInvalidConcatenation,
                "structured concatenation is missing",
            ));
        }
        (None, None) => {}
    }
    Ok(encoded)
}

/// A header holding only concatenation information.
pub(crate) fn concatenation_header(
    reference: u16,
    sixteen_bit: bool,
    total: usize,
    sequence: usize,
) -> Result<UserDataHeader, Error> {
    if !(2..=255).contains(&total) || sequence < 1 || sequence > total {
        return Err(ErrorKind::UdhInvalidConcatenation.into());
    }
    let (total, sequence) = (total as u8, sequence as u8);
    let [hi, lo] = reference.to_be_bytes();
    let element = if sixteen_bit {
        InformationElement {
            identifier: 0x08,
            data: vec![hi, lo, total, sequence],
        }
    } else {
        InformationElement {
            identifier: 0x00,
            data: vec![lo, total, sequence],
        }
    };
    Ok(UserDataHeader {
        elements: vec![element],
        concatenation: Some(Concatenation {
            reference,
            sixteen_bit,
            total,
            sequence,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concatenation_header_round_trip() {
        for (reference, sixteen_bit) in [(0x7a, false), (0x7abc, true)] {
            let header = concatenation_header(reference, sixteen_bit, 3, 2).unwrap();
            let encoded = encode_user_data_header(&header).unwrap();
            let (decoded, consumed) = parse_user_data_header(&encoded).unwrap();
            assert_eq!(consumed, encoded.len());
            assert_eq!(decoded, header);
        }
    }

    #[test]
    fn rejects_malformed_and_duplicate_concat() {
        for value in [
            &[][..],
            &[0],
            &[5, 0, 3, 1],
            &[5, 0, 3, 1, 1, 2],
            &[4, 8, 2, 1, 2],
            &[5, 0, 3, 1, 1, 2, 0],
        ] {
            assert!(
                parse_user_data_header(value).is_err(),
                "malformed header accepted: {value:x?}"
            );
        }
        let duplicate = [10, 0, 3, 1, 2, 1, 0, 3, 2, 2, 1];
        assert_eq!(
            parse_user_data_header(&duplicate).unwrap_err(),
            ErrorKind::UdhDuplicateConcat
        );
        assert_eq!(
            concatenation_header(1, false, 1, 1).unwrap_err(),
            ErrorKind::UdhInvalidConcatenation
        );
        for identifier in [0x24, 0x25] {
            assert_eq!(
                parse_user_data_header(&[3, identifier, 1, 1]).unwrap_err(),
                ErrorKind::UdhUnsupportedLanguage
            );
            let header = UserDataHeader {
                elements: vec![InformationElement {
                    identifier,
                    data: vec![1],
                }],
                concatenation: None,
            };
            assert_eq!(
                encode_user_data_header(&header).unwrap_err(),
                ErrorKind::UdhUnsupportedLanguage
            );
        }
    }

    #[test]
    fn structured_concatenation_must_match_its_ie() {
        let mut header = concatenation_header(7, false, 3, 2).unwrap();
        header.concatenation = Some(Concatenation {
            sequence: 3,
            ..header.concatenation.unwrap()
        });
        let err = encode_user_data_header(&header).unwrap_err();
        assert_eq!(
            err.to_string(),
            "SMS concatenation information is invalid: structured concatenation differs from its IE"
        );
        header.concatenation = None;
        assert_eq!(
            encode_user_data_header(&header).unwrap_err(),
            ErrorKind::UdhInvalidConcatenation
        );
    }
}
