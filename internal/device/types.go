// Package device opens a module's AT port and keeps a live, parsed view of
// the module for the server and the CLI.
//
// Opening USB devices (open.go) needs cgo and libusb; everything else builds
// without cgo, so the same manager runs inside a module or on Android where
// the AT port is reached another way.
package device

import "errors"

// Target says which port to open.
type Target struct {
	TTY   string // serial device path; if set, USB is not used
	Dev   string // "VID:PID" or "BUS.ADDR"; empty = the only known module
	Iface int    // USB interface number; -1 = probe
}

// Info describes what was opened.
type Info struct {
	Port string `json:"port"`
	VID  uint16 `json:"vid,omitempty"`
	PID  uint16 `json:"pid,omitempty"`
	Key  string `json:"key,omitempty"`  // BUS.ADDR
	Name string `json:"name,omitempty"` // from the built-in table
	Mode string `json:"mode,omitempty"`
}

// ErrNotFound means no module is plugged in (or none matches Target.Dev).
var ErrNotFound = errors.New("no cellular module found")
