use crate::gsm7::{decode_gsm7, unpack_septets};
use crate::{Address, Alphabet, Error, ErrorKind, Timestamp};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

/// Reads a PDU front to back.
pub(crate) struct Cursor<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Cursor { data, offset: 0 }
    }

    pub(crate) fn byte(&mut self) -> Result<u8, Error> {
        let v = *self.data.get(self.offset).ok_or(ErrorKind::PduTruncated)?;
        self.offset += 1;
        Ok(v)
    }

    pub(crate) fn take(&mut self, count: usize) -> Result<&'a [u8], Error> {
        if count > self.remaining() {
            return Err(ErrorKind::PduTruncated.into());
        }
        let v = &self.data[self.offset..self.offset + count];
        self.offset += count;
        Ok(v)
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.offset
    }
}

fn address_error() -> Error {
    ErrorKind::PduAddress.into()
}

pub(crate) fn decode_service_center(cursor: &mut Cursor) -> Result<Address, Error> {
    let length = cursor.byte()?;
    if length == 0 {
        return Ok(Address::default());
    }
    if !(2..=11).contains(&length) {
        return Err(address_error());
    }
    let value = cursor.take(usize::from(length))?;
    let toa = value[0];
    if toa & 0x80 == 0 || (toa >> 4) & 0x07 == 5 {
        return Err(address_error());
    }
    let digits = decode_semi_octets(&value[1..], None)?;
    Ok(Address {
        value: decorate_address(digits, toa),
        type_of_address: toa,
        alphanumeric: false,
    })
}

pub(crate) fn encode_service_center(value: &str) -> Result<Vec<u8>, Error> {
    if value.is_empty() {
        return Ok(vec![0]);
    }
    let (toa, digits) = normalize_numeric_address(value)?;
    let bcd = encode_semi_octets(digits)?;
    if bcd.len() + 1 > 11 {
        return Err(address_error());
    }
    let mut out = vec![(bcd.len() + 1) as u8, toa];
    out.extend_from_slice(&bcd);
    Ok(out)
}

pub(crate) fn decode_tp_address(cursor: &mut Cursor) -> Result<Address, Error> {
    let length = usize::from(cursor.byte()?);
    let toa = cursor.byte()?;
    if toa & 0x80 == 0 {
        return Err(address_error());
    }
    if (toa >> 4) & 0x07 == 5 {
        let byte_count = length.div_ceil(2);
        if byte_count == 0 || byte_count > 10 {
            return Err(address_error());
        }
        let packed = cursor.take(byte_count)?;
        let septets = unpack_septets(packed, length * 4 / 7, 0)
            .map_err(|e| e.context("decode alphanumeric address"))?;
        let text = match decode_gsm7(&septets) {
            Ok(t) if !t.is_empty() => t,
            _ => return Err(Error::detail(ErrorKind::PduAddress, "alphanumeric value")),
        };
        if text.chars().any(|c| (c as u32) < 0x20 || c == '\x7f') {
            return Err(Error::detail(
                ErrorKind::PduAddress,
                "alphanumeric control character",
            ));
        }
        return Ok(Address {
            value: text,
            type_of_address: toa,
            alphanumeric: true,
        });
    }
    if length == 0 || length > 20 {
        return Err(address_error());
    }
    let packed = cursor.take(length.div_ceil(2))?;
    let digits = decode_semi_octets(packed, Some(length))?;
    Ok(Address {
        value: decorate_address(digits, toa),
        type_of_address: toa,
        alphanumeric: false,
    })
}

pub(crate) fn encode_tp_address(value: &str) -> Result<Vec<u8>, Error> {
    let (toa, digits) = normalize_numeric_address(value)?;
    if digits.len() > 20 {
        return Err(address_error());
    }
    let bcd = encode_semi_octets(digits)?;
    let mut out = vec![digits.len() as u8, toa];
    out.extend_from_slice(&bcd);
    Ok(out)
}

/// Type of address and digits of "+8613800138000" or "10086".
pub(crate) fn normalize_numeric_address(value: &str) -> Result<(u8, &str), Error> {
    if value.is_empty() || value.contains(['\0', '\r', '\n']) {
        return Err(address_error());
    }
    let (toa, digits) = match value.strip_prefix('+') {
        Some(d) => (0x91, d),
        None => (0x81, value),
    };
    if digits.is_empty() || digits.len() > 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(address_error());
    }
    Ok((toa, digits))
}

fn decorate_address(value: String, toa: u8) -> String {
    if !value.is_empty() && (toa >> 4) & 0x07 == 1 {
        format!("+{value}")
    } else {
        value
    }
}

fn encode_semi_octets(value: &str) -> Result<Vec<u8>, Error> {
    if value.is_empty() {
        return Err(address_error());
    }
    value
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let low = address_nibble(pair[0]).ok_or_else(address_error)?;
            let high = match pair.get(1) {
                Some(&c) => address_nibble(c).ok_or_else(address_error)?,
                None => 0x0f,
            };
            Ok(low | high << 4)
        })
        .collect()
}

