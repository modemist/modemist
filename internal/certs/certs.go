// Package certs gives the copy of Modemist inside a module its own HTTPS:
// a root certificate made on the module (the user installs it once on the
// iPad and turns on full trust) and a site certificate for the module's
// address, signed by that root and renewed before it runs out. Safari only
// gives a page the microphone on a secure page, so iPad calls need this.
//
// The root may only vouch for the module's own network: its name
// constraints allow the module's /24 and no DNS names at all, so even a
// leaked root key could not impersonate another site.
package certs

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/hex"
	"encoding/pem"
	"errors"
	"fmt"
	"math/big"
	"net"
	"os"
	"path/filepath"
	"sync"
	"time"
)

const (
	rootLife  = 20 * 365 * 24 * time.Hour
	siteLife  = 365 * 24 * time.Hour // Apple: at most 825 days; browsers: 398
	renewLeft = 30 * 24 * time.Hour  // a new site certificate when less is left
	// nowhere: the only DNS name the root may vouch for (none in practice)
	nowhere = "modemist.invalid"
)

// Store is a module's root and site certificate, kept in a directory.
type Store struct {
	dir string
	ip  net.IP

	mu       sync.Mutex
	rootCert *x509.Certificate
	rootKey  *ecdsa.PrivateKey
	site     *tls.Certificate
	siteEnd  time.Time
	now      func() time.Time
}

// Open loads the certificates from dir, making the root (once) and a site
// certificate for ip (when there is none, it is for another address, or it
// runs out within 30 days). The root's key never leaves dir (mode 0600).
func Open(dir string, ip net.IP) (*Store, error) {
	if ip.To4() == nil {
		return nil, errors.New("certs: an IPv4 address is needed")
	}
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return nil, err
	}
	s := &Store{dir: dir, ip: ip.To4(), now: time.Now}
	if err := s.loadRoot(); err != nil {
		return nil, err
	}
	if err := s.ensureSite(); err != nil {
		return nil, err
	}
	return s, nil
}

func (s *Store) path(name string) string { return filepath.Join(s.dir, name) }

// network is the /24 the root may vouch for.
func network(ip net.IP) *net.IPNet {
	return &net.IPNet{IP: ip.To4().Mask(net.CIDRMask(24, 32)), Mask: net.CIDRMask(24, 32)}
}

func (s *Store) loadRoot() error {
	cert, key, err := readPair(s.path("root.pem"), s.path("root.key"))
	if err == nil && cert.IsCA && covers(cert, s.ip) {
		s.rootCert, s.rootKey = cert, key
		return nil
	}
	if err == nil {
		// the module's network changed: a root for the new one
		os.Rename(s.path("root.pem"), s.path("root.old.pem"))
		os.Rename(s.path("root.key"), s.path("root.old.key"))
	}
	key, err = ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return err
	}
	sum := sha256.Sum256(elliptic.MarshalCompressed(elliptic.P256(), key.X, key.Y))
	tmpl := &x509.Certificate{
		SerialNumber:                serial(),
		Subject:                     pkix.Name{CommonName: "Modemist module " + hex.EncodeToString(sum[:4]), Organization: []string{"Modemist"}},
		NotBefore:                   s.now().Add(-time.Hour),
		NotAfter:                    s.now().Add(rootLife),
		IsCA:                        true,
		BasicConstraintsValid:       true,
		MaxPathLenZero:              true,
		KeyUsage:                    x509.KeyUsageCertSign | x509.KeyUsageCRLSign,
		PermittedDNSDomainsCritical: true,
		PermittedDNSDomains:         []string{nowhere},
		PermittedIPRanges:           []*net.IPNet{network(s.ip)},
		PermittedEmailAddresses:     []string{nowhere},
		PermittedURIDomains:         []string{nowhere},
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	if err != nil {
		return err
	}
	cert, err = x509.ParseCertificate(der)
	if err != nil {
		return err
	}
	if err := writePair(s.path("root.pem"), s.path("root.key"), der, key); err != nil {
		return err
	}
	s.rootCert, s.rootKey = cert, key
	os.Remove(s.path("site.pem")) // signed by the old root
	return nil
}

func covers(root *x509.Certificate, ip net.IP) bool {
	for _, n := range root.PermittedIPRanges {
		if n.Contains(ip) {
			return true
		}
	}
	return false
}

