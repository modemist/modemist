package device

import (
	"context"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/store"
)

func waitCall(t *testing.T, m *Manager, cond func(Calls) bool, what string) Calls {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	for {
		c, _ := m.Calls()
		if cond(c) {
			return c
		}
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s; now %+v", what, c)
		}
		time.Sleep(50 * time.Millisecond)
	}
}

func status(s string) func(Calls) bool {
	return func(c Calls) bool { return c.Current.Status == s }
}

func lastResult(c Calls) store.CallRecord {
	if len(c.Log) == 0 {
		return store.CallRecord{}
	}
	return c.Log[0]
}

func connectedForCalls(t *testing.T) (*Manager, *fakeOpener) {
	m, fo := newTestManager(t)
	waitState(t, m, func(s State) bool { return s.Connected && s.Ready }, "connected")
	fo.modem.SetRingEvery(200 * time.Millisecond)
	return m, fo
}

func TestIncomingMissed(t *testing.T) {
	m, fo := connectedForCalls(t)
	fo.modem.IncomingCall("13800000001")
	c := waitCall(t, m, func(c Calls) bool { return c.Current.Status == CallIncoming && c.Current.Number == "13800000001" }, "ringing")
	if c.Current.Direction != "in" || c.Current.LogID == 0 {
		t.Fatalf("%+v", c.Current)
	}
	fo.modem.RemoteHangup() // the caller gives up
	c = waitCall(t, m, status(CallIdle), "idle")
	r := lastResult(c)
	if r.Result != "missed" || !r.New || r.Number != "13800000001" || r.EndedAt == nil || r.AnsweredAt != nil {
		t.Fatalf("log %+v", r)
	}
	if err := m.MarkCallsSeen(); err != nil {
		t.Fatal(err)
	}
	if c, _ := m.Calls(); c.Log[0].New {
		t.Fatal("still new")
	}
}

func TestIncomingAnswered(t *testing.T) {
	m, fo := connectedForCalls(t)
	ctx := context.Background()
	if _, err := m.Answer(ctx); !isKind(err, "state") {
		t.Fatalf("answer with no call: %v", err)
	}
	fo.modem.IncomingCall("13800000002")
	waitCall(t, m, status(CallIncoming), "ringing")
	if _, err := m.Answer(ctx); err != nil {
		t.Fatal(err)
	}
	c := waitCall(t, m, status(CallActive), "active")
	if len(c.Current.Calls) != 1 || c.Current.Since == nil {
		t.Fatalf("%+v", c.Current)
	}
	fo.modem.RemoteHangup()
	c = waitCall(t, m, status(CallIdle), "idle")
	if r := lastResult(c); r.Result != "answered" || r.AnsweredAt == nil || r.New {
		t.Fatalf("log %+v", r)
	}
}

func TestIncomingRejected(t *testing.T) {
	m, fo := connectedForCalls(t)
	fo.modem.IncomingCall("13800000003")
	waitCall(t, m, func(c Calls) bool { return c.Current.Status == CallIncoming && len(c.Current.Calls) == 1 }, "ringing, listed")
	if _, err := m.Hangup(context.Background()); err != nil {
		t.Fatal(err)
	}
	start := time.Now()
	c := waitCall(t, m, status(CallIdle), "idle")
	if d := time.Since(start); d > 4*time.Second { // two empty AT+CLCC reads, not the ring grace
		t.Fatalf("took %v to notice the call ended", d)
	}
	if r := lastResult(c); r.Result != "rejected" || r.New {
		t.Fatalf("log %+v", r)
	}
	if len(sent(fo.modem, "AT+CHUP")) == 0 {
		t.Fatal("no AT+CHUP")
	}
}

func TestOutgoingAnsweredWithKeys(t *testing.T) {
	m, fo := connectedForCalls(t)
	fo.modem.SetAutoAnswer(400 * time.Millisecond)
	ctx := context.Background()
	st, err := m.Dial(ctx, "100 86")
	if err != nil || st.Direction != "out" || st.Number != "10086" {
		t.Fatalf("dial: %+v %v", st, err)
	}
	if _, err := m.Dial(ctx, "10010"); !isKind(err, "state") {
		t.Fatalf("second call: %v", err)
	}
	if err := m.SendDTMF(ctx, "1"); !isKind(err, "state") {
		t.Fatalf("keys before answer: %v", err)
	}
	waitCall(t, m, status(CallActive), "active")
	if err := m.SendDTMF(ctx, "1#"); err != nil {
		t.Fatal(err)
	}
	// the RM520N profile quotes the key, as the manual does
	if got := sent(fo.modem, "AT+VTS="); len(got) != 2 || got[1] != `AT+VTS="#"` {
		t.Fatalf("keys %q", got)
	}
	if _, err := m.Hangup(ctx); err != nil {
		t.Fatal(err)
	}
	c := waitCall(t, m, status(CallIdle), "idle")
	if r := lastResult(c); r.Result != "answered" || r.Direction != "out" || r.Number != "10086" {
		t.Fatalf("log %+v", r)
	}
}

