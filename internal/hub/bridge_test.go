package hub

import (
	"context"
	"net"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/device"
)

// A port handed over from outside Go (Android's USB API) works like USB:
// the module is found, and after a restart (a new key) it is the same one.
func TestBridgePorts(t *testing.T) {
	br := device.NewBridge()
	fm := modemWithIMEI("860000000000009")
	plug := func(key string) {
		a, b := net.Pipe()
		go fm.Serve(b)
		br.Plug(device.Candidate{Key: key, VID: 0x2c7c, PID: 0x0801, Name: "RM520N (Android USB)"}, a, device.Info{})
	}
	h := New(Config{Scanner: br, ScanInterval: 30 * time.Millisecond, CmdTimeout: time.Second,
		Manager: device.Config{PollInterval: 200 * time.Millisecond, CmdTimeout: time.Second}})
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { h.Run(ctx); close(done) }()
	defer func() { cancel(); <-done }()

	plug("usb-1002#1")
	l := waitList(t, h, func(l List) bool { return connected(l) == 1 }, "bridged module")
	id := l.Modules[0].ID
	if id != ModuleID("imei:860000000000009") || l.Modules[0].Port != "bridge:usb-1002#1" {
		t.Fatalf("%+v", l.Modules[0])
	}
	br.Unplug("usb-1002#1")
	waitList(t, h, func(l List) bool { return connected(l) == 0 }, "unplugged")
	plug("usb-1002#2")
	l = waitList(t, h, func(l List) bool { return connected(l) == 1 }, "back")
	if len(l.Modules) != 1 || l.Modules[0].ID != id {
		t.Fatalf("after replug %+v", l.Modules)
	}
}
