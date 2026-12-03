use crate::{Error, ErrorKind};

/// The GSM 03.38 default alphabet; 0x1B is the escape to the extension table.
const DEFAULT_ALPHABET: [char; 128] = [
    '@', '£', '$', '¥', 'è', 'é', 'ù', 'ì', 'ò', 'Ç', '\n', 'Ø', 'ø', '\r', 'Å', 'å', //
    'Δ', '_', 'Φ', 'Γ', 'Λ', 'Ω', 'Π', 'Ψ', 'Σ', 'Θ', 'Ξ', '\0', 'Æ', 'æ', 'ß', 'É', //
    ' ', '!', '"', '#', '¤', '%', '&', '\'', '(', ')', '*', '+', ',', '-', '.', '/', //
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', ':', ';', '<', '=', '>', '?', //
    '¡', 'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O', //
    'P', 'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'Ä', 'Ö', 'Ñ', 'Ü', '§', //
    '¿', 'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', //
    'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', 'ä', 'ö', 'ñ', 'ü', 'à', //
];

const ESCAPE: u8 = 0x1b;

/// The extension table (after ESC).
const EXTENSION_ALPHABET: [(u8, char); 10] = [
    (0x0a, '\x0c'),
    (0x14, '^'),
    (0x28, '{'),
    (0x29, '}'),
    (0x2f, '\\'),
    (0x3c, '['),
    (0x3d, '~'),
    (0x3e, ']'),
    (0x40, '|'),
    (0x65, '€'),
];

fn default_code(c: char) -> Option<u8> {
    DEFAULT_ALPHABET
        .iter()
        .position(|&d| d == c)
        .filter(|&i| i != usize::from(ESCAPE))
        .map(|i| i as u8)
}

fn extension_code(c: char) -> Option<u8> {
    EXTENSION_ALPHABET
        .iter()
        .find(|(_, d)| *d == c)
        .map(|(v, _)| *v)
}

fn unencodable(c: char) -> Error {
    Error::detail(
        ErrorKind::Gsm7Unencodable,
        format_args!("U+{:04X}", c as u32),
    )
}

/// How many septets a character takes (1, or 2 for the extension table).
pub(crate) fn septets_for(c: char) -> Result<usize, Error> {
    if default_code(c).is_some() {
        Ok(1)
    } else if extension_code(c).is_some() {
        Ok(2)
    } else {
        Err(unencodable(c))
    }
}

/// Converts text into unpacked GSM 7-bit septets. Extension-table
/// characters take two septets (ESC plus the extension value).
pub fn encode_gsm7(text: &str) -> Result<Vec<u8>, Error> {
    let mut septets = Vec::with_capacity(text.len());
    for c in text.chars() {
        if let Some(v) = default_code(c) {
            septets.push(v);
        } else if let Some(v) = extension_code(c) {
            septets.extend_from_slice(&[ESCAPE, v]);
        } else {
            return Err(unencodable(c));
        }
    }
    Ok(septets)
}

/// Converts unpacked GSM 7-bit septets into text.
pub fn decode_gsm7(septets: &[u8]) -> Result<String, Error> {
    let mut out = String::with_capacity(septets.len());
    let mut it = septets.iter().copied();
    while let Some(v) = it.next() {
        if v > 0x7f {
            return Err(Error::detail(
                ErrorKind::Gsm7InvalidSeptet,
                format_args!("0x{v:02x}"),
            ));
        }
        if v != ESCAPE {
            out.push(DEFAULT_ALPHABET[usize::from(v)]);
            continue;
        }
        let Some(e) = it.next() else {
            return Err(ErrorKind::Gsm7InvalidEscape.into());
        };
        match EXTENSION_ALPHABET.iter().find(|(x, _)| *x == e) {
            Some((_, c)) => out.push(*c),
            None => {
                return Err(Error::detail(
                    ErrorKind::Gsm7InvalidEscape,
                    format_args!("0x{e:02x}"),
                ));
            }
        }
    }
    Ok(out)
}