func TestOutgoingBusyAndRefused(t *testing.T) {
	m, fo := connectedForCalls(t)
	ctx := context.Background()
	if _, err := m.Dial(ctx, "10086"); err != nil {
		t.Fatal(err)
	}
	waitCall(t, m, status(CallAlerting), "alerting")
	fo.modem.RemoteBusy()
	c := waitCall(t, m, status(CallIdle), "idle")
	if r := lastResult(c); r.Result != "busy" {
		t.Fatalf("busy: %+v", r)
	}

	fo.modem.SetDialResult("+CME ERROR: 30")
	if _, err := m.Dial(ctx, "10086"); !isKind(err, "module") {
		t.Fatalf("refused: %v", err)
	}
	c, _ = m.Calls()
	if c.Current.Status != CallIdle || lastResult(c).Result != "failed" || len(c.Log) != 2 {
		t.Fatalf("after refusal %+v", c)
	}
	if err := m.DeleteCallLog(c.Log[0].ID); err != nil {
		t.Fatal(err)
	}
	if c, _ = m.Calls(); len(c.Log) != 1 {
		t.Fatalf("delete: %+v", c.Log)
	}
}

func TestDialRefusesBadNumbers(t *testing.T) {
	m, fo := connectedForCalls(t)
	for _, n := range []string{"", "10086;AT+CFUN=0", "abc", "1234567890123456789012345678901234567890123"} {
		if _, err := m.Dial(context.Background(), n); !isKind(err, "input") {
			t.Errorf("%q: %v", n, err)
		}
	}
	if got := sent(fo.modem, "ATD"); len(got) != 0 {
		t.Fatalf("sent %q", got)
	}
	if err := m.SendDTMF(context.Background(), "1;"); !isKind(err, "input") {
		t.Fatal(err)
	}
}

func TestCallStartedFromTerminal(t *testing.T) {
	m, fo := connectedForCalls(t)
	fo.modem.SetAutoAnswer(200 * time.Millisecond)
	if _, err := m.Exec(context.Background(), "ATD10010;", 5*time.Second, false, ""); err != nil {
		t.Fatal(err)
	}
	c := waitCall(t, m, status(CallActive), "active")
	if c.Current.Direction != "out" || c.Current.Number != "10010" {
		t.Fatalf("%+v", c.Current)
	}
	fo.modem.RemoteHangup()
	c = waitCall(t, m, status(CallIdle), "idle")
	if r := lastResult(c); r.Result != "answered" || !strings.HasPrefix(r.Number, "10010") {
		t.Fatalf("log %+v", r)
	}
}

func isKind(err error, kind string) bool {
	var ce *CallError
	return errors.As(err, &ce) && ce.Kind == kind
}

func TestCallAudioUACAT(t *testing.T) {
	m, fo := newTestManager(t)
	waitState(t, m, func(s State) bool { return s.Connected && s.Ready }, "connected")
	if c, _ := m.Calls(); c.Audio.Template != "none" || c.Audio.State != "unsupported" || c.Audio.Reason == "" {
		t.Fatalf("RM520N: %+v", c.Audio)
	}

	// the same fake answering as an RM500Q: profile uac_at
	fo.unplug()
	fo.modem.Set("AT+CGMM", "RM500Q-GL", "OK")
	fo.modem.Set("ATI", "Quectel", "RM500Q-GL", "Revision: RM500QGLABR11A06M4G", "OK")
	fo.plug()
	waitState(t, m, func(s State) bool {
		return s.Connected && s.Ready && s.Profile != nil && s.Profile.ID == "quectel-rm500q"
	}, "RM500Q")
	c := waitCall(t, m, func(c Calls) bool { return c.Audio.State == "needs_setup" }, "audio needs setup")
	if len(c.Audio.Steps) != 1 || c.Audio.Steps[0].ID != "usb_audio" || !c.Audio.Steps[0].Risky {
		t.Fatalf("%+v", c.Audio)
	}
	ctx := context.Background()
	if _, _, err := m.AudioSetup(ctx, nil, false); err == nil {
		t.Fatal("risky step went through without confirm")
	}
	if fo.modem.USBConfig() != "" {
		t.Fatal("composition written without confirm")
	}
	_, restart, err := m.AudioSetup(ctx, []string{"usb_audio"}, true)
	if err != nil || !restart || fo.modem.USBConfig() != "0x2C7C,0x0800,1,1,1,1,1,1,1" {
		t.Fatalf("setup: %v %v %q", restart, err, fo.modem.USBConfig())
	}
	// the restart: AT+QPCMV is forgotten, the next connect sends it again
	fo.unplug()
	fo.modem.Boot()
	fo.plug()
	waitCall(t, m, func(c Calls) bool { return c.Audio.State == "module_ready" }, "module ready after restart")
	if got := sent(fo.modem, "AT+QPCMV=1,2"); len(got) == 0 {
		t.Fatal("AT+QPCMV=1,2 not sent")
	}
}
