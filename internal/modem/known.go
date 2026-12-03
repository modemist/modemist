// Package modem finds cellular modules on USB and their AT port.
package modem

import (
	"fmt"
	"sync"

	"github.com/modemist/modemist/internal/profile"
)

// Vendors whose USB devices are cellular modules (or whose vendor-specific
// interfaces are safe to probe with "AT"). Only these are probed
// automatically; anything else needs an explicit --dev or --tty, so we never
// send AT to an Arduino or a 3D printer by accident.
var Vendors = map[uint16]string{
	0x2C7C: "Quectel",
	0x2CB7: "Fibocom",
	0x2CA3: "DJI", // DJI's own VID; its 4G module (QDC507) ships as 2ca3:4006
	0x1508: "Fibocom",
	0x1E0E: "SIMCom",
	0x1BC7: "Telit",
	0x1199: "Sierra Wireless",
	0x05C6: "Qualcomm",
	0x12D1: "Huawei",
	0x19D2: "ZTE",
	0x2DEE: "MeiG",
	0x1782: "UNISOC",
}

// Model is what we know about one USB VID:PID from vendor documents.
// None of these entries have been checked on hardware yet.
type Model struct {
	VID, PID uint16
	Name     string
	Mode     string // which USB mode produces this PID
	// ATInterface is the bInterfaceNumber of the AT port, or -1 when the
	// documents do not say (probe) or the mode has none (see NoAT).
	ATInterface int
	NoAT        bool   // this mode has no dedicated AT port
	Download    bool   // flashing mode: no AT at all
	Source      string // where the numbers come from
}

// Models lists USB IDs that are not modules but matter (flashing modes).
var Models = []Model{
	// Modules: see profiles/<vendor>/*.yaml. Only modes that no profile
	// describes stay here.

	// Flashing modes.
	{0x05C6, 0x9008, "Qualcomm emergency download (EDL)", "flashing mode", -1, true, true, "common knowledge"},
	{0x1782, 0x4D00, "UNISOC download mode", "flashing mode", -1, true, true, "common knowledge"},
}

var (
	regMu sync.RWMutex
	reg   *profile.Registry
)

// UseProfiles makes Lookup consult this profile registry (built-in plus the
// user's files). Until called, the built-in profiles are used.
func UseProfiles(r *profile.Registry) {
	regMu.Lock()
	reg = r
	regMu.Unlock()
}

func registry() *profile.Registry {
	regMu.RLock()
	r := reg
	regMu.RUnlock()
	if r == nil {
		r, _ = profile.Builtin()
	}
	return r
}

// Lookup returns what we know about vid:pid: flashing modes first, then the
// module profiles (their usb_modes table), then the table above for
// modules that have no profile yet.
func Lookup(vid, pid uint16) (Model, bool) {
	for _, m := range Models {
		if m.VID == vid && m.PID == pid && m.Download {
			return m, true
		}
	}
	if r := registry(); r != nil {
		if p, mode := r.LookupUSB(vid, pid); p != nil {
			m := Model{VID: vid, PID: pid, Name: p.Name, ATInterface: -1, Source: p.File}
			if mode != nil {
				m.Mode = fmt.Sprintf("%s (%d)", mode.Name, mode.Value)
				m.NoAT = mode.NoAT
				if mode.Shared != "" {
					m.Name = p.Name + " or " + mode.Shared
				}
				if mode.ATInterface != nil {
					m.ATInterface = *mode.ATInterface
				}
			}
			return m, true
		}
	}
	for _, m := range Models {
		if m.VID == vid && m.PID == pid {
			return m, true
		}
	}
	return Model{}, false
}

// IsCellularVendor reports whether vid belongs to a known module vendor.
func IsCellularVendor(vid uint16) bool {
	_, ok := Vendors[vid]
	return ok
}

// WindowsDriver returns where to get the Windows driver for a device, from
// its module profile ("" if the profile does not say).
func WindowsDriver(vid, pid uint16) string {
	r := registry()
	if r == nil {
		return ""
	}
	p, _ := r.LookupUSB(vid, pid)
	if p == nil || p.WindowsDriver == nil {
		return ""
	}
	return p.WindowsDriver.URL
}
