//! A module's own HTTPS (a port of the Go `certs` package): a root
//! certificate made on the module (the user installs it once on the iPad
//! and turns on full trust) and a site certificate for the module's
//! address, signed by that root and renewed before it runs out. Safari only
//! gives a page the microphone on a secure page, so iPad calls need this.
//!
//! The root may only vouch for the module's own network: its name
//! constraints allow the module's /24 and, for DNS, e-mail and URI names,
//! only `modemist.invalid`, so even a leaked root key could not impersonate
//! another site.
//!
//! Files in the directory: `root.pem`, `root.key`, `site.pem`, `site.key`
//! (keys PKCS#8 PEM, mode 0600); a root replaced because the network
//! changed is kept as `root.old.pem` / `root.old.key`.

#![forbid(unsafe_code)]

mod der;
mod profile;

use std::fmt;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use rcgen::{
    BasicConstraints, CertificateParams, CustomExtension, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType, SerialNumber,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

const DAY: i64 = 24 * 3600;
const ROOT_LIFE: i64 = 20 * 365 * DAY;
/// Apple: at most 825 days; browsers: 398.
const SITE_LIFE: i64 = 365 * DAY;
/// A new site certificate when less is left.
const RENEW_LEFT: i64 = 30 * DAY;
/// The only DNS (and e-mail, URI) name the root may vouch for: none in practice.
const NOWHERE: &str = "modemist.invalid";
const MASK24: [u8; 4] = [255, 255, 255, 0];

/// Where the HTTP server offers the files (API §5.4), with their types.
pub const GUIDE_PATH: &str = "/cert";
pub const CER_PATH: &str = "/cert/modemist-root.cer";
pub const CER_TYPE: &str = "application/x-x509-ca-cert";
pub const MOBILECONFIG_PATH: &str = "/cert/modemist.mobileconfig";
pub const MOBILECONFIG_APP_PATH: &str = "/cert/modemist-app.mobileconfig";
pub const MOBILECONFIG_TYPE: &str = "application/x-apple-aspen-config";

/// What can go wrong.
#[derive(Debug)]
pub enum Error {
    /// The listening address is not IPv4.
    NotIpv4(IpAddr),
    Io(io::Error),
    /// Making or signing a certificate failed.
    Cert(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotIpv4(ip) => write!(f, "certs: an IPv4 address is needed, not {ip}"),
            Error::Io(e) => write!(f, "certs: {e}"),
            Error::Cert(why) => write!(f, "certs: {why}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

impl From<rcgen::Error> for Error {
    fn from(e: rcgen::Error) -> Error {
        Error::Cert(e.to_string())
    }
}

/// A module's root and site certificate, kept in a directory. Cheap to
/// clone (shared).
#[derive(Clone)]
pub struct Store {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    scope: Scope,
    root: Root,
    site: Mutex<Option<Site>>,
    /// Seconds added to the clock (tests).
    skew: AtomicI64,
}

/// What the certificates are for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Scope {
    /// A module's address; the root may vouch for its /24.
    Lan(Ipv4Addr),
    /// One domain (remote access to the app); the root may vouch for that
    /// domain and names under it, and for no IP address.
    Domain(String),
}

impl Scope {
    /// Whether a root with these name constraints is one for this scope.
    fn root_fits(&self, c: &der::Cert<'_>) -> bool {
        match self {
            Scope::Lan(ip) => c.permits(ip.octets()),
            Scope::Domain(d) => c.permitted_dns == [d.as_bytes()] && c.permitted_v4 == [([0; 4], [255; 4])],
        }
    }

    /// Whether a site certificate's alternative names are this scope's.
    fn site_fits(&self, c: &der::Cert<'_>) -> bool {
        match self {
            Scope::Lan(ip) => c.san_ips == [&ip.octets()[..]] && c.san_dns.is_empty(),
            Scope::Domain(d) => c.san_dns == [d.as_bytes()] && c.san_ips.is_empty(),
        }
    }
}

struct Root {
    der: Vec<u8>,
    key: KeyPair,
    subject: Vec<u8>,
    public_key: Vec<u8>,
    name: String,
}

struct Site {
    not_after: i64,
    key: Arc<CertifiedKey>,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("dir", &self.inner.dir)
            .field("scope", &self.inner.scope)
            .field("root", &self.inner.root.name)
            .finish()
    }
}

/// Modules often start with their clock at 1970 or 2000 until the network
/// sets it; certificates made then would be expired or not yet valid. The
/// clock is taken to be at least this (2026-12-01).
const CLOCK_FLOOR: i64 = 1_796_083_200;

fn now_unix() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp().max(CLOCK_FLOOR)
}

impl Store {
    /// Loads the certificates from `dir`, making the root (once, and again
    /// when `ip` is in another /24) and a site certificate for `ip` (when
    /// there is none, it is for another address, or it runs out within 30
    /// days). The root's key never leaves `dir`.
    pub fn open(dir: impl AsRef<Path>, ip: IpAddr) -> Result<Store, Error> {
        let v4 = match ip {
            IpAddr::V4(v4) => v4,
            IpAddr::V6(v6) => v6.to_ipv4_mapped().ok_or(Error::NotIpv4(ip))?,
        };
        Store::open_scope(dir.as_ref(), Scope::Lan(v4))
    }

    /// The same for remote access to the app at `domain` (e.g.
    /// `home.example.com`): a root that may vouch for that domain only (made
    /// again when the domain changes) and a site certificate for it.
    pub fn open_domain(dir: impl AsRef<Path>, domain: &str) -> Result<Store, Error> {
        let d = domain.trim().trim_end_matches('.').to_ascii_lowercase();
        if !valid_domain(&d) {
            return Err(Error::Cert(format!("not a domain name: {domain:?}")));
        }
        Store::open_scope(dir.as_ref(), Scope::Domain(d))
    }

    fn open_scope(dir: &Path, scope: Scope) -> Result<Store, Error> {
        let dir = dir.to_path_buf();
        make_dir(&dir)?;
        let now = now_unix();
        let (root, loaded) = match Root::load(&dir, &scope, now) {
            Loaded::Ok(r) => (r, true),
            Loaded::Elsewhere => {
                // the module's network (or the domain) changed: a new root
                retire_root(&dir);
                (Root::create(&dir, &scope, now)?, false)
            }
            Loaded::Missing => (Root::create(&dir, &scope, now)?, false),
        };
        let store = Store::with(dir.clone(), scope.clone(), root);
        match store.site() {
            Ok(_) => Ok(store),
            Err(_) if loaded => {
                // a root we cannot sign under after all: start over
                retire_root(&dir);
                let store = Store::with(dir.clone(), scope.clone(), Root::create(&dir, &scope, now)?);
                store.site()?;
                Ok(store)
            }
            Err(e) => Err(e),
        }
    }

    fn with(dir: PathBuf, scope: Scope, root: Root) -> Store {
        Store { inner: Arc::new(Inner { dir, scope, root, site: Mutex::new(None), skew: AtomicI64::new(0) }) }
    }

    fn now(&self) -> i64 {
        now_unix() + self.inner.skew.load(Ordering::Relaxed)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.inner.dir.join(name)
    }

    /// TLS for the HTTP server: serves the site certificate, renewing it
    /// when it runs low. TLS 1.2 and 1.3, ring. Set ALPN as needed.
    pub fn server_config(&self) -> Result<rustls::ServerConfig, Error> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Ok(rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Cert(e.to_string()))?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Resolver(self.clone()))))
    }

    /// The current site certificate with its key, made or renewed as needed
    /// (what [`Store::server_config`] serves).
    pub fn certified_key(&self) -> Result<Arc<CertifiedKey>, Error> {
        self.site()
    }

    fn site(&self) -> Result<Arc<CertifiedKey>, Error> {
        let now = self.now();
        let mut site = self.inner.site.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = site.as_ref()
            && s.not_after - now > RENEW_LEFT
        {
            return Ok(s.key.clone());
        }
        let s = match self.load_site(now) {
            Some(s) => s,
            None => self.make_site(now)?,
        };
        let key = s.key.clone();
        *site = Some(s);
        Ok(key)
    }

    /// The site certificate on disk, if it is still good for a while, for
    /// this address and from this root.
    fn load_site(&self, now: i64) -> Option<Site> {
        let der = std::fs::read(self.path("site.pem")).ok().and_then(|b| CertificateDer::from_pem_slice(&b).ok())?;
        let key = std::fs::read(self.path("site.key")).ok().and_then(|b| PrivatePkcs8KeyDer::from_pem_slice(&b).ok())?;
        let pair = KeyPair::try_from(key.secret_pkcs8_der()).ok()?;
        let c = der::parse(&der)?;
        let ok = c.not_after - now > RENEW_LEFT
            && self.inner.scope.site_fits(&c)
            && c.public_key == pair.public_key_raw()
            && self.inner.root.signed(&c);
        if !ok {
            return None;
        }
        let not_after = c.not_after;
        let key = certified(der.to_vec(), pair.serialize_der()).ok()?;
        Some(Site { not_after, key })
    }

    fn make_site(&self, now: i64) -> Result<Site, Error> {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let mut p = CertificateParams::default();
        // no subject: the address is in the alternative names only (marked
        // critical then), so nothing reads a name-shaped subject
        p.distinguished_name = DistinguishedName::new();
        p.not_before = der::date(now - 3600);
        p.not_after = der::date(now + SITE_LIFE);
        p.serial_number = Some(serial()?);
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.subject_alt_names = match &self.inner.scope {
            Scope::Lan(ip) => vec![SanType::IpAddress(IpAddr::V4(*ip))],
            Scope::Domain(d) => vec![SanType::DnsName(d.as_str().try_into()?)],
        };
        p.use_authority_key_identifier_extension = true;
        let root = &self.inner.root;
        let issuer = Issuer::new(root_params(&root.name), &root.key);
        let der = p.signed_by(&key, &issuer)?.der().to_vec();
        let c = der::parse(&der).ok_or_else(|| Error::Cert("cannot read the new site certificate".into()))?;
        if !root.signed(&c) {
            return Err(Error::Cert("the new site certificate does not chain to the root".into()));
        }
        let not_after = c.not_after;
        write_pem(&self.path("site.key"), "PRIVATE KEY", key.serialized_der(), true)?;
        write_pem(&self.path("site.pem"), "CERTIFICATE", &der, false)?;
        Ok(Site { key: certified(der, key.serialize_der())?, not_after })
    }

    /// The root certificate the user installs, PEM.
    pub fn root_pem(&self) -> String {
        pem("CERTIFICATE", &self.inner.root.der)
    }

    /// The root certificate in DER (the `.cer` file).
    pub fn root_der(&self) -> &[u8] {
        &self.inner.root.der
    }

    /// The root's name as the iPad shows it.
    pub fn root_name(&self) -> &str {
        &self.inner.root.name
    }

    /// The root's SHA-256, to compare on the iPad: `AB CD …`.
    pub fn fingerprint(&self) -> String {
        let sum = sha256(&self.inner.root.der);
        sum.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
    }

    /// The address the site certificate is for (unspecified for a domain).
    pub fn ip(&self) -> Ipv4Addr {
        match &self.inner.scope {
            Scope::Lan(ip) => *ip,
            Scope::Domain(_) => Ipv4Addr::UNSPECIFIED,
        }
    }

    /// The domain the certificates are for (remote access), if any.
    pub fn domain(&self) -> Option<&str> {
        match &self.inner.scope {
            Scope::Lan(_) => None,
            Scope::Domain(d) => Some(d),
        }
    }

    /// What the root may vouch for, e.g. `192.168.225.0/24` or the domain.
    pub fn network(&self) -> String {
        match &self.inner.scope {
            Scope::Lan(ip) => format!("{}/24", Ipv4Addr::from(network(*ip))),
            Scope::Domain(d) => d.clone(),
        }
    }
}

