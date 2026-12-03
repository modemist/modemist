package setup

import (
	"context"
	"io"
	"net"
	"strings"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/fakemodem"
	"github.com/modemist/modemist/internal/hostnet"
	"github.com/modemist/modemist/internal/profile"
)

// startModule runs a manager against a fake modem and waits for its first
// status read.
func startModule(t *testing.T, fm *fakemodem.Modem) *device.Manager {
	t.Helper()
	m := device.NewManager(device.Config{
		Open: func() (io.ReadWriteCloser, device.Info, error) {
			a, b := net.Pipe()
			go fm.Serve(b)
			return a, device.Info{Port: "fake", VID: 0x2c7c, PID: 0x0801, Key: "001.004"}, nil
		},
		PollInterval: 100 * time.Millisecond, CmdTimeout: time.Second, NoSMS: true,
	})
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { m.Run(ctx); close(done) }()
	t.Cleanup(func() { cancel(); <-done })
	deadline := time.Now().Add(5 * time.Second)
	for !(m.State().Ready && m.Profile() != nil) {
		if time.Now().After(deadline) {
			t.Fatalf("module not ready: %+v", m.State())
		}
		time.Sleep(10 * time.Millisecond)
	}
	return m
}

func host(kind string) Host { h, _ := HostByKind(kind); return h }

// quick: no waiting for the network or IMS.
func quick(kind string) Options {
	return Options{Host: host(kind), RegisterWait: time.Nanosecond, IMSWait: time.Nanosecond, NICs: noNICs}
}

// noNICs keeps tests away from the real ioreg / sysfs lookup.
func noNICs(device.Info) ([]hostnet.NIC, error) { return nil, hostnet.ErrUnsupported }

func byID(items []Item) map[string]Item {
	out := map[string]Item{}
	for _, it := range items {
		out[it.ID] = it
	}
	return out
}

func expect(t *testing.T, items []Item, id string, want Status, cmds ...string) Item {
	t.Helper()
	it, ok := byID(items)[id]
	if !ok {
		t.Fatalf("no item %s in %+v", id, items)
	}
	if it.Status != want {
		t.Errorf("%s: status %s, want %s (%s / %s)", id, it.Status, want, it.Value, it.Advice)
	}
	if cmds != nil {
		if it.Fix == nil {
			t.Errorf("%s: no fix, want %q", id, cmds)
		} else if !equal(it.Fix.Commands, cmds) {
			t.Errorf("%s: fix %q, want %q", id, it.Fix.Commands, cmds)
		}
	}
	return it
}

