package at_test

import (
	"context"
	"errors"
	"net"
	"reflect"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/fakemodem"
)

func newPair(t *testing.T) (*at.Session, *fakemodem.Modem) {
	t.Helper()
	a, b := net.Pipe()
	m := fakemodem.New()
	go m.Serve(b)
	s := at.NewSession(a)
	t.Cleanup(func() { s.Close(); b.Close() })
	return s, m
}

func exec(t *testing.T, s *at.Session, cmd string) at.Response {
	t.Helper()
	r, err := s.Exec(context.Background(), cmd, 2*time.Second)
	if err != nil {
		t.Fatalf("%s: %v", cmd, err)
	}
	return r
}

func TestExecWithEcho(t *testing.T) {
	s, _ := newPair(t)
	r := exec(t, s, "ATI")
	if !r.OK() {
		t.Fatalf("final %q", r.Final)
	}
	want := []string{"Quectel", "RM520N-GL", "Revision: RM520NGLAAR01A08M4G"}
	if !reflect.DeepEqual(r.Lines, want) {
		t.Fatalf("lines %q", r.Lines)
	}
}

func TestExecWithoutEcho(t *testing.T) {
	s, _ := newPair(t)
	exec(t, s, "ATE0")
	r := exec(t, s, "AT+CSQ")
	if !r.OK() || !reflect.DeepEqual(r.Lines, []string{"+CSQ: 24,99"}) {
		t.Fatalf("%+v", r)
	}
}

func TestErrors(t *testing.T) {
	s, _ := newPair(t)
	if r := exec(t, s, "AT+NOSUCH"); r.Final != "ERROR" {
		t.Fatalf("final %q", r.Final)
	}
	if r := exec(t, s, "AT+CME"); r.Final != "+CME ERROR: 10" {
		t.Fatalf("final %q", r.Final)
	}
}

func TestTimeout(t *testing.T) {
	s, _ := newPair(t)
	r, err := s.Exec(context.Background(), "AT+TESTSLOW", 300*time.Millisecond)
	if !errors.Is(err, at.ErrTimeout) {
		t.Fatalf("err %v, resp %+v", err, r)
	}
	// The late OK must not confuse the next command.
	time.Sleep(1500 * time.Millisecond)
	if r := exec(t, s, "AT+CSQ"); !r.OK() || len(r.Lines) != 1 {
		t.Fatalf("after timeout: %+v", r)
	}
}

func TestURCWhileIdle(t *testing.T) {
	s, m := newPair(t)
	exec(t, s, "AT")
	m.Inject(`+CMTI: "ME",5`)
	select {
	case u := <-s.URCs():
		if u != `+CMTI: "ME",5` {
			t.Fatalf("urc %q", u)
		}
	case <-time.After(time.Second):
		t.Fatal("no URC")
	}
}

func TestURCDuringCommand(t *testing.T) {
	s, _ := newPair(t)
	r := exec(t, s, "AT+TESTURCMID")
	if !reflect.DeepEqual(r.Lines, []string{"+CSQ: 20,99"}) {
		t.Fatalf("lines %q", r.Lines)
	}
	select {
	case u := <-s.URCs():
		if u != "RING" {
			t.Fatalf("urc %q", u)
		}
	case <-time.After(time.Second):
		t.Fatal("RING not delivered as URC")
	}
}

func TestOwnPrefixIsNotURC(t *testing.T) {
	s, m := newPair(t)
	m.Set("AT+CEREG?", "+CEREG: 2,1,\"6A0B\",\"2A1B3C4\",13", "OK")
	r := exec(t, s, "AT+CEREG?")
	if len(r.Lines) != 1 {
		t.Fatalf("+CEREG response treated as URC: %+v", r)
	}
}

func TestSMSPrompt(t *testing.T) {
	s, _ := newPair(t)
	exec(t, s, "AT+CMGF=1")
	r, err := s.ExecPrompt(context.Background(), `AT+CMGS="10086"`, 2*time.Second,
		func() (string, bool) { return "hello", false })
	if err != nil {
		t.Fatal(err)
	}
	if !r.Prompted || !r.OK() || !reflect.DeepEqual(r.Lines, []string{"+CMGS: 12"}) {
		t.Fatalf("%+v", r)
	}
}

func TestSMSPromptCancelled(t *testing.T) {
	s, _ := newPair(t)
	r := exec(t, s, `AT+CMGS="10086"`) // Exec cancels the prompt with ESC
	if !r.Prompted || !r.OK() || len(r.Lines) != 0 {
		t.Fatalf("%+v", r)
	}
}

func TestClosedPort(t *testing.T) {
	a, b := net.Pipe()
	s := at.NewSession(a)
	b.Close()
	<-s.Done()
	if _, err := s.Exec(context.Background(), "AT", time.Second); err == nil {
		t.Fatal("expected error on closed port")
	}
}

func TestLateFinalDuringNextCommand(t *testing.T) {
	for _, echo := range []bool{true, false} {
		s, _ := newPair(t)
		if !echo {
			exec(t, s, "ATE0")
		}
		if _, err := s.Exec(context.Background(), "AT+TESTSLOW", 300*time.Millisecond); !errors.Is(err, at.ErrTimeout) {
			t.Fatalf("echo=%v: want timeout, got %v", echo, err)
		}
		// Sent right away: the module is still busy and will first send the
		// late OK of AT+TESTSLOW, then answer this one.
		r, err := s.Exec(context.Background(), "AT+CSQ", 3*time.Second)
		if err != nil || !r.OK() || !reflect.DeepEqual(r.Lines, []string{"+CSQ: 24,99"}) {
			t.Fatalf("echo=%v: %+v %v", echo, r, err)
		}
		if r := exec(t, s, "ATI"); !r.OK() || len(r.Lines) != 3 {
			t.Fatalf("echo=%v: next command out of sync: %+v", echo, r)
		}
	}
}

func TestEchoToggle(t *testing.T) {
	s, _ := newPair(t)
	exec(t, s, "ATE0")
	if r := exec(t, s, "AT+CSQ"); len(r.Lines) != 1 {
		t.Fatalf("%+v", r)
	}
	exec(t, s, "ATE1")
	if r := exec(t, s, "AT+CSQ"); len(r.Lines) != 1 {
		t.Fatalf("%+v", r)
	}
	if r := exec(t, s, "ATI"); len(r.Lines) != 3 {
		t.Fatalf("%+v", r)
	}
}

// A final result that arrives before our echo (left over from another
// program) must not end our command.
func TestLeftoverFinalBeforeEcho(t *testing.T) {
	a, b := net.Pipe()
	s := at.NewSession(a)
	t.Cleanup(func() { s.Close(); b.Close() })
	go func() {
		readCmd := func() string {
			var buf []byte
			one := make([]byte, 1)
			for {
				if _, err := b.Read(one); err != nil {
					return ""
				}
				if one[0] == '\r' {
					return string(buf)
				}
				buf = append(buf, one[0])
			}
		}
		if readCmd() != "AT" {
			return
		}
		b.Write([]byte("AT\r\r\nOK\r\n"))
		if readCmd() != "AT+CSQ" {
			return
		}
		b.Write([]byte("\r\nOK\r\nAT+CSQ\r\r\n+CSQ: 7,99\r\n\r\nOK\r\n"))
	}()
	exec(t, s, "AT") // learns that echo is on
	r := exec(t, s, "AT+CSQ")
	if !reflect.DeepEqual(r.Lines, []string{"+CSQ: 7,99"}) {
		t.Fatalf("%+v", r)
	}
}
