//! G.711 μ-law (ITU-T G.711), the PCMU payload.

const BIAS: i32 = 0x84;
const CLIP: i32 = 32635;

/// Turns one 16-bit sample into μ-law.
pub fn ulaw_encode(s: i16) -> u8 {
    let mut v = i32::from(s);
    let mut sign = 0;
    if v < 0 {
        v = -v;
        sign = 0x80;
    }
    v = v.min(CLIP) + BIAS;
    let mut exp = 7;
    let mut mask = 0x4000;
    while v & mask == 0 && exp > 0 {
        exp -= 1;
        mask >>= 1;
    }
    let mant = (v >> (exp + 3)) & 0x0F;
    !((sign | exp << 4 | mant) as u8)
}

/// Turns one μ-law byte into a 16-bit sample.
pub fn ulaw_decode(b: u8) -> i16 {
    let b = !b;
    let exp = i32::from(b >> 4) & 0x07;
    let mant = i32::from(b & 0x0F);
    let v = (((mant << 3) + BIAS) << exp) - BIAS;
    (if b & 0x80 != 0 { -v } else { v }) as i16
}

/// Encodes `samples` into `dst` (cleared first; one byte per sample).
pub fn encode_ulaw(dst: &mut Vec<u8>, samples: &[i16]) {
    dst.clear();
    dst.extend(samples.iter().map(|&s| ulaw_encode(s)));
}

/// Decodes μ-law bytes into `dst` (cleared first).
pub fn decode_ulaw(dst: &mut Vec<i16>, data: &[u8]) {
    dst.clear();
    dst.extend(data.iter().map(|&b| ulaw_decode(b)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_points_and_round_trip() {
        // G.711 reference points
        for (s, b) in [(0i16, 0xFFu8), (-1, 0x7F), (32767, 0x80), (-32768, 0x00)] {
            assert_eq!(ulaw_encode(s), b, "encode {s}");
        }
        for s in [0i16, 100, -100, 1000, -1000, 8000, -8000, 30000, -30000] {
            let back = ulaw_decode(ulaw_encode(s));
            let d = (f64::from(back) - f64::from(s)).abs();
            assert!(d <= f64::from(s).abs() / 16.0 + 16.0, "{s} -> {back}");
        }
        // every code decodes and encodes back to itself (except -0)
        for b in 0..=255u8 {
            let again = ulaw_encode(ulaw_decode(b));
            assert!(again == b || (b == 0x7F && again == 0xFF), "{b:#x} -> {again:#x}");
        }
        let mut enc = Vec::new();
        encode_ulaw(&mut enc, &[0, 8000, -8000]);
        let mut dec = Vec::new();
        decode_ulaw(&mut dec, &enc);
        assert_eq!(dec.len(), 3);
        assert!(dec[1] > 7000 && dec[2] < -7000);
    }
}