/// Swapped BCD digits; `digit_count` None means "all, minus a final F filler".
fn decode_semi_octets(value: &[u8], digit_count: Option<usize>) -> Result<String, Error> {
    if value.is_empty() {
        return Err(address_error());
    }
    let digit_count = match digit_count {
        Some(n) if n == 0 || n > value.len() * 2 => return Err(address_error()),
        Some(n) => n,
        None => value.len() * 2 - usize::from(value[value.len() - 1] >> 4 == 0x0f),
    };
    let mut out = String::with_capacity(digit_count);
    for (index, &octet) in value.iter().enumerate() {
        for (position, nibble) in [(0, octet & 0x0f), (1, octet >> 4)] {
            let absolute = index * 2 + position;
            if absolute == digit_count {
                if position != 1 || nibble != 0x0f || digit_count % 2 == 0 {
                    return Err(address_error());
                }
                continue;
            }
            if absolute > digit_count {
                return Err(address_error());
            }
            out.push(char::from(
                nibble_address(nibble).ok_or_else(address_error)?,
            ));
        }
    }
    if out.len() != digit_count {
        return Err(address_error());
    }
    Ok(out)
}

fn address_nibble(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'*' => Some(0x0a),
        b'#' => Some(0x0b),
        b'a'..=b'c' => Some(value - b'a' + 0x0c),
        _ => None,
    }
}

fn nibble_address(value: u8) -> Option<u8> {
    match value {
        0..=9 => Some(b'0' + value),
        0x0a => Some(b'*'),
        0x0b => Some(b'#'),
        0x0c..=0x0e => Some(b'a' + value - 0x0c),
        _ => None,
    }
}

pub(crate) fn decode_timestamp(cursor: &mut Cursor) -> Result<Timestamp, Error> {
    let value = cursor.take(7)?;
    let bad = || Error::from(ErrorKind::PduTimestamp);
    let mut parts = [0u8; 6];
    for (part, &b) in parts.iter_mut().zip(value) {
        *part = swapped_decimal(b).ok_or_else(bad)?;
    }
    let negative = value[6] & 0x08 != 0;
    let quarters = swapped_decimal(value[6] & !0x08)
        .filter(|&q| q <= 96)
        .ok_or_else(bad)?;
    let mut offset = i32::from(quarters) * 15;
    if negative {
        offset = -offset;
    }
    let year = i32::from(parts[0]) + if parts[0] >= 70 { 1900 } else { 2000 };
    let month = Month::try_from(parts[1]).map_err(|_| bad())?;
    let date = Date::from_calendar_date(year, month, parts[2]).map_err(|_| bad())?;
    let time = Time::from_hms(parts[3], parts[4], parts[5]).map_err(|_| bad())?;
    let zone = UtcOffset::from_whole_seconds(offset * 60).map_err(|_| bad())?;
    Ok(Timestamp {
        time: PrimitiveDateTime::new(date, time).assume_offset(zone),
        offset_minutes: offset,
    })
}

/// The inverse of [`decode_timestamp`]: swapped BCD, time zone in quarter
/// hours with the sign in bit 3.
pub(crate) fn encode_timestamp(t: OffsetDateTime) -> [u8; 7] {
    let sw = |n: i32| (((n % 10) << 4) | ((n / 10) % 10)) as u8;
    let mut quarters = t.offset().whole_seconds() / 60 / 15;
    let negative = quarters < 0;
    if negative {
        quarters = -quarters;
    }
    let mut out = [
        sw(t.year() % 100),
        sw(i32::from(u8::from(t.month()))),
        sw(i32::from(t.day())),
        sw(i32::from(t.hour())),
        sw(i32::from(t.minute())),
        sw(i32::from(t.second())),
        sw(quarters),
    ];
    if negative {
        out[6] |= 0x08;
    }
    out
}

fn swapped_decimal(value: u8) -> Option<u8> {
    let (low, high) = (value & 0x0f, value >> 4);
    (low <= 9 && high <= 9).then_some(low * 10 + high)
}

