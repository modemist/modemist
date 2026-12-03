//go:build !cgo

package device

import (
	"time"

	"github.com/modemist/modemist/internal/port"
	"github.com/modemist/modemist/internal/usb"
)

// Open opens the AT port described by t. Without libusb only serial ports
// work: --tty, or on Windows the module's COM port, found by its VID / PID.
func Open(ctx *usb.Context, t Target, probeTimeout time.Duration) (port.Port, Info, error) {
	if t.TTY != "" {
		p, err := port.OpenTTY(t.TTY)
		if err != nil {
			return nil, Info{}, err
		}
		return p, Info{Port: p.Name()}, nil
	}
	return openDefault(t)
}