#[derive(Debug)]
struct Resolver(Store);

impl ResolvesServerCert for Resolver {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.0.site().ok()
    }
}

enum Loaded {
    Ok(Root),
    /// Readable, but not a root for this address (or no longer good).
    Elsewhere,
    Missing,
}

impl Root {
    fn load(dir: &Path, scope: &Scope, now: i64) -> Loaded {
        let Some(der) =
            std::fs::read(dir.join("root.pem")).ok().and_then(|b| CertificateDer::from_pem_slice(&b).ok())
        else {
            return Loaded::Missing;
        };
        let Some(pair) = std::fs::read(dir.join("root.key"))
            .ok()
            .and_then(|b| PrivatePkcs8KeyDer::from_pem_slice(&b).ok())
            .and_then(|k| KeyPair::try_from(k.secret_pkcs8_der()).ok())
        else {
            return Loaded::Missing;
        };
        let Some(c) = der::parse(&der) else { return Loaded::Missing };
        if !c.is_ca || c.public_key != pair.public_key_raw() || c.not_after <= now || !scope.root_fits(&c) {
            return Loaded::Elsewhere;
        }
        let (subject, public_key) = (c.subject.to_vec(), c.public_key.to_vec());
        let name = root_name(&pair, scope);
        Loaded::Ok(Root { der: der.to_vec(), key: pair, subject, public_key, name })
    }

