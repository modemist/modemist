use super::*;
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::{ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConnection};

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("modemist-certs-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Verifies `leaf` for `name` the way a TLS client trusting only the root
/// would (rustls / webpki, name constraints included).
fn verify(s: &Store, leaf: &[u8], name: &str, at: i64) -> Result<(), rustls::Error> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(s.root_der().to_vec())).unwrap();
    let v = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider()).build().unwrap();
    let name = ServerName::try_from(name.to_string()).unwrap();
    v.verify_server_cert(&CertificateDer::from(leaf.to_vec()), &[], &name, &[], UnixTime::since_unix_epoch(std::time::Duration::from_secs(at as u64)))
        .map(|_| ())
}

fn site_der(s: &Store) -> Vec<u8> {
    s.certified_key().unwrap().cert[0].to_vec()
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn root_and_site() {
    let dir = temp_dir("root-and-site");
    let s = Store::open(&dir, ip("192.168.225.1")).unwrap();
    let site = site_der(&s);
    verify(&s, &site, "192.168.225.1", now_unix()).expect("site certificate does not verify");
    let c = der::parse(&site).unwrap();
    assert!(c.not_after - c.not_before <= 398 * DAY, "site certificate lives {} days", (c.not_after - c.not_before) / DAY);
    assert!(c.subject.len() == 2, "site certificate has a subject");
    assert_eq!(s.network(), "192.168.225.0/24");
    assert!(s.root_name().starts_with("Modemist module ") && s.root_name().len() == 24, "{}", s.root_name());
    assert_eq!(s.fingerprint().len(), 32 * 3 - 1);
    assert!(s.root_pem().starts_with("-----BEGIN CERTIFICATE-----\n"));
    #[cfg(unix)]
    {
        assert_eq!(mode(&dir.join("root.key")), 0o600, "root key mode");
        assert_eq!(mode(&dir.join("site.key")), 0o600, "site key mode");
        assert_eq!(mode(&dir), 0o700, "directory mode");
    }

    // opened again: same root, same site certificate
    let s2 = Store::open(&dir, ip("192.168.225.1")).unwrap();
    assert_eq!(s2.fingerprint(), s.fingerprint());
    assert_eq!(s2.root_name(), s.root_name());
    assert_eq!(site_der(&s2), site, "certificates were made again");

    // close to running out: renewed, still under the same root
    s2.inner.skew.store(SITE_LIFE - 10 * DAY, Ordering::Relaxed);
    let site3 = site_der(&s2);
    assert_ne!(site3, site, "not renewed");
    assert_eq!(s2.fingerprint(), s.fingerprint(), "the root changed");
    verify(&s2, &site3, "192.168.225.1", s2.now()).unwrap();
    // and the renewed one is what the next start finds
    let s4 = Store::open(&dir, ip("192.168.225.1")).unwrap();
    assert_eq!(site_der(&s4), site3);

    // another address in the same /24: same root, new site certificate
    let s5 = Store::open(&dir, ip("192.168.225.7")).unwrap();
    assert_eq!(s5.fingerprint(), s.fingerprint());
    verify(&s5, &site_der(&s5), "192.168.225.7", now_unix()).unwrap();

    // another network: a new root (the old one cannot vouch for it)
    let s3 = Store::open(&dir, ip("10.11.12.1")).unwrap();
    assert_ne!(s3.fingerprint(), s.fingerprint(), "same root for another network");
    assert!(dir.join("root.old.pem").exists() && dir.join("root.old.key").exists());
    verify(&s3, &site_der(&s3), "10.11.12.1", now_unix()).unwrap();
    assert!(Store::open(&dir, ip("::1")).is_err(), "IPv6");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bad_files_are_replaced() {
    let dir = temp_dir("bad-files");
    let s = Store::open(&dir, ip("192.168.225.1")).unwrap();
    // a site certificate from someone else's root
    let other = temp_dir("bad-files-other");
    Store::open(&other, ip("192.168.225.1")).unwrap();
    std::fs::copy(other.join("site.pem"), dir.join("site.pem")).unwrap();
    std::fs::copy(other.join("site.key"), dir.join("site.key")).unwrap();
    let s2 = Store::open(&dir, ip("192.168.225.1")).unwrap();
    assert_eq!(s2.fingerprint(), s.fingerprint());
    let site = site_der(&s2);
    assert_ne!(site, std::fs::read(other.join("site.pem")).unwrap());
    verify(&s2, &site, "192.168.225.1", now_unix()).unwrap();
    // garbage instead of the root: a new one
    std::fs::write(dir.join("root.pem"), "not a certificate").unwrap();
    let s3 = Store::open(&dir, ip("192.168.225.1")).unwrap();
    assert_ne!(s3.fingerprint(), s.fingerprint());
    verify(&s3, &site_der(&s3), "192.168.225.1", now_unix()).unwrap();
    // a root without its key: a new one
    std::fs::remove_file(dir.join("root.key")).unwrap();
    let s4 = Store::open(&dir, ip("192.168.225.1")).unwrap();
    assert_ne!(s4.fingerprint(), s3.fingerprint());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&other);
}

/// A leaked root key still cannot make a certificate others accept for
/// another site.
#[test]
fn root_cannot_vouch_for_other_sites() {
    let dir = temp_dir("vouch");
    let s = Store::open(&dir, ip("192.168.225.1")).unwrap();
    let root = &s.inner.root;
    let issuer = Issuer::new(root_params(&root.name), &root.key);
    let leaf = |san: SanType| {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut p = CertificateParams::default();
        p.distinguished_name = DistinguishedName::new();
        p.not_before = der::date(now_unix() - 3600);
        p.not_after = der::date(now_unix() + 3600);
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.subject_alt_names = vec![san];
        p.signed_by(&key, &issuer).unwrap().der().to_vec()
    };
    // in the network: fine
    let ok = leaf(SanType::IpAddress(ip("192.168.225.77")));
    verify(&s, &ok, "192.168.225.77", now_unix()).expect("a site in the network");
    for (name, san) in [
        ("example.com", SanType::DnsName("example.com".try_into().unwrap())),
        ("10.0.0.1", SanType::IpAddress(ip("10.0.0.1"))),
    ] {
        let err = verify(&s, &leaf(san), name, now_unix()).expect_err(name);
        assert!(format!("{err:?}").contains("NameConstraintViolation"), "{name}: {err:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the HTTP server gets: a TLS handshake against a client that trusts
/// only the root, over TLS 1.3 and 1.2.
#[test]
fn tls_handshake() {
    let dir = temp_dir("tls");
    let s = Store::open(&dir, ip("192.168.225.1")).unwrap();
    let server_cfg = Arc::new(s.server_config().unwrap());
    for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(s.root_der().to_vec())).unwrap();
        let client_cfg = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::IpAddress(Ipv4Addr::new(192, 168, 225, 1).into());
        let mut client = ClientConnection::new(Arc::new(client_cfg), name).unwrap();
        let mut server = ServerConnection::new(server_cfg.clone()).unwrap();
        for _ in 0..10 {
            let mut buf = Vec::new();
            client.write_tls(&mut buf).unwrap();
            server.read_tls(&mut buf.as_slice()).unwrap();
            server.process_new_packets().unwrap();
            buf.clear();
            server.write_tls(&mut buf).unwrap();
            client.read_tls(&mut buf.as_slice()).unwrap();
            client.process_new_packets().unwrap();
            if !client.is_handshaking() && !server.is_handshaking() {
                break;
            }
        }
        assert!(!client.is_handshaking() && !server.is_handshaking(), "{version:?}: handshake did not finish");
        assert_eq!(client.peer_certificates().unwrap()[0].as_ref(), site_der(&s).as_slice());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mobileconfig_and_guide() {
    let dir = temp_dir("profile");
    let s = Store::open(&dir, ip("192.168.225.1")).unwrap();
    let mc = String::from_utf8(s.mobileconfig()).unwrap();
    // balanced tags (a well-formed plist; the real check is plutil on a Mac)
    for tag in ["plist", "dict", "array", "key", "string", "data", "integer"] {
        let open = mc.matches(&format!("<{tag}>")).count() + mc.matches(&format!("<{tag} ")).count();
        assert_eq!(open, mc.matches(&format!("</{tag}>")).count(), "<{tag}> unbalanced");
    }
    let flat = mc.replace('\n', "");
    assert!(flat.contains(&base64(s.root_der())), "profile does not carry the root");
    assert!(mc.contains("com.apple.security.root") && mc.contains(&format!("<string>{}</string>", s.root_name())));
    assert_eq!(s.mobileconfig(), mc.as_bytes(), "profile changes between calls (its UUIDs should be stable)");
    let uuids: Vec<&str> =
        mc.lines().filter_map(|l| l.trim().strip_prefix("<string>")?.strip_suffix("</string>")).filter(|v| v.len() == 36).collect();
    assert_eq!(uuids.len(), 2, "{uuids:?}");
    assert!(uuids.iter().all(|u| u.as_bytes()[14] == b'4' && u.chars().all(|c| c == '-' || c.is_ascii_hexdigit() && !c.is_ascii_lowercase())));

    let g = s.guide("https://192.168.225.1:7280/?a=<b>");
    assert!(g.contains("证书信任设置") && g.contains(&s.fingerprint()) && g.contains("192.168.225.0/24"));
    assert!(g.contains(s.root_name()) && g.contains(r#"href="https://192.168.225.1:7280/?a=&lt;b&gt;""#), "{g}");
    assert!(g.contains("/cert/modemist-app.mobileconfig") && g.contains("/icons/apple-touch-icon.png"));
    assert!(!g.contains("{{"), "unfilled placeholder");

    let app_mc = String::from_utf8(s.mobileconfig_with_app("https://192.168.225.1:7280/", b"PNGDATA")).unwrap();
    for tag in ["plist", "dict", "array", "key", "string", "data", "integer"] {
        let open = app_mc.matches(&format!("<{tag}>")).count() + app_mc.matches(&format!("<{tag} ")).count();
        assert_eq!(open, app_mc.matches(&format!("</{tag}>")).count(), "app profile <{tag}> unbalanced");
    }
    assert!(app_mc.contains("com.apple.security.root") && app_mc.contains("com.apple.webClip.managed"));
    assert!(app_mc.contains("<string>https://192.168.225.1:7280/</string>"));
    assert!(app_mc.replace('\n', "").contains(&base64(b"PNGDATA")));
    assert_eq!(s.mobileconfig_with_app("https://192.168.225.1:7280/", b"PNGDATA"), app_mc.as_bytes());
    // both profiles can be installed side by side: no identifier or UUID in common
    let root_mc = String::from_utf8(s.mobileconfig()).unwrap();
    let vals = |mc: &str, key: &str| -> Vec<String> {
        mc.split(&format!("<key>{key}</key>")).skip(1)
            .map(|t| t.split("<string>").nth(1).unwrap().split("</string>").next().unwrap().to_string()).collect()
    };
    for key in ["PayloadUUID", "PayloadIdentifier"] {
        let (a, b) = (vals(&root_mc, key), vals(&app_mc, key));
        assert!(!a.is_empty() && b.len() == a.len() + 1, "{key}: {a:?} {b:?}");
        assert!(a.iter().all(|x| !b.contains(x)), "{key} shared: {a:?} {b:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn base64_and_pem() {
    for (raw, b64) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE=")] {
        assert_eq!(base64(raw.as_bytes()), b64);
    }
    let der = vec![7u8; 100];
    let p = pem("CERTIFICATE", &der);
    assert!(p.lines().all(|l| l.len() <= 64));
    assert_eq!(CertificateDer::from_pem_slice(p.as_bytes()).unwrap().as_ref(), der.as_slice());
}

/// Remote access: a root for one domain, a site certificate for it; the
/// root vouches for nothing else (no other domain, no IP address); a new
/// domain makes a new root, the same one keeps it.
#[test]
fn domain_scope() {
    let dir = temp_dir("domain");
    let s = Store::open_domain(&dir, "Home.Example.com.").unwrap();
    assert_eq!(s.domain(), Some("home.example.com"));
    assert!(s.root_name().starts_with("Modemist remote "), "{}", s.root_name());
    verify(&s, &site_der(&s), "home.example.com", now_unix()).expect("site certificate does not verify");
    let root = &s.inner.root;
    let issuer = Issuer::new(root_params(&root.name), &root.key);
    let leaf = |san: SanType| {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut p = CertificateParams::default();
        p.distinguished_name = DistinguishedName::new();
        p.not_before = der::date(now_unix() - 3600);
        p.not_after = der::date(now_unix() + 3600);
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.subject_alt_names = vec![san];
        p.signed_by(&key, &issuer).unwrap().der().to_vec()
    };
    for (name, san) in [
        ("example.com", SanType::DnsName("example.com".try_into().unwrap())),
        ("bank.com", SanType::DnsName("bank.com".try_into().unwrap())),
        ("10.0.0.1", SanType::IpAddress(ip("10.0.0.1"))),
        ("2001:db8::1", SanType::IpAddress(ip("2001:db8::1"))),
    ] {
        let err = verify(&s, &leaf(san), name, now_unix()).expect_err(name);
        assert!(format!("{err:?}").contains("NameConstraintViolation"), "{name}: {err:?}");
    }
    let g = s.guide("https://home.example.com:7443/");
    assert!(g.contains("安装远程访问证书") && g.contains("home.example.com") && g.contains("API key"), "{g}");
    let name = s.root_name().to_string();
    drop(s);
    let again = Store::open_domain(&dir, "home.example.com").unwrap();
    assert_eq!(again.root_name(), name, "same domain: same root");
    let other = Store::open_domain(&dir, "other.example.com").unwrap();
    assert_ne!(other.root_name(), name, "another domain: a new root");
    verify(&other, &site_der(&other), "other.example.com", now_unix()).unwrap();
    for bad in ["", "localhost", "1.2.3.4", "a..b", "-a.com", "a b.com"] {
        assert!(Store::open_domain(&dir, bad).is_err(), "{bad:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
