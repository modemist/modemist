//! Just enough DER to read back our own certificates (no X.509 library:
//! the program inside a module is kept small) and to write the name
//! constraints rcgen cannot express (URI subtrees).

use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

const SEQUENCE: u8 = 0x30;
const BOOLEAN: u8 = 0x01;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const OID: u8 = 0x06;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;

const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x13]; // 2.5.29.19
const OID_NAME_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x1E]; // 2.5.29.30
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1D, 0x11]; // 2.5.29.17

/// GeneralName tags (context-specific, implicit).
const GN_RFC822: u8 = 0x81;
const GN_DNS: u8 = 0x82;
const GN_URI: u8 = 0x86;
const GN_IP: u8 = 0x87;

/// One DER element after another.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn peek(&self) -> Option<u8> {
        self.0.first().copied()
    }

    /// The next element: tag, content, and the whole element.
    fn next(&mut self) -> Option<(u8, &'a [u8], &'a [u8])> {
        let all = self.0;
        let tag = *all.first()?;
        let first = *all.get(1)?;
        let (len, head) = if first < 0x80 {
            (usize::from(first), 2)
        } else {
            let n = usize::from(first & 0x7F);
            if n == 0 || n > 3 {
                return None;
            }
            let len = all.get(2..2 + n)?.iter().fold(0usize, |l, &b| l << 8 | usize::from(b));
            (len, 2 + n)
        };
        let end = head.checked_add(len)?;
        let whole = all.get(..end)?;
        self.0 = &all[end..];
        Some((tag, &whole[head..], whole))
    }

    /// The next element's content if it has `tag`.
    fn expect(&mut self, tag: u8) -> Option<&'a [u8]> {
        self.next().filter(|(t, ..)| *t == tag).map(|(_, c, _)| c)
    }

    /// The next whole element if it has `tag`.
    fn expect_whole(&mut self, tag: u8) -> Option<&'a [u8]> {
        self.next().filter(|(t, ..)| *t == tag).map(|(.., w)| w)
    }
}

/// What we check of a certificate.
#[derive(Debug, Default)]
pub(crate) struct Cert<'a> {
    /// The signed part, whole.
    pub tbs: &'a [u8],
    pub signature: &'a [u8],
    /// Whole Name elements, compared byte for byte.
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    #[cfg_attr(not(test), allow(dead_code))]
    pub not_before: i64,
    pub not_after: i64,
    /// The subject public key (for P-256 the uncompressed point).
    pub public_key: &'a [u8],
    pub is_ca: bool,
    /// Permitted IPv4 subtrees of the name constraints: address, mask.
    pub permitted_v4: Vec<([u8; 4], [u8; 4])>,
    /// Permitted DNS subtrees of the name constraints.
    pub permitted_dns: Vec<&'a [u8]>,
    /// IP addresses among the subject alternative names.
    pub san_ips: Vec<&'a [u8]>,
    /// DNS names among the subject alternative names.
    pub san_dns: Vec<&'a [u8]>,
}

impl Cert<'_> {
    /// Whether the name constraints permit `ip`.
    pub fn permits(&self, ip: [u8; 4]) -> bool {
        self.permitted_v4.iter().any(|(net, mask)| (0..4).all(|i| ip[i] & mask[i] == net[i] & mask[i]))
    }
}

/// Reads a certificate; `None` if it is not one we can read.
pub(crate) fn parse(der: &[u8]) -> Option<Cert<'_>> {
    let mut top = Reader(der);
    let body = top.expect(SEQUENCE)?;
    if top.peek().is_some() {
        return None;
    }
    let mut c = Reader(body);
    let tbs = c.expect_whole(SEQUENCE)?;
    c.expect(SEQUENCE)?; // signature algorithm
    let signature = bits(c.expect(BIT_STRING)?)?;

    let mut t = Reader(Reader(tbs).expect(SEQUENCE)?);
    if t.peek() == Some(0xA0) {
        t.next()?; // version
    }
    t.expect(INTEGER)?; // serial
    t.expect(SEQUENCE)?; // signature algorithm
    let issuer = t.expect_whole(SEQUENCE)?;
    let mut validity = Reader(t.expect(SEQUENCE)?);
    let (tag, nb, _) = validity.next()?;
    let not_before = parse_time(tag, nb)?;
    let (tag, na, _) = validity.next()?;
    let not_after = parse_time(tag, na)?;
    let subject = t.expect_whole(SEQUENCE)?;
    let mut spki = Reader(t.expect(SEQUENCE)?);
    spki.expect(SEQUENCE)?; // algorithm
    let public_key = bits(spki.expect(BIT_STRING)?)?;

    let mut cert =
        Cert { tbs, signature, issuer, subject, not_before, not_after, public_key, ..Cert::default() };
    while let Some((tag, content, _)) = t.next() {
        if tag == 0xA3 {
            let mut exts = Reader(Reader(content).expect(SEQUENCE)?);
            while let Some(ext) = exts.expect(SEQUENCE) {
                extension(&mut cert, ext)?;
            }
        }
    }
    Some(cert)
}

