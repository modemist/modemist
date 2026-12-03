//go:build !cgo && !windows

package main

import (
	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/usb"
)

// defaultScanner: no libusb in this build; only --tty works.
func defaultScanner(f deviceFlags) (device.Scanner, func(), error) {
	return nil, nil, usb.ErrNoLibUSB
}

func listPlatform() (bool, error) { return false, nil }
