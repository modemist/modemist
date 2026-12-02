//go:build darwin || linux

package port_test

import (
	"context"
	"reflect"
	"testing"
	"time"

	"github.com/creack/pty"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/fakemodem"
	"github.com/modemist/modemist/internal/port"
)

// End to end over a real pseudo-terminal: raw mode, reads, writes, close.
func TestTTYWithFakeModem(t *testing.T) {
	master, slave, err := pty.Open()
	if err != nil {
		t.Skip("no pty:", err)
	}
	defer master.Close()
	defer slave.Close()

	p, err := port.OpenTTY(slave.Name())
	if err != nil {
		t.Fatal(err)
	}
	m := fakemodem.New()
	go m.Serve(master)

	s := at.NewSession(p)
	r, err := s.Exec(context.Background(), "AT+CSQ", 2*time.Second)
	if err != nil || !r.OK() || !reflect.DeepEqual(r.Lines, []string{"+CSQ: 24,99"}) {
		t.Fatalf("%+v %v", r, err)
	}
	m.Inject("RING")
	select {
	case u := <-s.URCs():
		if u != "RING" {
			t.Fatalf("urc %q", u)
		}
	case <-time.After(time.Second):
		t.Fatal("no URC over tty")
	}
	done := make(chan struct{})
	go func() { s.Close(); close(done) }()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("Close did not unblock the reader")
	}
}
