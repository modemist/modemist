package hub

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/fakemodem"
	"github.com/modemist/modemist/internal/fakeusb"
	"github.com/modemist/modemist/internal/hostnet"
	"github.com/modemist/modemist/internal/setup"
)

func modemWithIMEI(imei string) *fakemodem.Modem { return fakeusb.WithIMEI(imei) }

func startHub(t *testing.T, sc *fakeusb.Bus) *Hub {
	t.Helper()
	mac, _ := setup.HostByKind("macos")
	h := New(Config{
		Scanner: sc, ScanInterval: 30 * time.Millisecond, CmdTimeout: time.Second, RetryMax: 100 * time.Millisecond,
		Manager: device.Config{PollInterval: 200 * time.Millisecond, CmdTimeout: time.Second},
		Setup: setup.Options{Host: mac, RegisterWait: time.Nanosecond, IMSWait: time.Nanosecond, DataWait: time.Nanosecond,
			NICs: func(device.Info) ([]hostnet.NIC, error) { return nil, hostnet.ErrUnsupported }},
	})
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { h.Run(ctx); close(done) }()
	t.Cleanup(func() {
		cancel()
		<-done
	})
	return h
}

func waitList(t *testing.T, h *Hub, cond func(List) bool, what string) List {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if l := h.List(); cond(l) {
			return l
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s; list %+v", what, h.List())
	return List{}
}

func connected(l List) int {
	n := 0
	for _, m := range l.Modules {
		if m.Connected {
			n++
		}
	}
	return n
}

func TestTwoModulesAndReplug(t *testing.T) {
	sc := fakeusb.New()
	sc.PlugAt("001.004", modemWithIMEI("860000000000001"))
	sc.PlugAt("001.005", modemWithIMEI("860000000000002"))
	h := startHub(t, sc)

	l := waitList(t, h, func(l List) bool { return connected(l) == 2 }, "two modules")
	ids := map[string]string{}
	for _, m := range l.Modules {
		ids[m.IMEI] = m.ID
		if m.ID != ModuleID("imei:"+m.IMEI) || len(m.ID) != 8 {
			t.Errorf("id %q for IMEI %s", m.ID, m.IMEI)
		}
	}
	if len(ids) != 2 {
		t.Fatalf("modules %+v", l.Modules)
	}
	// Each manager talks to its own module.
	for imei, id := range ids {
		mod, ok := h.Module(id)
		if !ok {
			t.Fatalf("no module %s", id)
		}
		deadline := time.Now().Add(5 * time.Second)
		for mod.State().Identity.IMEI != imei && time.Now().Before(deadline) {
			time.Sleep(10 * time.Millisecond)
		}
		if got := mod.State().Identity.IMEI; got != imei {
			t.Errorf("module %s reads IMEI %q, want %s", id, got, imei)
		}
	}

	// Unplug the second module: it stays in the list, disconnected.
	second := modemWithIMEI("860000000000002")
	sc.Unplug("001.005")
	l = waitList(t, h, func(l List) bool { return connected(l) == 1 }, "one module after unplug")
	if len(l.Modules) != 2 {
		t.Fatalf("unplugged module was dropped: %+v", l.Modules)
	}
	// It comes back at a new USB address (a reboot): same id, same manager.
	mod2, _ := h.Module(ids["860000000000002"])
	sc.PlugAt("001.009", second)
	l = waitList(t, h, func(l List) bool { return connected(l) == 2 }, "module back after replug")
	if len(l.Modules) != 2 {
		t.Fatalf("replug made a new module: %+v", l.Modules)
	}
	again, _ := h.Module(ids["860000000000002"])
	if again != mod2 {
		t.Error("replugged module got a new manager")
	}
	if info, ok := again.USB(); !ok || info.Key != "001.009" {
		t.Errorf("USB after replug: %+v %v", info, ok)
	}
}

func TestDuplicateAndUnusableDevices(t *testing.T) {
	sc := fakeusb.New()
	same := modemWithIMEI("860000000000001")
	sc.PlugAt("001.004", same)
	sc.PlugAt("001.005", same) // a second AT port of the same module
	sc.PlugCandidate(device.Candidate{Key: "001.006", VID: 0x05c6, PID: 0x9008, Name: "Qualcomm EDL", NoAT: true, Reason: "flashing mode: no AT port"})
	sc.PlugAt("001.007", modemWithIMEI("860000000000003"))
	sc.Fail("001.007", errors.New("LIBUSB_ERROR_ACCESS"))
	h := startHub(t, sc)

	l := waitList(t, h, func(l List) bool {
		st := map[string]string{}
		for _, d := range l.Devices {
			st[d.Key] = d.Status
		}
		return connected(l) == 1 && st["001.006"] == "no_at" && st["001.007"] == "failed" &&
			(st["001.004"] == "duplicate" || st["001.005"] == "duplicate")
	}, "one module, a duplicate, a flashing-mode device and a failed one")
	if len(l.Modules) != 1 {
		t.Fatalf("modules %+v", l.Modules)
	}

	// The failed one is retried and works once the port is free.
	sc.Fail("001.007", nil)
	waitList(t, h, func(l List) bool { return connected(l) == 2 }, "failed device retried")

	// Unplugged devices leave the device list.
	sc.Unplug("001.006")
	waitList(t, h, func(l List) bool {
		for _, d := range l.Devices {
			if d.Key == "001.006" {
				return false
			}
		}
		return true
	}, "flashing-mode device gone")
}

func TestEventsCarryModule(t *testing.T) {
	sc := fakeusb.New()
	h := startHub(t, sc)
	ev, cancel := h.Subscribe()
	defer cancel()
	sc.PlugAt("001.004", modemWithIMEI("860000000000001"))
	want := ModuleID("imei:860000000000001")
	deadline := time.After(5 * time.Second)
	sawList, sawState := false, false
	for !sawList || !sawState {
		select {
		case e := <-ev:
			switch {
			case e.Type == "modules" && e.Modules != nil && len(e.Modules.Modules) == 1:
				sawList = true
			case e.Type == "state" && e.Module == want && e.State != nil && e.State.Connected:
				sawState = true
			case e.Type == "state" && e.Module != want:
				t.Fatalf("state event for %q", e.Module)
			}
		case <-deadline:
			t.Fatalf("events: list %v state %v", sawList, sawState)
		}
	}
}

func TestSetupRunsOnPlugIn(t *testing.T) {
	sc := fakeusb.New()
	h := startHub(t, sc)
	ev, cancel := h.Subscribe()
	defer cancel()
	sc.Plug(modemWithIMEI("860000000000001"))
	id := ModuleID("imei:860000000000001")
	deadline := time.After(5 * time.Second)
	for {
		select {
		case e := <-ev:
			if e.Type != "setup" || e.Module != id || e.Setup == nil || e.Setup.CheckedAt.IsZero() {
				continue
			}
			// The fake is an RM520N in QMI mode with auto dial off: two
			// suggestions on a Mac (USB mode, auto dial), nothing changed.
			if e.Setup.Suggestions != 2 {
				t.Fatalf("suggestions %d: %+v", e.Setup.Suggestions, e.Setup.Items)
			}
			mod, _ := h.Module(id)
			if r := mod.SetupReport(); r.Suggestions != 2 {
				t.Fatalf("report %+v", r)
			}
			return
		case <-deadline:
			t.Fatal("no setup report after plug-in")
		}
	}
}

// waitReport waits for a module's setup report to satisfy cond.
func waitReport(t *testing.T, mod *Module, cond func(setup.Report) bool, what string, within time.Duration) setup.Report {
	t.Helper()
	deadline := time.Now().Add(within)
	for time.Now().Before(deadline) {
		if r := mod.SetupReport(); cond(r) {
			return r
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s; report %+v", what, mod.SetupReport())
	return setup.Report{}
}

func status(r setup.Report, id string) setup.Status {
	for _, it := range r.Items {
		if it.ID == id {
			return it.Status
		}
	}
	return ""
}

func sentCount(m *fakemodem.Modem, cmd string) int {
	n := 0
	for _, c := range m.Received() {
		if c == cmd {
			n++
		}
	}
	return n
}

func TestApplyFreshModule(t *testing.T) {
	sc := fakeusb.New()
	fm := fakemodem.NewFresh() // QMI, IMS switch 0 and not registered, auto dial off
	fm.Set("AT+CGSN", "860000000000007", "OK")
	sc.RebootOnCommand(fm, 300*time.Millisecond)
	sc.Plug(fm)
	h := startHub(t, sc)
	id := ModuleID("imei:860000000000007")
	waitList(t, h, func(l List) bool { return connected(l) == 1 }, "module")
	mod, _ := h.Module(id)
	r := waitReport(t, mod, func(r setup.Report) bool { return r.Suggestions == 3 && !r.Running },
		"three suggestions (IMS, USB mode, auto dial)", 5*time.Second)
	if status(r, "ims") != setup.Suggest || status(r, "usb_mode") != setup.Suggest || status(r, "auto_dial") != setup.Suggest {
		t.Fatalf("report %+v", r.Items)
	}
	// The module list tells an app to bring the wizard up.
	if mi := mod.Info(); mi.Setup == nil || !mi.Setup.Attention || !mi.Setup.FirstTime || mi.Setup.Suggestions != 3 {
		t.Fatalf("summary in the list: %+v", mi.Setup)
	}

	// The USB mode change is risky: nothing is sent without force.
	var nc *setup.NeedsConfirm
	if err := mod.ApplySetup([]string{"ims", "usb_mode", "auto_dial"}, nil, false); !errors.As(err, &nc) || nc.Items[0].Item != "usb_mode" {
		t.Fatalf("without force: %v", err)
	}
	if n := sentCount(fm, `AT+QCFG="USBNET",1`) + sentCount(fm, `AT+QCFG="IMS",1`); n != 0 {
		t.Fatalf("something was written before the confirmation (%d)", n)
	}

	// With force: three writes, one restart, back under a new address,
	// checked again: nothing left to suggest.
	if err := mod.ApplySetup([]string{"ims", "usb_mode", "auto_dial"}, nil, true); err != nil {
		t.Fatal(err)
	}
	r = waitReport(t, mod, func(r setup.Report) bool { return r.Apply != nil && !r.Apply.Running }, "apply to finish", 15*time.Second)
	if r.Apply.Error != "" {
		t.Fatalf("apply: %s; steps %+v", r.Apply.Error, r.Apply.Steps)
	}
	if fm.Boots() != 2 {
		t.Errorf("boots %d, want 2 (one restart for both reboot-needing changes)", fm.Boots())
	}
	if sentCount(fm, "AT+CFUN=1,1") != 1 {
		t.Errorf("restart commands: %d", sentCount(fm, "AT+CFUN=1,1"))
	}
	if info, _ := mod.USB(); info.Key == "001.004" {
		t.Errorf("module still at its old address %s", info.Key)
	}
	r = waitReport(t, mod, func(r setup.Report) bool { return !r.Waiting && !r.Running && r.Suggestions == 0 },
		"clean report after the restart", 10*time.Second)
	for _, id := range []string{"ims", "usb_mode", "auto_dial", "data", "sms"} {
		if s := status(r, id); s != setup.OK {
			t.Errorf("%s after apply: %s", id, s)
		}
	}
	if sum := mod.Info().Setup; sum == nil || sum.Attention || sum.Network != "ok" || sum.SMS != "ok" {
		t.Errorf("summary after apply: %+v", sum)
	}
	var titles []string
	for _, s := range r.Apply.Steps {
		titles = append(titles, s.Title+":"+s.Status)
	}
	t.Logf("steps: %v", titles)

	// Already right: nothing is written again.
	before := len(fm.Received())
	if err := mod.ApplySetup([]string{"auto_dial"}, nil, true); !errors.Is(err, setup.ErrNothingToFix) {
		t.Fatalf("second apply: %v", err)
	}
	for _, c := range fm.Received()[before:] {
		if c == `AT+QMAP="AUTO_CONNECT",0,1` {
			t.Fatal("auto dial written although it was already on")
		}
	}
}

func TestApplyAPN(t *testing.T) {
	// An IoT SIM: ECM and auto dial are already set, but data only comes
	// up with the carrier's APN.
	sc := fakeusb.New()
	fm := fakemodem.New()
	fm.Set("AT+CGSN", "860000000000008", "OK")
	fm.Set(`AT+QCFG="usbnet"`, `+QCFG: "usbnet",1`, "OK")
	fm.Set(`AT+QMAP="MPDN_rule"`, `+QMAP: "MPDN_rule",0,1,0,0,1`, "OK")
	fm.RequireAPN("cmiot")
	fm.Boot()
	sc.RebootOnCommand(fm, 300*time.Millisecond)
	sc.Plug(fm)
	h := startHub(t, sc)
	waitList(t, h, func(l List) bool { return connected(l) == 1 }, "module")
	mod, _ := h.Module(ModuleID("imei:860000000000008"))
	r := waitReport(t, mod, func(r setup.Report) bool { return status(r, "apn") == setup.Suggest && !r.Running },
		"APN suggestion", 5*time.Second)
	if status(r, "data") != setup.Info || status(r, "auto_dial") != setup.OK || status(r, "usb_mode") != setup.OK {
		t.Fatalf("items %+v", r.Items)
	}

	var ni *setup.NeedsInput
	if err := mod.ApplySetup([]string{"apn"}, nil, false); !errors.As(err, &ni) || ni.Input.Name != "apn" {
		t.Fatalf("no APN given: %v", err)
	}
	if err := mod.ApplySetup([]string{"apn"}, map[string]string{"apn": `cmiot",1`}, false); !errors.As(err, &ni) {
		t.Fatalf("bad APN accepted: %v", err)
	}
	if n := sentCount(fm, `AT+CGDCONT=1,"IPV4V6","CMIOT"`); n != 0 {
		t.Fatal("written before a valid APN was given")
	}
	boots := fm.Boots()
	if err := mod.ApplySetup([]string{"apn"}, map[string]string{"apn": "cmiot"}, false); err != nil {
		t.Fatal(err)
	}
	r = waitReport(t, mod, func(r setup.Report) bool { return r.Apply != nil && !r.Apply.Running }, "apply", 15*time.Second)
	if r.Apply.Error != "" || fm.Boots() != boots+1 {
		t.Fatalf("apply: %q boots %d steps %+v", r.Apply.Error, fm.Boots(), r.Apply.Steps)
	}
	r = waitReport(t, mod, func(r setup.Report) bool { return status(r, "data") == setup.OK }, "data up", 10*time.Second)
	if status(r, "apn") != "" {
		t.Errorf("APN still offered: %+v", r.Items)
	}
	if st := mod.State(); st.Data == nil || !st.Data.Up || st.Data.DataContext().APN != "cmiot" ||
		len(st.Data.DataContext().Addrs) == 0 {
		t.Fatalf("data state %+v", st.Data)
	}
}

func TestRadioOffAndOn(t *testing.T) {
	// Airplane mode on purpose: the wizard notes it instead of suggesting
	// to undo it, and the summary says the network is off.
	sc := fakeusb.New()
	fm := fakemodem.New()
	fm.Set("AT+CGSN", "860000000000007", "OK")
	fm.Set(`AT+QCFG="usbnet"`, `+QCFG: "usbnet",1`, "OK")
	fm.Set(`AT+QMAP="MPDN_rule"`, `+QMAP: "MPDN_rule",0,1,0,0,1`, "OK")
	fm.Boot()
	sc.Plug(fm)
	h := startHub(t, sc)
	waitList(t, h, func(l List) bool { return connected(l) == 1 }, "module")
	mod, _ := h.Module(ModuleID("imei:860000000000007"))
	waitReport(t, mod, func(r setup.Report) bool { return status(r, "data") == setup.OK && !r.Running }, "data up", 5*time.Second)

	ctx := context.Background()
	if n, err := mod.SetRadio(ctx, false); err != nil || n != 4 {
		t.Fatalf("off: %d %v", n, err)
	}
	if st := mod.State(); !st.RadioOffByUser || st.Radio == nil || *st.Radio != 4 {
		t.Fatalf("state %+v", st)
	}
	r := waitReport(t, mod, func(r setup.Report) bool { return status(r, "radio") == setup.Info && !r.Running },
		"radio noted as off", 5*time.Second)
	if s := setup.Summarize(r); s.Network != "off" || r.Suggestions != 0 {
		t.Fatalf("summary %+v, suggestions %d", s, r.Suggestions)
	}

	if n, err := mod.SetRadio(ctx, true); err != nil || n != 1 {
		t.Fatalf("on: %d %v", n, err)
	}
	r = waitReport(t, mod, func(r setup.Report) bool { return status(r, "radio") == setup.OK && status(r, "data") == setup.OK },
		"radio and data back", 10*time.Second)
	if mod.State().RadioOffByUser {
		t.Fatal("still marked as off by the user")
	}

	// Off by something else (here a terminal command the module saved):
	// the wizard suggests turning it on.
	fm.SetRadioOff()
	mod.Refresh()
	waitReport(t, mod, func(r setup.Report) bool { return status(r, "radio") == setup.Suggest }, "suggest radio on", 10*time.Second)
}
