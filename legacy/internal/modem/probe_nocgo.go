//go:build !cgo

package modem

import (
	"time"

	"github.com/modemist/modemist/internal/usb"
)

// Probe needs libusb; builds without it (Windows) reach the AT port as a
// COM port instead.
func Probe(ctx *usb.Context, dev usb.Device, iface int, timeout time.Duration) ProbeResult {
	return ProbeResult{Interface: iface, Err: usb.ErrNoLibUSB}
}
