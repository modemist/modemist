package certs

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"encoding/base64"
	"encoding/xml"
	"errors"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func verify(t *testing.T, s *Store, leaf *x509.Certificate, ip string) error {
	t.Helper()
	pool := x509.NewCertPool()
	pool.AddCert(s.Root())
	_, err := leaf.Verify(x509.VerifyOptions{Roots: pool, DNSName: ip, KeyUsages: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}})
	return err
}

func TestRootAndSite(t *testing.T) {
	dir := t.TempDir()
	ip := net.ParseIP("192.168.225.1")
	s, err := Open(dir, ip)
	if err != nil {
		t.Fatal(err)
	}
	site, _ := s.TLSConfig().GetCertificate(&tls.ClientHelloInfo{})
	if err := verify(t, s, site.Leaf, "192.168.225.1"); err != nil {
		t.Fatalf("site certificate does not verify: %v", err)
	}
	if d := site.Leaf.NotAfter.Sub(site.Leaf.NotBefore); d > 398*24*time.Hour {
		t.Fatalf("site certificate lives %v", d)
	}
	if fi, _ := os.Stat(filepath.Join(dir, "root.key")); fi.Mode().Perm() != 0o600 {
		t.Fatalf("root key mode %v", fi.Mode())
	}

	// opened again: same root, same site certificate
	s2, err := Open(dir, ip)
	if err != nil {
		t.Fatal(err)
	}
	site2, _ := s2.TLSConfig().GetCertificate(&tls.ClientHelloInfo{})
	if s2.Fingerprint() != s.Fingerprint() || site2.Leaf.SerialNumber.Cmp(site.Leaf.SerialNumber) != 0 {
		t.Fatal("certificates were made again")
	}

	// close to running out: renewed, still under the same root
	s2.now = func() time.Time { return time.Now().Add(siteLife - 10*24*time.Hour) }
	site3, _ := s2.TLSConfig().GetCertificate(&tls.ClientHelloInfo{})
	if site3.Leaf.SerialNumber.Cmp(site.Leaf.SerialNumber) == 0 || s2.Fingerprint() != s.Fingerprint() {
		t.Fatal("not renewed, or the root changed")
	}

	// another network: a new root (the old one cannot vouch for it)
	s3, err := Open(dir, net.ParseIP("10.11.12.1"))
	if err != nil {
		t.Fatal(err)
	}
	if s3.Fingerprint() == s.Fingerprint() {
		t.Fatal("same root for another network")
	}
}

// TestRootCannotVouchForOtherSites: a leaked root key still cannot make a
// certificate other systems accept for another site.
func TestRootCannotVouchForOtherSites(t *testing.T) {
	s, err := Open(t.TempDir(), net.ParseIP("192.168.225.1"))
	if err != nil {
		t.Fatal(err)
	}
	key, _ := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	for name, tmpl := range map[string]*x509.Certificate{
		"example.com": {DNSNames: []string{"example.com"}},
		"10.0.0.1":    {IPAddresses: []net.IP{net.ParseIP("10.0.0.1")}},
	} {
		tmpl.SerialNumber = serial()
		tmpl.NotBefore, tmpl.NotAfter = time.Now().Add(-time.Hour), time.Now().Add(time.Hour)
		tmpl.ExtKeyUsage = []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}
		der, err := x509.CreateCertificate(rand.Reader, tmpl, s.rootCert, &key.PublicKey, s.rootKey)
		if err != nil {
			t.Fatal(err)
		}
		leaf, _ := x509.ParseCertificate(der)
		var ce x509.CertificateInvalidError
		if err := verify(t, s, leaf, name); !errors.As(err, &ce) || ce.Reason != x509.CANotAuthorizedForThisName {
			t.Errorf("%s: %v", name, err)
		}
	}
}

func TestMobileconfig(t *testing.T) {
	s, err := Open(t.TempDir(), net.ParseIP("192.168.225.1"))
	if err != nil {
		t.Fatal(err)
	}
	mc := s.Mobileconfig()
	d := xml.NewDecoder(strings.NewReader(string(mc)))
	for {
		if _, err := d.Token(); err == io.EOF {
			break
		} else if err != nil {
			t.Fatalf("not XML: %v", err)
		}
	}
	flat := strings.ReplaceAll(string(mc), "\n", "")
	if !strings.Contains(flat, base64.StdEncoding.EncodeToString(s.RootDER())) || !strings.Contains(string(mc), "com.apple.security.root") {
		t.Fatal("profile does not carry the root")
	}
	if string(s.Mobileconfig()) != string(mc) {
		t.Fatal("profile changes between calls (its UUIDs should be stable)")
	}
	if g := string(s.Guide("https://192.168.225.1:7280/")); !strings.Contains(g, "证书信任设置") || !strings.Contains(g, s.Fingerprint()) {
		t.Fatal("guide page")
	}
}
