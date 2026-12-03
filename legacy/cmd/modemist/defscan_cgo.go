//go:build cgo

package main

import (
	"time"

	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/usb"
)

// defaultScanner finds modules on USB through libusb (macOS, Linux).
func defaultScanner(f deviceFlags) (device.Scanner, func(), error) {
	ctx, err := usb.NewContext()
	if err != nil {
		return nil, nil, err
	}
	return &device.USBScanner{Ctx: ctx, Dev: *f.dev, Iface: *f.iface, ProbeTimeout: 1500 * time.Millisecond}, ctx.Close, nil
}

// listPlatform: libusb builds use the USB listing in cmdList.
func listPlatform() (bool, error) { return false, nil }
