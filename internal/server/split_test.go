package server

import (
	"bytes"
	"crypto/tls"
	"crypto/x509"
	"io"
	"net"
	"net/http"
	"testing"

	"github.com/modemist/modemist/internal/certs"
	"github.com/modemist/modemist/internal/hub"
)

// TestHTTPSAndPlainOnOnePort: the certificate page over plain HTTP and the
// same server over HTTPS, on one port.
func TestHTTPSAndPlainOnOnePort(t *testing.T) {
	store, err := certs.Open(t.TempDir(), net.ParseIP("127.0.0.1"))
	if err != nil {
		t.Fatal(err)
	}
	h := &stubHub{mod: &stub{connected: true}, events: make(chan hub.Event, 4)}
	handler := NewWith(h, nil, Options{Certs: store})
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	tlsLn, plainLn := Split(ln)
	plain := &http.Server{Handler: handler}
	secure := &http.Server{Handler: handler}
	go plain.Serve(plainLn)
	go secure.Serve(tls.NewListener(tlsLn, store.TLSConfig()))
	defer plain.Close()
	defer secure.Close()
	addr := ln.Addr().String()

	res, err := http.Get("http://" + addr + "/cert/modemist-root.cer")
	if err != nil {
		t.Fatal(err)
	}
	der, _ := io.ReadAll(res.Body)
	res.Body.Close()
	if !bytes.Equal(der, store.RootDER()) || res.Header.Get("Content-Type") != "application/x-x509-ca-cert" {
		t.Fatalf("certificate over plain HTTP: %d %q", res.StatusCode, res.Header.Get("Content-Type"))
	}
	pool := x509.NewCertPool()
	pool.AddCert(store.Root())
	c := &http.Client{Transport: &http.Transport{TLSClientConfig: &tls.Config{RootCAs: pool}}}
	res, err = c.Get("https://" + addr + "/api/v1/modules")
	if err != nil {
		t.Fatalf("HTTPS with the module's root: %v", err)
	}
	res.Body.Close()
	if res.StatusCode != 200 {
		t.Fatalf("HTTPS: %d", res.StatusCode)
	}
	res, err = http.Get("http://" + addr + "/cert")
	if err != nil || res.StatusCode != 200 {
		t.Fatalf("guide: %v", err)
	}
	res.Body.Close()
	if _, err := (&http.Client{}).Get("https://" + addr + "/"); err == nil {
		t.Fatal("a client without the module's root trusted it")
	}
}