/// Writes septets least-significant bit first, starting at `bit_offset`.
/// The result is just large enough for the bits written.
pub(crate) fn pack_septets(septets: &[u8], bit_offset: usize) -> Result<Vec<u8>, Error> {
    if septets.iter().any(|&v| v > 0x7f) {
        return Err(ErrorKind::Gsm7InvalidSeptet.into());
    }
    let total_bits = bit_offset + septets.len() * 7;
    let mut packed = vec![0u8; total_bits.div_ceil(8)];
    for (index, &value) in septets.iter().enumerate() {
        let start = bit_offset + index * 7;
        for bit in 0..7 {
            if value & (1 << bit) != 0 {
                let position = start + bit;
                packed[position / 8] |= 1 << (position % 8);
            }
        }
    }
    Ok(packed)
}

/// Reads `count` septets starting at `bit_offset`.
pub(crate) fn unpack_septets(
    packed: &[u8],
    count: usize,
    bit_offset: usize,
) -> Result<Vec<u8>, Error> {
    if bit_offset + count * 7 > packed.len() * 8 {
        return Err(ErrorKind::Gsm7PackedTooShort.into());
    }
    let septets = (0..count)
        .map(|index| {
            let start = bit_offset + index * 7;
            (0..7).fold(0u8, |value, bit| {
                let position = start + bit;
                if packed[position / 8] & (1 << (position % 8)) != 0 {
                    value | 1 << bit
                } else {
                    value
                }
            })
        })
        .collect();
    Ok(septets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn known_packing_vector() {
        let septets = encode_gsm7("hellohello").unwrap();
        let packed = pack_septets(&septets, 0).unwrap();
        assert_eq!(hex(&packed), "e8329bfd4697d9ec37");
        let unpacked = unpack_septets(&packed, septets.len(), 0).unwrap();
        assert_eq!(decode_gsm7(&unpacked).unwrap(), "hellohello");
    }

    #[test]
    fn default_and_extension_round_trip() {
        let text = "@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞÆæßÉ {}[]^~\\|€";
        let septets = encode_gsm7(text).unwrap();
        assert_eq!(decode_gsm7(&septets).unwrap(), text);
        let err = encode_gsm7("中文").unwrap_err();
        assert_eq!(err, ErrorKind::Gsm7Unencodable);
        assert_eq!(
            err.to_string(),
            "text contains a rune outside the GSM 7-bit default and extension alphabets: U+4E2D"
        );
        assert_eq!(
            decode_gsm7(&[0x1b]).unwrap_err(),
            ErrorKind::Gsm7InvalidEscape
        );
    }

    #[test]
    fn packing_at_header_offset() {
        let septets = encode_gsm7("offset test").unwrap();
        const BIT_OFFSET: usize = 49;
        let mut packed = pack_septets(&septets, BIT_OFFSET).unwrap();
        for (index, b) in packed.iter_mut().take(BIT_OFFSET / 8).enumerate() {
            *b = index as u8 + 1;
        }
        let unpacked = unpack_septets(&packed, septets.len(), BIT_OFFSET).unwrap();
        assert_eq!(unpacked, septets);
        assert_eq!(
            unpack_septets(&packed[..packed.len() - 1], septets.len(), BIT_OFFSET).unwrap_err(),
            ErrorKind::Gsm7PackedTooShort
        );
    }

    #[test]
    fn nul_is_not_encodable() {
        // 0x1B is the escape, not a character.
        assert_eq!(encode_gsm7("\0").unwrap_err(), ErrorKind::Gsm7Unencodable);
        assert_eq!(
            decode_gsm7(&[0x1b, 0x41]).unwrap_err().to_string(),
            format!("{}: 0x41", ErrorKind::Gsm7InvalidEscape.as_str())
        );
    }
}