func equal(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

func TestCheckRM520NOnMac(t *testing.T) {
	m := startModule(t, fakemodem.New()) // QMI, IMS on and registered, auto dial off
	items := Check(context.Background(), m, quick("macos"))
	expect(t, items, "module", OK)
	expect(t, items, "radio", OK)
	expect(t, items, "sim", OK)
	expect(t, items, "network", OK)
	expect(t, items, "ims", OK)
	usb := expect(t, items, "usb_mode", Suggest, `AT+QCFG="usbnet",1`)
	if !usb.Fix.Reboot || usb.Fix.Level != "warning" {
		t.Errorf("usb fix %+v: wants a reboot and a confirmation", usb.Fix)
	}
	// Auto dial is judged for the mode the module is about to get (ECM).
	expect(t, items, "auto_dial", Suggest, `AT+QMAP="MPDN_rule",0,1,0,0,1`)
	if _, ok := byID(items)["bands"]; ok {
		t.Error("band reset offered while registered")
	}
}

func TestCheckRM520NOnLinux(t *testing.T) {
	m := startModule(t, fakemodem.New())
	items := Check(context.Background(), m, quick("linux"))
	expect(t, items, "usb_mode", OK) // QMI is fine here
	expect(t, items, "auto_dial", Skip)
}

func TestCheckFreshModuleIMS(t *testing.T) {
	m := startModule(t, fakemodem.NewFresh()) // IMS switch 0, not registered
	items := Check(context.Background(), m, quick("macos"))
	ims := expect(t, items, "ims", Suggest, `AT+QCFG="ims",1`)
	if !ims.Fix.Reboot || !ims.Dismissible {
		t.Errorf("ims %+v", ims)
	}

	// Forced on already, SIM without VoLTE: nothing to fix, only to know.
	fm := fakemodem.NewFresh()
	fm.Set(`AT+QCFG="ims"`, `+QCFG: "ims",1,0`, "OK")
	fm.SetSIM(false)
	m = startModule(t, fm)
	expect(t, Check(context.Background(), m, quick("macos")), "ims", Info)
}

func TestCheckWaits(t *testing.T) {
	m := startModule(t, fakemodem.NewFresh())
	opt := Options{Host: host("macos"), IMSWait: time.Hour, NICs: noNICs}
	expect(t, Check(context.Background(), m, opt), "ims", Wait)

	fm := fakemodem.New()
	for _, c := range []string{"AT+CEREG?", "AT+C5GREG?", "AT+CREG?"} {
		fm.Set(c, "+"+c[3:len(c)-1]+": 0,2", "OK")
	}
	m = startModule(t, fm)
	items := Check(context.Background(), m, Options{Host: host("macos"), RegisterWait: time.Hour, NICs: noNICs})
	expect(t, items, "network", Wait)
	expect(t, items, "ims", Skip)
}

func TestCheckNoService(t *testing.T) {
	fm := fakemodem.New()
	for _, c := range []string{"AT+CEREG?", "AT+C5GREG?", "AT+CREG?"} {
		fm.Set(c, "+"+c[3:len(c)-1]+": 0,0", "OK")
	}
	fm.Set(`AT+QNWPREFCFG="mode_pref"`, `+QNWPREFCFG: "mode_pref",LTE`, "OK")
	m := startModule(t, fm)
	items := Check(context.Background(), m, quick("macos"))
	expect(t, items, "network", Info)
	expect(t, items, "network_mode", Suggest, `AT+QNWPREFCFG="mode_pref",AUTO`)
	if _, ok := byID(items)["bands"]; ok {
		t.Error("RM520N has no band reset; none should be offered")
	}
}

func TestCheckRadioAndSIM(t *testing.T) {
	fm := fakemodem.New()
	fm.Set("AT+CFUN?", "+CFUN: 4", "OK")
	m := startModule(t, fm)
	expect(t, Check(context.Background(), m, quick("macos")), "radio", Suggest, "AT+CFUN=1")

	fm = fakemodem.New()
	fm.Set("AT+CFUN?", "+CFUN: 4", "OK")
	fm.Set("AT+QTEMP", `+QTEMP:"modem-lte-sub6-pa1","88"`, "OK")
	m = startModule(t, fm)
	expect(t, Check(context.Background(), m, quick("macos")), "radio", Info) // hot: leave it

	fm = fakemodem.New()
	fm.Set("AT+CPIN?", "+CME ERROR: 10")
	m = startModule(t, fm)
	items := Check(context.Background(), m, quick("macos"))
	sim := expect(t, items, "sim", Info)
	if sim.Advice == "" || !contains(sim.Advice, "slot 1") {
		t.Errorf("SIM advice should mention the slot: %q", sim.Advice)
	}
	expect(t, items, "ims", Skip)
}

func TestCheckNoProfile(t *testing.T) {
	fm := fakemodem.New()
	fm.Set("AT+CGMM", "XYZ-1", "OK")
	m := device.NewManager(device.Config{
		Open: func() (io.ReadWriteCloser, device.Info, error) {
			a, b := net.Pipe()
			go fm.Serve(b)
			return a, device.Info{Port: "fake"}, nil
		},
		PollInterval: 100 * time.Millisecond, CmdTimeout: time.Second, NoSMS: true,
	})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go m.Run(ctx)
	deadline := time.Now().Add(5 * time.Second)
	for !m.State().Ready && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	items := Check(context.Background(), m, quick("macos"))
	expect(t, items, "module", Info)
	expect(t, items, "ims", OK) // the standard query still works
	expect(t, items, "usb_mode", Skip)
	expect(t, items, "auto_dial", Skip)
}

func contains(s, sub string) bool { return strings.Contains(s, sub) }

func TestPickModeFallsBackToUsable(t *testing.T) {
	// FM650 on Windows 11: usb_prefer.windows is RNDIS (38), which Windows
	// 11 does not list; NCM (36) is the first usable mode with an AT port.
	reg, err := builtinRegistry()
	if err != nil {
		t.Fatal(err)
	}
	p := reg.Get("fibocom-fm650")
	c := &checker{prof: p, opt: Options{Host: host("windows11")}}
	if m := c.pickMode(); m == nil || m.Value != 36 {
		t.Fatalf("picked %+v", m)
	}
	c.opt.Host = host("windows10")
	if m := c.pickMode(); m == nil || m.Value != 38 {
		t.Fatalf("windows 10 picked %+v", m)
	}
}

func builtinRegistry() (*profile.Registry, error) { return profile.Builtin() }

func TestApplyOnSerialPort(t *testing.T) {
	// A module on a serial port: the port stays open through the restart,
	// the module just goes quiet for a while.
	defer func(d, s time.Duration) { dropWait, settleWait = d, s }(dropWait, settleWait)
	dropWait, settleWait = 500*time.Millisecond, 300*time.Millisecond
	fm := fakemodem.NewFresh()
	fm.SetRebootQuiet(time.Second)
	m := startModule(t, fm)
	r := NewRunner("m", m, quick("linux"), nil) // Linux: QMI is fine, only IMS is left
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	events, _ := m.Subscribe()
	go r.Watch(ctx, events)

	deadline := time.Now().Add(5 * time.Second)
	for r.Report().Suggestions != 1 && time.Now().Before(deadline) {
		time.Sleep(20 * time.Millisecond)
	}
	if err := r.Apply([]string{"ims"}, nil, false); err != nil {
		t.Fatal(err)
	}
	deadline = time.Now().Add(10 * time.Second)
	for {
		rep := r.Report()
		if rep.Apply != nil && !rep.Apply.Running {
			if rep.Apply.Error != "" {
				t.Fatalf("apply: %s %+v", rep.Apply.Error, rep.Apply.Steps)
			}
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("apply did not finish: %+v", rep.Apply)
		}
		time.Sleep(50 * time.Millisecond)
	}
	if fm.Boots() != 2 {
		t.Errorf("boots %d", fm.Boots())
	}
	deadline = time.Now().Add(5 * time.Second)
	for status := ""; status != "ok"; {
		if time.Now().After(deadline) {
			t.Fatalf("IMS after the restart: %+v", byID(r.Report().Items)["ims"])
		}
		status = string(byID(r.Report().Items)["ims"].Status)
		time.Sleep(50 * time.Millisecond)
	}
}

func TestDismissIsRemembered(t *testing.T) {
	m := startModule(t, fakemodem.NewFresh())
	store := NewFileStore(t.TempDir() + "/setup.json")
	opt := quick("macos")
	opt.Store = store
	r := NewRunner("abcd1234", m, opt, nil)
	rep := r.Check(context.Background())
	if rep.Suggestions != 3 || !rep.FirstTime || !Summarize(rep).Attention {
		t.Fatalf("suggestions %d first %v", rep.Suggestions, rep.FirstTime)
	}
	rep, err := r.Dismiss("ims", true)
	if err != nil {
		t.Fatal(err)
	}
	if rep.Suggestions != 2 || !byID(rep.Items)["ims"].Dismissed {
		t.Fatalf("after dismiss: %d %+v", rep.Suggestions, byID(rep.Items)["ims"])
	}
	// Another runner (the program started again) for the same module reads
	// it, and the module is no longer new here.
	again := NewRunner("abcd1234", m, opt, nil)
	if rep := again.Check(context.Background()); rep.Suggestions != 2 || !byID(rep.Items)["ims"].Dismissed || rep.FirstTime {
		t.Fatalf("not remembered: %+v first %v", byID(rep.Items)["ims"], rep.FirstTime)
	}
	// Other modules are not affected.
	other := NewRunner("ffff0000", m, opt, nil)
	if rep := other.Check(context.Background()); rep.Suggestions != 3 {
		t.Fatalf("other module: %d", rep.Suggestions)
	}
	if _, err := again.Dismiss("ims", false); err != nil {
		t.Fatal(err)
	}
	if d, _ := store.Load("abcd1234"); len(d) != 0 {
		t.Fatalf("still hidden: %v", d)
	}
}

func TestHostNIC(t *testing.T) {
	m := startModule(t, fakemodem.New()) // QMI on a Mac: the USB check suggests ECM
	nics := func(list []hostnet.NIC) func(device.Info) ([]hostnet.NIC, error) {
		return func(info device.Info) ([]hostnet.NIC, error) {
			if info.Key != "001.004" {
				t.Errorf("looked up %q", info.Key)
			}
			return list, nil
		}
	}
	opt := quick("macos")
	opt.NICs = nics(nil)
	expect(t, Check(context.Background(), m, opt), "host_nic", Skip) // appears after the switch

	fm := fakemodem.New()
	fm.Set(`AT+QCFG="usbnet"`, `+QCFG: "usbnet",1`, "OK") // ECM already
	m = startModule(t, fm)
	expect(t, Check(context.Background(), m, opt), "host_nic", Info) // none: look in System Settings
	opt.NICs = nics([]hostnet.NIC{{Name: "en7", Up: true}})
	expect(t, Check(context.Background(), m, opt), "host_nic", Info) // there, no address yet
	opt.NICs = nics([]hostnet.NIC{{Name: "en7", Up: true, IPv4: []string{"192.168.225.20"}}})
	it := expect(t, Check(context.Background(), m, opt), "host_nic", OK)
	if !strings.Contains(it.Value, "en7") || !strings.Contains(it.Value, "192.168.225.20") {
		t.Errorf("value %q", it.Value)
	}
	opt.NICs = func(device.Info) ([]hostnet.NIC, error) { return nil, hostnet.ErrUnsupported }
	expect(t, Check(context.Background(), m, opt), "host_nic", Skip)
}

func TestRM500QHasNoAutoDial(t *testing.T) {
	fm := fakemodem.New()
	fm.Set("AT+CGMM", "RM500Q-GL", "OK")
	fm.Set(`AT+QCFG="usbnet"`, `+QCFG: "usbnet",1`, "OK") // ECM already
	m := device.NewManager(device.Config{
		Open: func() (io.ReadWriteCloser, device.Info, error) {
			a, b := net.Pipe()
			go fm.Serve(b)
			return a, device.Info{Port: "fake", VID: 0x2c7c, PID: 0x0800, Key: "001.004"}, nil
		},
		PollInterval: 100 * time.Millisecond, CmdTimeout: time.Second, NoSMS: true,
	})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go m.Run(ctx)
	deadline := time.Now().Add(5 * time.Second)
	for !(m.State().Ready && m.Profile() != nil) && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if p := m.Profile(); p == nil || p.ID != "quectel-rm500q" {
		t.Fatalf("profile %v", p)
	}
	items := Check(context.Background(), m, quick("macos"))
	it := expect(t, items, "auto_dial", Info)
	if !strings.Contains(it.Advice, "by hand") {
		t.Errorf("advice %q", it.Advice)
	}
	expect(t, items, "usb_mode", OK)
}

func TestSummarize(t *testing.T) {
	now := time.Now()
	rep := func(first bool, sugg int, items ...Item) Report {
		return Report{CheckedAt: now, Items: items, Suggestions: sugg, FirstTime: first}
	}
	it := func(id string, s Status) Item { return Item{ID: id, Status: s} }
	cases := []struct {
		r            Report
		network, sms string
		attention    bool
	}{
		{rep(false, 0, it("data", OK), it("host_nic", OK), it("sms", OK)), "ok", "ok", false},
		{rep(true, 0, it("data", OK), it("host_nic", OK), it("sms", OK)), "ok", "ok", true}, // first time here
		{rep(false, 0, it("data", Wait), it("host_nic", Info), it("sms", Wait)), "wait", "wait", false},
		{rep(false, 1, it("data", Info), it("host_nic", Info), it("sms", OK)), "down", "ok", true},
		{rep(false, 0, it("data", OK), it("host_nic", Skip), it("sms", Skip)), "ok", "off", false},  // no interface check here
		{rep(false, 0, it("data", Skip), it("host_nic", OK), it("sms", Info)), "ok", "down", false}, // QMI on Linux: host dials
		{Report{}, "unknown", "unknown", false},
	}
	for i, c := range cases {
		s := Summarize(c.r)
		if s.Network != c.network || s.SMS != c.sms || s.Attention != c.attention {
			t.Errorf("%d: %+v", i, s)
		}
	}
}
