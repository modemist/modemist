use crate::fields::Cursor;
use crate::gsm7::{decode_gsm7, encode_gsm7, pack_septets, unpack_septets};
use crate::udh::{encode_user_data_header, parse_user_data_header};
use crate::{Alphabet, Error, ErrorKind, UserDataHeader};

/// Decoded TP-UD.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DecodedUserData {
    pub(crate) text: String,
    pub(crate) binary: Vec<u8>,
    pub(crate) header: Option<UserDataHeader>,
}

pub(crate) fn decode_user_data(
    cursor: &mut Cursor,
    alphabet: Alphabet,
    udhi: bool,
    length: u8,
) -> Result<DecodedUserData, Error> {
    let mut result = DecodedUserData::default();
    match alphabet {
        Alphabet::Gsm7 => {
            let septet_count = usize::from(length);
            if septet_count > 160 {
                return Err(ErrorKind::PduUserDataLength.into());
            }
            let packed = cursor.take((septet_count * 7).div_ceil(8))?;
            let (mut bit_offset, mut message_septets) = (0, septet_count);
            if udhi {
                let (header, header_bytes) = parse_user_data_header(packed)?;
                let header_septets = (header_bytes * 8).div_ceil(7);
                if header_septets > septet_count {
                    return Err(ErrorKind::PduUserDataLength.into());
                }
                bit_offset = header_septets * 7;
                message_septets -= header_septets;
                // Fill bits are ignored: some networks and modules leave them set.
                result.header = Some(header);
            }
            let septets = unpack_septets(packed, message_septets, bit_offset)?;
            result.text = decode_gsm7(&septets)?;
        }
        Alphabet::EightBit | Alphabet::Ucs2 => {
            let octet_count = usize::from(length);
            if octet_count > 140 {
                return Err(ErrorKind::PduUserDataLength.into());
            }
            let mut value = cursor.take(octet_count)?;
            if udhi {
                let (header, header_bytes) = parse_user_data_header(value)?;
                result.header = Some(header);
                value = &value[header_bytes..];
            }
            if alphabet == Alphabet::EightBit {
                result.binary = value.to_vec();
            } else {
                result.text = decode_ucs2(value);
            }
        }
    }
    Ok(result)
}

/// TP-UDL and TP-UD for text, with an optional header.
pub(crate) fn encode_text_user_data(
    text: &str,
    alphabet: Alphabet,
    header: Option<&UserDataHeader>,
) -> Result<(u8, Vec<u8>), Error> {
    let header_bytes = match header {
        Some(h) => encode_user_data_header(h)?,
        None => Vec::new(),
    };
    match alphabet {
        Alphabet::Gsm7 => {
            let septets = encode_gsm7(text)?;
            let header_septets = (header_bytes.len() * 8).div_ceil(7);
            let udl = header_septets + septets.len();
            if udl > 160 {
                return Err(ErrorKind::PduUserDataTooLong.into());
            }
            let mut packed = pack_septets(&septets, header_septets * 7)?;
            let n = header_bytes.len().min(packed.len());
            packed[..n].copy_from_slice(&header_bytes[..n]);
            if packed.len() > 140 {
                return Err(ErrorKind::PduUserDataTooLong.into());
            }
            Ok((udl as u8, packed))
        }
        Alphabet::Ucs2 => {
            let mut value = header_bytes;
            value.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
            if value.len() > 140 {
                return Err(ErrorKind::PduUserDataTooLong.into());
            }
            Ok((value.len() as u8, value))
        }
        Alphabet::EightBit => Err(ErrorKind::OutboundAlphabet.into()),
    }
}

/// Lenient on purpose: a trailing odd byte is dropped and lone surrogates
/// (an emoji split across concatenated parts) become U+FFFD, so a slightly
/// broken message is still shown instead of being lost.
fn decode_ucs2(value: &[u8]) -> String {
    let units = value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&p| u16::from_be_bytes(p));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

pub(crate) fn validate_encoded_user_data(
    length: u8,
    value: &[u8],
    alphabet: Alphabet,
) -> Result<(), Error> {
    let length = usize::from(length);
    if alphabet == Alphabet::Gsm7 {
        if length > 160 || value.len() != (length * 7).div_ceil(8) {
            return Err(Error::detail(ErrorKind::PduUserDataLength, "GSM7"));
        }
        return Ok(());
    }
    if length > 140 || value.len() != length {
        return Err(Error::detail(
            ErrorKind::PduUserDataLength,
            "octet alphabet",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::udh::concatenation_header;

    #[test]
    fn gsm7_with_concatenation_header_round_trip() {
        let header = concatenation_header(0x7a, false, 2, 1).unwrap();
        let (udl, encoded) =
            encode_text_user_data("header offset {}", Alphabet::Gsm7, Some(&header)).unwrap();
        let mut cursor = Cursor::new(&encoded);
        let decoded = decode_user_data(&mut cursor, Alphabet::Gsm7, true, udl).unwrap();
        assert_eq!(decoded.text, "header offset {}");
        assert_eq!(decoded.header, Some(header));
        assert_eq!(cursor.remaining(), 0);
    }

    #[test]
    fn ucs2_round_trip() {
        let (udl, encoded) = encode_text_user_data("中文🙂", Alphabet::Ucs2, None).unwrap();
        let mut cursor = Cursor::new(&encoded);
        let decoded = decode_user_data(&mut cursor, Alphabet::Ucs2, false, udl).unwrap();
        assert!(
            decoded.text == "中文🙂" && cursor.remaining() == 0,
            "{decoded:?}"
        );
    }

    #[test]
    fn binary_decode() {
        let value = [0x00, 0xff, 0x7a];
        let decoded =
            decode_user_data(&mut Cursor::new(&value), Alphabet::EightBit, false, 3).unwrap();
        assert_eq!(decoded.binary, value);
    }

    #[test]
    fn tolerates_padding_and_invalid_ucs2() {
        // Fill bits set: tolerated.
        let r = decode_user_data(&mut Cursor::new(&[0xc1]), Alphabet::Gsm7, false, 1).unwrap();
        assert_eq!(r.text, "A");
        // Lone surrogate: replaced.
        let r =
            decode_user_data(&mut Cursor::new(&[0xd8, 0x00]), Alphabet::Ucs2, false, 2).unwrap();
        assert_eq!(r.text, "\u{FFFD}");
        // Odd trailing byte: dropped.
        let r = decode_user_data(
            &mut Cursor::new(&[0x4e, 0x2d, 0x41]),
            Alphabet::Ucs2,
            false,
            3,
        )
        .unwrap();
        assert_eq!(r.text, "中");
        let big = [0u8; 141];
        assert_eq!(
            decode_user_data(&mut Cursor::new(&big), Alphabet::EightBit, false, 141).unwrap_err(),
            ErrorKind::PduUserDataLength
        );
    }
}
