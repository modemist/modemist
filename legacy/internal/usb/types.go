package usb

import (
	"errors"
	"fmt"
)

// Plain types, shared by the libusb build (usb.go) and builds without
// libusb (nocgo.go: Windows uses COM ports instead).

// ErrNoLibUSB: this build has no libusb (Windows builds reach modules
// through COM ports; elsewhere build with cgo).
var ErrNoLibUSB = errors.New("usb: this build has no libusb; use --tty (a serial port, COMx on Windows)")

// ErrTimeout is returned (wrapped) when a transfer times out.
var ErrTimeout = errors.New("usb: timeout")

// ErrNoDevice is returned (wrapped) when the device has gone away.
var ErrNoDevice = errors.New("usb: no device (unplugged?)")

// Endpoint transfer types.
const (
	TransferControl     = 0
	TransferIsochronous = 1
	TransferBulk        = 2
	TransferInterrupt   = 3
)

// Endpoint describes one endpoint of an interface.
type Endpoint struct {
	Address       uint8 // bit 7 set = IN
	Type          int   // TransferBulk, TransferInterrupt, ...
	MaxPacketSize int
}

// IsIn reports whether the endpoint is device-to-host.
func (e Endpoint) IsIn() bool { return e.Address&0x80 != 0 }

// Interface describes one interface (alternate setting 0 unless noted).
type Interface struct {
	Number    int
	Alt       int
	Class     uint8
	SubClass  uint8
	Protocol  uint8
	Endpoints []Endpoint
}

// BulkPair returns the first bulk IN and bulk OUT endpoints, if both exist.
func (i Interface) BulkPair() (in, out Endpoint, ok bool) {
	var haveIn, haveOut bool
	for _, e := range i.Endpoints {
		if e.Type != TransferBulk {
			continue
		}
		if e.IsIn() && !haveIn {
			in, haveIn = e, true
		}
		if !e.IsIn() && !haveOut {
			out, haveOut = e, true
		}
	}
	return in, out, haveIn && haveOut
}

// Device describes one USB device as seen by libusb.
type Device struct {
	Bus          int
	Address      int
	Ports        []int // port path from the root hub
	VID          uint16
	PID          uint16
	Class        uint8
	Speed        int // libusb_speed value
	Manufacturer string
	Product      string
	Serial       string
	Interfaces   []Interface
}

// Key identifies a device for the lifetime of its connection.
func (d Device) Key() string { return fmt.Sprintf("%03d.%03d", d.Bus, d.Address) }