    fn create(dir: &Path, scope: &Scope, now: i64) -> Result<Root, Error> {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let name = root_name(&key, scope);
        let mut p = root_params(&name);
        p.serial_number = Some(serial()?);
        p.not_before = der::date(now - 3600);
        p.not_after = der::date(now + ROOT_LIFE);
        p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        let content = match scope {
            Scope::Lan(ip) => der::name_constraints(NOWHERE, network(*ip), MASK24),
            Scope::Domain(d) => der::name_constraints_domain(d, NOWHERE),
        };
        let mut nc = CustomExtension::from_oid_content(&[2, 5, 29, 30], content);
        nc.set_criticality(true);
        p.custom_extensions = vec![nc];
        let der = p.self_signed(&key)?.der().to_vec();
        let c = der::parse(&der).ok_or_else(|| Error::Cert("cannot read the new root".into()))?;
        let (subject, public_key) = (c.subject.to_vec(), c.public_key.to_vec());
        write_pem(&dir.join("root.key"), "PRIVATE KEY", key.serialized_der(), true)?;
        write_pem(&dir.join("root.pem"), "CERTIFICATE", &der, false)?;
        let _ = std::fs::remove_file(dir.join("site.pem")); // signed by the old root
        Ok(Root { der, key, subject, public_key, name })
    }

