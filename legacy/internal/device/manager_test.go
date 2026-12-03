package device

import (
	"context"
	"errors"
	"io"
	"net"
	"sync"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/fakemodem"
)

// fakeOpener hands out net.Pipe ends served by a fake modem; set fail to
// simulate an unplugged module.
type fakeOpener struct {
	mu    sync.Mutex
	fail  bool
	modem *fakemodem.Modem
	conns []net.Conn
}

func (f *fakeOpener) open() (io.ReadWriteCloser, Info, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.fail {
		return nil, Info{}, ErrNotFound
	}
	a, b := net.Pipe()
	f.conns = append(f.conns, b)
	go f.modem.Serve(b)
	return a, Info{Port: "fake", Name: "Fake RM520N"}, nil
}

func (f *fakeOpener) unplug() {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.fail = true
	for _, c := range f.conns {
		c.Close()
	}
}

func (f *fakeOpener) plug() {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.fail = false
}

func waitState(t *testing.T, m *Manager, cond func(State) bool, what string) State {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if st := m.State(); cond(st) {
			return st
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s; state %+v", what, m.State())
	return State{}
}

func newTestManager(t *testing.T) (*Manager, *fakeOpener) {
	t.Helper()
	m, fo, stop := startManager(t, nil)
	t.Cleanup(stop)
	return m, fo
}

// startManager runs a manager against a fresh fake modem; stop ends it.
func startManager(t *testing.T, st SMSStore) (*Manager, *fakeOpener, func()) {
	t.Helper()
	fo := &fakeOpener{modem: fakemodem.New()}
	m := NewManager(Config{Open: fo.open, PollInterval: 200 * time.Millisecond, CmdTimeout: time.Second,
		RetryMax: 200 * time.Millisecond, Store: st})
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { m.Run(ctx); close(done) }()
	stopped := false
	return m, fo, func() {
		if !stopped {
			stopped = true
			cancel()
			fo.unplug()
			<-done
		}
	}
}

func TestManagerReadsState(t *testing.T) {
	m, _ := newTestManager(t)
	st := waitState(t, m, func(s State) bool { return s.Connected && s.Network.Operator.Name != "" }, "network")
	if st.Identity.Manufacturer != "Quectel" || st.Identity.Model != "RM520N-GL" ||
		st.Identity.IMEI != "860000000000001" || st.Identity.ICCID != "89860012345678901234" {
		t.Fatalf("identity %+v", st.Identity)
	}
	if st.SIM != "READY" || st.Radio == nil || *st.Radio != 1 {
		t.Fatalf("sim/radio %+v %v", st.SIM, st.Radio)
	}
	if st.Signal.RSSIdBm == nil || *st.Signal.RSSIdBm != -65 || st.Signal.SSRSRPdBm == nil || *st.Signal.SSRSRPdBm != -85 {
		t.Fatalf("signal %+v", st.Signal)
	}
	if st.Network.Operator.AcTName != "5G SA" || st.Network.NR == nil || !st.Network.NR.IsRegistered() {
		t.Fatalf("network %+v", st.Network)
	}
}

func TestManagerURCAndExec(t *testing.T) {
	m, fo := newTestManager(t)
	waitState(t, m, func(s State) bool { return s.Connected && s.Identity.IMEI != "" }, "connected")
	events, cancel := m.Subscribe()
	defer cancel()
	fo.modem.Inject(`+CMTI: "ME",4`)
	deadline := time.After(3 * time.Second)
	for got := false; !got; {
		select {
		case ev := <-events:
			got = ev.Type == "urc" && ev.Line == `+CMTI: "ME",4`
		case <-deadline:
			t.Fatal("URC not published")
		}
	}

	r, err := m.Exec(context.Background(), "AT+CSQ", time.Second, false, "")
	if err != nil || !r.OK() || len(r.Lines) != 1 {
		t.Fatalf("%+v %v", r, err)
	}
	var ge *GuardError
	if _, err := m.Exec(context.Background(), "AT+GTUSBMODE=28", time.Second, false, ""); !errors.As(err, &ge) {
		t.Fatalf("dangerous command not stopped: %v", err)
	}
	if _, err := m.Exec(context.Background(), `AT+EGMR=1,7,"1"`, time.Second, true, ""); !errors.As(err, &ge) {
		t.Fatalf("IMEI write not blocked even with force: %v", err)
	}
	r, err = m.Exec(context.Background(), `AT+CMGS="10086"`, time.Second, false, "hello")
	if err != nil || !r.OK() || len(r.Lines) != 1 {
		t.Fatalf("sms: %+v %v", r, err)
	}
}

func TestManagerReconnects(t *testing.T) {
	m, fo := newTestManager(t)
	waitState(t, m, func(s State) bool { return s.Connected }, "connected")
	fo.unplug()
	waitState(t, m, func(s State) bool { return !s.Connected }, "disconnected")
	if _, err := m.Exec(context.Background(), "AT", time.Second, false, ""); !errors.Is(err, ErrNotConnected) {
		t.Fatalf("exec while unplugged: %v", err)
	}
	fo.plug()
	waitState(t, m, func(s State) bool { return s.Connected && s.Identity.IMEI != "" }, "reconnected")
}
