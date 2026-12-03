//go:build !cgo && !windows

package device

import (
	"github.com/modemist/modemist/internal/port"
	"github.com/modemist/modemist/internal/usb"
)

func openDefault(t Target) (port.Port, Info, error) { return nil, Info{}, usb.ErrNoLibUSB }