    /// Whether `c` was issued and signed by this root.
    fn signed(&self, c: &der::Cert<'_>) -> bool {
        c.issuer == self.subject.as_slice()
            && ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, &self.public_key)
                .verify(c.tbs, c.signature)
                .is_ok()
    }
}

/// What the root's certificate and every site certificate's issuer share:
/// the name, the key identifier method, the key usages.
fn root_params(name: &str) -> CertificateParams {
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "Modemist");
    dn.push(DnType::CommonName, name);
    p.distinguished_name = dn;
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p
}

/// "Modemist module 1a2b3c4d" (or "Modemist remote …" for a domain): from
/// the key, so the same root keeps it.
fn root_name(key: &KeyPair, scope: &Scope) -> String {
    let point = key.public_key_raw(); // 04 || X || Y
    let mut compressed = Vec::with_capacity(33);
    compressed.push(if point.last().is_some_and(|y| y & 1 == 1) { 3 } else { 2 });
    compressed.extend_from_slice(point.get(1..33).unwrap_or_default());
    let sum = sha256(&compressed);
    let kind = if matches!(scope, Scope::Domain(_)) { "remote" } else { "module" };
    format!("Modemist {kind} {}", hex(&sum[..4]))
}

/// A DNS name with at least two labels: letters, digits and hyphens.
fn valid_domain(d: &str) -> bool {
    d.len() <= 253
        && d.contains('.')
        && d.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && !d.rsplit('.').next().unwrap_or("").bytes().all(|b| b.is_ascii_digit())
}

/// `n` random bytes from the system (e.g. for keys handed to people).
pub fn random_bytes(n: usize) -> Result<Vec<u8>, Error> {
    let mut b = vec![0u8; n];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b)
        .map_err(|_| Error::Cert("no random numbers".into()))?;
    Ok(b)
}

fn retire_root(dir: &Path) {
    let _ = std::fs::rename(dir.join("root.pem"), dir.join("root.old.pem"));
    let _ = std::fs::rename(dir.join("root.key"), dir.join("root.old.key"));
}

/// The /24 of `ip`.
fn network(ip: Ipv4Addr) -> [u8; 4] {
    let [a, b, c, _] = ip.octets();
    [a, b, c, 0]
}

fn certified(cert: Vec<u8>, pkcs8: Vec<u8>) -> Result<Arc<CertifiedKey>, Error> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8));
    let signing = rustls::crypto::ring::sign::any_ecdsa_type(&key).map_err(|e| Error::Cert(e.to_string()))?;
    Ok(Arc::new(CertifiedKey::new(vec![CertificateDer::from(cert)], signing)))
}

fn serial() -> Result<SerialNumber, Error> {
    let mut b = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b)
        .map_err(|_| Error::Cert("no random numbers".into()))?;
    b[0] = (b[0] & 0x7F) | 0x01; // positive, never zero
    Ok(SerialNumber::from_slice(&b))
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Standard base64 with padding.
pub(crate) fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= c.len() { char::from(T[(n >> (18 - 6 * i) & 63) as usize]) } else { '=' });
        }
    }
    out
}

/// `b64` in lines of 64.
pub(crate) fn wrap64(b64: &str) -> String {
    let lines: Vec<&str> = b64.as_bytes().chunks(64).map(|l| std::str::from_utf8(l).unwrap_or_default()).collect();
    lines.join("\n")
}

fn pem(label: &str, der: &[u8]) -> String {
    format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", wrap64(&base64(der)))
}

fn make_dir(dir: &Path) -> io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

/// Writes through a temporary file and a rename, so a power cut leaves the
/// old file or the new one; keys are mode 0600.
fn write_pem(path: &Path, label: &str, der: &[u8], secret: bool) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, if secret { 0o600 } else { 0o644 });
    let mut f = o.open(&tmp)?;
    f.write_all(pem(label, der).as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests;
