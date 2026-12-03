package device

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/guard"
)

func TestFeaturesThroughProfile(t *testing.T) {
	m, _ := newTestManager(t)
	st := waitState(t, m, func(s State) bool { return s.Connected && s.Profile != nil }, "profile chosen")
	if st.Profile.ID != "quectel-rm520n" {
		t.Fatalf("profile %+v", st.Profile)
	}
	fs := m.Features()
	names := map[string]bool{}
	for _, f := range fs.Features {
		names[f.Name] = true
	}
	for _, want := range []string{"serving_cell", "antennas", "bands", "sim_slot", "usb_mode", "temperature", "auto_dial", "ims"} {
		if !names[want] {
			t.Errorf("feature %s missing; have %v", want, names)
		}
	}
	if len(fs.USBModes) != 4 || fs.Prefer["macos"] != 1 {
		t.Fatalf("usb modes %+v prefer %v", fs.USBModes, fs.Prefer)
	}

	ctx := context.Background()
	res, err := m.QueryFeature(ctx, "serving_cell")
	if err != nil || len(res.Records) != 1 || res.Derived["mode"] != "SA" || res.Records[0]["band"] != int64(78) {
		t.Fatalf("serving_cell: %+v %v", res, err)
	}
	res, err = m.QueryFeature(ctx, "antennas")
	if err != nil || len(res.Records) != 3 || len(res.Errors) != 0 {
		t.Fatalf("antennas: %+v %v", res, err)
	}

	// SIM slot change is a "warn" feature: needs force, then sticks.
	var ge *GuardError
	if _, err := m.SetFeature(ctx, "sim_slot", "", map[string]any{"slot": 2}, false); !errors.As(err, &ge) || ge.Level != guard.Warn {
		t.Fatalf("sim_slot without force: %v", err)
	}
	if _, err := m.SetFeature(ctx, "sim_slot", "", map[string]any{"slot": 2}, true); err != nil {
		t.Fatal(err)
	}
	res, _ = m.QueryFeature(ctx, "sim_slot")
	if len(res.Records) != 1 || res.Records[0]["slot"] != int64(2) {
		t.Fatalf("slot after set: %+v", res)
	}
	// USB mode: the global guard warns on usbnet changes; reboot is flagged.
	if _, err := m.SetFeature(ctx, "usb_mode", "", map[string]any{"value": 1}, false); !errors.As(err, &ge) {
		t.Fatalf("usb_mode without force: %v", err)
	}
	sr, err := m.SetFeature(ctx, "usb_mode", "", map[string]any{"value": 1}, true)
	if err != nil || !sr.Reboot || sr.Commands[0] != `AT+QCFG="usbnet",1` {
		t.Fatalf("usb_mode: %+v %v", sr, err)
	}
	if _, err := m.SetFeature(ctx, "usb_mode", "", map[string]any{"value": 7}, true); !errors.Is(err, ErrBadRequest) {
		t.Fatalf("unknown mode: %v", err)
	}
	// Auto dial rewrites data-call rule 0, which the guard flags.
	if _, err := m.SetFeature(ctx, "auto_dial", "on", nil, false); !errors.As(err, &ge) {
		t.Fatalf("auto_dial without force: %v", err)
	}
	if _, err := m.SetFeature(ctx, "auto_dial", "on", nil, true); err != nil {
		t.Fatal(err)
	}
	res, _ = m.QueryFeature(ctx, "auto_dial")
	if len(res.Records) != 4 || res.Records[0]["rule"] != int64(0) || res.Records[0]["enabled"] != int64(1) {
		t.Fatalf("auto_dial after set: %+v", res)
	}
	// Plain feature without risk.
	if _, err := m.SetFeature(ctx, "nr5g_mode", "", map[string]any{"disabled": 1}, false); err != nil {
		t.Fatal(err)
	}
	time.Sleep(50 * time.Millisecond)
}

func TestNoProfileForUnknownModel(t *testing.T) {
	m, fo := newTestManager(t)
	waitState(t, m, func(s State) bool { return s.Connected && s.Identity.IMEI != "" }, "connected")
	_ = fo
	// The fake answers RM520N-GL; a registry without that profile leaves
	// only the standard commands.
	m.mu.Lock()
	m.prof = nil
	m.mu.Unlock()
	if _, err := m.QueryFeature(context.Background(), "serving_cell"); !errors.Is(err, ErrNoProfile) {
		t.Fatalf("got %v", err)
	}
	if f := m.Features(); f.Profile != nil || len(f.Features) != 0 {
		t.Fatalf("%+v", f)
	}
}