// ensureSite makes a new site certificate when needed.
func (s *Store) ensureSite() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.site != nil && s.siteEnd.Sub(s.now()) > renewLeft {
		return nil
	}
	if cert, key, err := readPair(s.path("site.pem"), s.path("site.key")); err == nil &&
		cert.NotAfter.Sub(s.now()) > renewLeft && len(cert.IPAddresses) == 1 && cert.IPAddresses[0].Equal(s.ip) &&
		cert.CheckSignatureFrom(s.rootCert) == nil {
		return s.useSite(cert, key)
	}
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return err
	}
	tmpl := &x509.Certificate{
		SerialNumber: serial(),
		// no subject: the address is in the alternative names only (marked
		// critical then), so nothing reads a name-shaped subject
		NotBefore:   s.now().Add(-time.Hour),
		NotAfter:    s.now().Add(siteLife),
		KeyUsage:    x509.KeyUsageDigitalSignature,
		ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		IPAddresses: []net.IP{s.ip},
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, s.rootCert, &key.PublicKey, s.rootKey)
	if err != nil {
		return err
	}
	cert, err := x509.ParseCertificate(der)
	if err != nil {
		return err
	}
	if err := writePair(s.path("site.pem"), s.path("site.key"), der, key); err != nil {
		return err
	}
	return s.useSite(cert, key)
}

func (s *Store) useSite(cert *x509.Certificate, key *ecdsa.PrivateKey) error {
	s.site = &tls.Certificate{Certificate: [][]byte{cert.Raw}, PrivateKey: key, Leaf: cert}
	s.siteEnd = cert.NotAfter
	return nil
}

// TLSConfig serves the site certificate, renewing it when it runs low.
func (s *Store) TLSConfig() *tls.Config {
	return &tls.Config{
		MinVersion: tls.VersionTLS12,
		GetCertificate: func(*tls.ClientHelloInfo) (*tls.Certificate, error) {
			if err := s.ensureSite(); err != nil {
				return nil, err
			}
			s.mu.Lock()
			defer s.mu.Unlock()
			return s.site, nil
		},
	}
}

// RootPEM is the root certificate the user installs.
func (s *Store) RootPEM() []byte {
	return pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: s.rootCert.Raw})
}

// RootDER is the root certificate in DER.
func (s *Store) RootDER() []byte { return s.rootCert.Raw }

// RootName is the root's name as the iPad shows it.
func (s *Store) RootName() string { return s.rootCert.Subject.CommonName }

// Fingerprint is the root's SHA-256, to compare on the iPad.
func (s *Store) Fingerprint() string {
	sum := sha256.Sum256(s.rootCert.Raw)
	return fmt.Sprintf("% X", sum[:])
}

// Root is the parsed root certificate.
func (s *Store) Root() *x509.Certificate { return s.rootCert }

func serial() *big.Int {
	n, _ := rand.Int(rand.Reader, new(big.Int).Lsh(big.NewInt(1), 120))
	return n.Add(n, big.NewInt(1))
}

func readPair(certPath, keyPath string) (*x509.Certificate, *ecdsa.PrivateKey, error) {
	cb, err := os.ReadFile(certPath)
	if err != nil {
		return nil, nil, err
	}
	kb, err := os.ReadFile(keyPath)
	if err != nil {
		return nil, nil, err
	}
	cblk, _ := pem.Decode(cb)
	kblk, _ := pem.Decode(kb)
	if cblk == nil || kblk == nil {
		return nil, nil, errors.New("certs: unreadable PEM")
	}
	cert, err := x509.ParseCertificate(cblk.Bytes)
	if err != nil {
		return nil, nil, err
	}
	key, err := x509.ParseECPrivateKey(kblk.Bytes)
	if err != nil {
		return nil, nil, err
	}
	return cert, key, nil
}

func writePair(certPath, keyPath string, der []byte, key *ecdsa.PrivateKey) error {
	kb, err := x509.MarshalECPrivateKey(key)
	if err != nil {
		return err
	}
	if err := os.WriteFile(keyPath, pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: kb}), 0o600); err != nil {
		return err
	}
	return os.WriteFile(certPath, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}), 0o644)
}