fn extension<'a>(cert: &mut Cert<'a>, ext: &'a [u8]) -> Option<()> {
    let mut r = Reader(ext);
    let oid = r.expect(OID)?;
    if r.peek() == Some(BOOLEAN) {
        r.next()?; // critical
    }
    let value = r.expect(OCTET_STRING)?;
    if oid == OID_BASIC_CONSTRAINTS {
        let mut bc = Reader(Reader(value).expect(SEQUENCE)?);
        cert.is_ca = bc.peek() == Some(BOOLEAN) && bc.expect(BOOLEAN)?.first().is_some_and(|&b| b != 0);
    } else if oid == OID_NAME_CONSTRAINTS {
        let mut nc = Reader(Reader(value).expect(SEQUENCE)?);
        while let Some((tag, trees, _)) = nc.next() {
            if tag != 0xA0 {
                continue; // excluded subtrees: we make none
            }
            let mut trees = Reader(trees);
            while let Some(tree) = trees.expect(SEQUENCE) {
                match Reader(tree).next() {
                    Some((GN_IP, &[a, b, c, d, m0, m1, m2, m3], _)) => cert.permitted_v4.push(([a, b, c, d], [m0, m1, m2, m3])),
                    Some((GN_DNS, name, _)) => cert.permitted_dns.push(name),
                    _ => {}
                }
            }
        }
    } else if oid == OID_SUBJECT_ALT_NAME {
        let mut names = Reader(Reader(value).expect(SEQUENCE)?);
        while let Some((tag, name, _)) = names.next() {
            if tag == GN_IP {
                cert.san_ips.push(name);
            } else if tag == GN_DNS {
                cert.san_dns.push(name);
            }
        }
    }
    Some(())
}

/// A BIT STRING's bytes (whole bytes only).
fn bits(b: &[u8]) -> Option<&[u8]> {
    match b.split_first() {
        Some((0, rest)) => Some(rest),
        _ => None,
    }
}

/// UTCTime or GeneralizedTime, `…Z` with seconds, as Unix seconds.
fn parse_time(tag: u8, b: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(b).ok()?;
    let (year, rest) = match tag {
        UTC_TIME => {
            let yy: i32 = s.get(..2)?.parse().ok()?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, &s[2..])
        }
        GENERALIZED_TIME => (s.get(..4)?.parse().ok()?, &s[4..]),
        _ => return None,
    };
    if rest.len() != 11 || !rest.ends_with('Z') || !rest[..10].bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n = |i: usize| rest[i..i + 2].parse::<u8>().ok();
    let date = Date::from_calendar_date(year, Month::try_from(n(0)?).ok()?, n(2)?).ok()?;
    let time = Time::from_hms(n(4)?, n(6)?, n(8)?).ok()?;
    Some(PrimitiveDateTime::new(date, time).assume_utc().unix_timestamp())
}

/// Unix seconds as a date (for messages and rcgen).
pub(crate) fn date(unix: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(unix).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// One DER element.
fn element(tag: u8, content: &[u8]) -> Vec<u8> {
    let n = content.len();
    let mut out = Vec::with_capacity(n + 4);
    out.push(tag);
    match n {
        0..0x80 => out.push(n as u8),
        0x80..0x100 => out.extend([0x81, n as u8]),
        _ => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend_from_slice(content);
    out
}

/// The NameConstraints value: permitted subtrees `dns`, `email` and `uri`
/// (the same name, which exists nowhere) and the IPv4 network.
pub(crate) fn name_constraints(nowhere: &str, net: [u8; 4], mask: [u8; 4]) -> Vec<u8> {
    let ip = [net, mask].concat();
    let mut trees = Vec::new();
    for (tag, base) in [(GN_DNS, nowhere.as_bytes()), (GN_IP, &ip[..]), (GN_RFC822, nowhere.as_bytes()), (GN_URI, nowhere.as_bytes())] {
        trees.extend(element(SEQUENCE, &element(tag, base)));
    }
    element(SEQUENCE, &element(0xA0, &trees))
}

/// Name constraints for a root that vouches for one domain (and names
/// under it) only: DNS = `domain`; IPv4 and IPv6 = the unspecified address
/// alone (no real address); e-mail and URI = `nowhere`.
pub(crate) fn name_constraints_domain(domain: &str, nowhere: &str) -> Vec<u8> {
    let v4 = [[0u8; 4], [255u8; 4]].concat();
    let v6 = [[0u8; 16], [255u8; 16]].concat();
    let mut trees = Vec::new();
    for (tag, base) in [
        (GN_DNS, domain.as_bytes()),
        (GN_IP, &v4[..]),
        (GN_IP, &v6[..]),
        (GN_RFC822, nowhere.as_bytes()),
        (GN_URI, nowhere.as_bytes()),
    ] {
        trees.extend(element(SEQUENCE, &element(tag, base)));
    }
    element(SEQUENCE, &element(0xA0, &trees))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(parse_time(UTC_TIME, b"700101000000Z"), Some(0));
        assert_eq!(parse_time(UTC_TIME, b"491231235959Z"), Some(2524607999));
        assert_eq!(parse_time(GENERALIZED_TIME, b"20500101000000Z"), Some(2524608000));
        assert_eq!(parse_time(UTC_TIME, b"700101000000+0100"), None);
        assert_eq!(parse_time(UTC_TIME, b"701301000000Z"), None);
    }

    #[test]
    fn name_constraints_read_back() {
        let nc = name_constraints("x.invalid", [10, 1, 2, 0], [255, 255, 255, 0]);
        // wrapped as an extension in a minimal "certificate" body is overkill;
        // read the value the way extension() does
        let mut cert = Cert::default();
        let mut ext = element(OID, OID_NAME_CONSTRAINTS);
        ext.extend(element(BOOLEAN, &[0xFF]));
        ext.extend(element(OCTET_STRING, &nc));
        extension(&mut cert, &ext).unwrap();
        assert_eq!(cert.permitted_v4, vec![([10, 1, 2, 0], [255, 255, 255, 0])]);
        assert!(cert.permits([10, 1, 2, 77]) && !cert.permits([10, 1, 3, 1]));
        let long = element(OCTET_STRING, &[0u8; 300]);
        let (tag, content, whole) = Reader(&long).next().unwrap();
        assert_eq!((tag, content.len(), whole.len()), (OCTET_STRING, 300, 304));
        assert!(Reader(&long[..100]).next().is_none(), "short input");
    }
}