pub(crate) fn alphabet_from_dcs(value: u8) -> Result<Alphabet, Error> {
    match value & 0xf0 {
        0xc0 | 0xd0 => return Ok(Alphabet::Gsm7),
        0xe0 => return Ok(Alphabet::Ucs2),
        0xf0 => {
            return Ok(if value & 0x04 != 0 {
                Alphabet::EightBit
            } else {
                Alphabet::Gsm7
            });
        }
        _ => {}
    }
    if value & 0xc0 != 0 {
        return Err(ErrorKind::PduUnsupportedDcs.into());
    }
    if value & 0x20 != 0 {
        return Err(ErrorKind::PduCompressedData.into());
    }
    match (value >> 2) & 0x03 {
        0 => Ok(Alphabet::Gsm7),
        1 => Ok(Alphabet::EightBit),
        2 => Ok(Alphabet::Ucs2),
        _ => Err(ErrorKind::PduUnsupportedDcs.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gsm7::{encode_gsm7, pack_septets};

    #[test]
    fn numeric_address_round_trip() {
        for value in ["+12345678901", "1234567890"] {
            let encoded = encode_tp_address(value).unwrap();
            let mut cursor = Cursor::new(&encoded);
            let decoded = decode_tp_address(&mut cursor).unwrap();
            assert!(
                decoded.value == value && cursor.remaining() == 0,
                "{decoded:?} {}",
                cursor.remaining()
            );
        }
    }

    #[test]
    fn alphanumeric_address_decode() {
        let packed = pack_septets(&encode_gsm7("INFO").unwrap(), 0).unwrap();
        // Four septets occupy seven useful semi-octets in TP address length.
        let data = [&[7, 0xd0][..], &packed].concat();
        let mut cursor = Cursor::new(&data);
        let decoded = decode_tp_address(&mut cursor).unwrap();
        assert!(
            decoded.value == "INFO"
                && decoded.alphanumeric
                && decoded.type_of_address == 0xd0
                && cursor.remaining() == 0,
            "{decoded:?}"
        );
    }

    #[test]
    fn alphanumeric_address_rejects_control_characters() {
        let packed = pack_septets(&encode_gsm7("A\nB").unwrap(), 0).unwrap();
        let data = [&[6, 0xd0][..], &packed].concat();
        let err = decode_tp_address(&mut Cursor::new(&data)).unwrap_err();
        assert_eq!(err, ErrorKind::PduAddress);
        assert_eq!(
            err.to_string(),
            "SMS PDU address is invalid: alphanumeric control character"
        );
    }

    #[test]
    fn timestamp_decode() {
        // 2024-08-26 12:34:56, GMT+08:00. Decimal digits are semi-octet swapped.
        let data = [0x42, 0x80, 0x62, 0x21, 0x43, 0x65, 0x23];
        let decoded = decode_timestamp(&mut Cursor::new(&data)).unwrap();
        assert_eq!(decoded.offset_minutes, 480);
        assert_eq!(
            crate::types::format_rfc3339(&decoded.time),
            "2024-08-26T12:34:56+08:00"
        );

        let negative = [0x42, 0x80, 0x62, 0x21, 0x43, 0x65, 0x2b];
        let decoded = decode_timestamp(&mut Cursor::new(&negative)).unwrap();
        assert_eq!(decoded.offset_minutes, -480);
        let invalid = [0x42, 0x31, 0x62, 0x21, 0x43, 0x65, 0x23];
        assert_eq!(
            decode_timestamp(&mut Cursor::new(&invalid)).unwrap_err(),
            ErrorKind::PduTimestamp
        );
    }

    #[test]
    fn data_coding_scheme_classification() {
        for (dcs, alphabet) in [
            (0x00, Alphabet::Gsm7),
            (0x04, Alphabet::EightBit),
            (0x08, Alphabet::Ucs2),
            (0xc8, Alphabet::Gsm7),
            (0xd0, Alphabet::Gsm7),
            (0xe8, Alphabet::Ucs2),
            (0xf0, Alphabet::Gsm7),
            (0xf4, Alphabet::EightBit),
        ] {
            assert_eq!(alphabet_from_dcs(dcs), Ok(alphabet), "DCS 0x{dcs:02x}");
        }
        assert_eq!(
            alphabet_from_dcs(0x20).unwrap_err(),
            ErrorKind::PduCompressedData
        );
        assert_eq!(
            alphabet_from_dcs(0x40).unwrap_err(),
            ErrorKind::PduUnsupportedDcs
        );
    }

    #[test]
    fn timestamp_round_trip_and_calendar_checks() {
        let feb29 = [0x42, 0x20, 0x92, 0x00, 0x00, 0x00, 0x00]; // 2024-02-29
        assert!(decode_timestamp(&mut Cursor::new(&feb29)).is_ok());
        let feb30 = [0x42, 0x20, 0x03, 0x00, 0x00, 0x00, 0x00];
        assert!(decode_timestamp(&mut Cursor::new(&feb30)).is_err());
        let sec60 = [0x42, 0x20, 0x92, 0x00, 0x00, 0x06, 0x00];
        assert!(decode_timestamp(&mut Cursor::new(&sec60)).is_err());
        let ts = decode_timestamp(&mut Cursor::new(&[
            0x42, 0x80, 0x62, 0x21, 0x43, 0x65, 0x2b,
        ]))
        .unwrap();
        assert_eq!(
            encode_timestamp(ts.time),
            [0x42, 0x80, 0x62, 0x21, 0x43, 0x65, 0x2b]
        );
    }
}
