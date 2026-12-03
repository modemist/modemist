package device

import (
	"context"
	"errors"
	"strings"
	"testing"
)

func sent(m interface{ Received() []string }, prefix string) []string {
	var out []string
	for _, c := range m.Received() {
		if strings.HasPrefix(c, prefix) {
			out = append(out, c)
		}
	}
	return out
}

func TestAPNWithQuectelLogin(t *testing.T) {
	m, fo := newTestManager(t)
	waitState(t, m, func(s State) bool { return s.Connected && s.Profile != nil }, "profile chosen")
	ctx := context.Background()

	a, err := m.APN(ctx)
	if err != nil || a.CID != 1 || a.APN != "cmnet" || a.Type != "IPV4V6" || a.Auth != "none" || len(a.Contexts) != 2 {
		t.Fatalf("read: %+v %v", a, err)
	}

	a, err = m.SetAPN(ctx, APNChange{APN: "cmiot", Auth: "pap", Username: "user", Password: "p@ss w0rd"})
	if err != nil || !a.RestartNeeded || a.APN != "cmiot" {
		t.Fatalf("set: %+v %v", a, err)
	}
	if got := sent(fo.modem, "AT+CGDCONT=1,"); len(got) != 1 || got[0] != `AT+CGDCONT=1,"IPV4V6","CMIOT"` {
		t.Fatalf("CGDCONT: %q", got)
	}
	// The RM520N profile sends the login with Quectel's AT+QICSGP.
	if got := fo.modem.Auth(1); got != `1,"user","p@ss w0rd"` {
		t.Fatalf("login: %q (sent %q)", got, sent(fo.modem, "AT+QICSGP"))
	}

	n := len(fo.modem.Received())
	two := 2
	for _, bad := range []APNChange{
		{CID: &two, APN: "cmiot"}, // the IMS context
		{APN: `cm"iot`},           // quote
		{APN: "ims"},              // an IMS APN for data
		{APN: "cmiot", Auth: "pap", Password: `a"b`}, // quote in the password
		{APN: "cmiot", Auth: "pap", Username: "a;b"}, // second command
		{APN: "cmiot", Auth: "kerberos"},             // unknown login
		{APN: "cmiot", Type: "PPP"},                  // unknown type
	} {
		var ae *APNError
		if _, err := m.SetAPN(ctx, bad); !errors.As(err, &ae) {
			t.Errorf("%+v: %v", bad, err)
		}
	}
	for _, c := range fo.modem.Received()[n:] {
		if (strings.HasPrefix(c, "AT+CGDCONT=") || strings.HasPrefix(c, "AT+CGAUTH=") || strings.HasPrefix(c, "AT+QICSGP=")) && !strings.HasSuffix(c, "?") {
			t.Fatalf("a refused change sent %q", c)
		}
	}
}

func TestAPNStandardLogin(t *testing.T) {
	m, fo := newTestManager(t)
	waitState(t, m, func(s State) bool { return s.Connected && s.Identity.IMEI != "" }, "connected")
	m.mu.Lock()
	m.prof = nil // a module without a profile: standard AT+CGAUTH
	m.mu.Unlock()
	ctx := context.Background()

	if _, err := m.SetAPN(ctx, APNChange{APN: "corp.example", Type: "ip", Auth: "chap", Username: "u", Password: "secret"}); err != nil {
		t.Fatal(err)
	}
	if got := sent(fo.modem, "AT+CGAUTH="); len(got) != 1 || got[0] != `AT+CGAUTH=1,2,"U","SECRET"` {
		t.Fatalf("CGAUTH: %q", got)
	}
	a, err := m.APN(ctx)
	if err != nil || a.APN != "corp.example" || a.Type != "IP" || a.Auth != "chap" || a.Username != "u" {
		t.Fatalf("read back: %+v %v", a, err)
	}
	if _, err := m.SetAPN(ctx, APNChange{APN: "corp.example", Auth: "none"}); err != nil {
		t.Fatal(err)
	}
	if got := sent(fo.modem, "AT+CGAUTH=1,0"); len(got) != 1 {
		t.Fatalf("login off: %q", sent(fo.modem, "AT+CGAUTH="))
	}
}

func TestRedact(t *testing.T) {
	if got := redact(`AT+CGAUTH=1,1,"u","hunter2": ERROR`, "hunter2"); strings.Contains(got, "hunter2") {
		t.Fatal(got)
	}
	if got := redact("no secret", ""); got != "no secret" {
		t.Fatal(got)
	}
}
