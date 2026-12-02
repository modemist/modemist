//go:build cgo

// Package device opens a module's AT port and keeps a live, parsed view of
// the module for the server and the CLI.
package device

import (
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/modemist/modemist/internal/modem"
	"github.com/modemist/modemist/internal/port"
	"github.com/modemist/modemist/internal/usb"
)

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

// Open opens the AT port described by t. ctx may be nil when t.TTY is set.
func Open(ctx *usb.Context, t Target, probeTimeout time.Duration) (port.Port, Info, error) {
	if t.TTY != "" {
		p, err := port.OpenTTY(t.TTY)
		if err != nil {
			return nil, Info{}, err
		}
		return p, Info{Port: p.Name()}, nil
	}
	if ctx == nil {
		return nil, Info{}, errors.New("device: no USB context")
	}
	devs, err := ctx.List(func(vid, pid uint16) bool { return modem.IsCellularVendor(vid) })
	if err != nil {
		return nil, Info{}, err
	}
	dev, err := Pick(devs, t.Dev)
	if err != nil {
		return nil, Info{}, err
	}
	info := Info{VID: dev.VID, PID: dev.PID, Key: dev.Key()}
	if m, ok := modem.Lookup(dev.VID, dev.PID); ok {
		info.Name, info.Mode = m.Name, m.Mode
	} else if v, ok := modem.Vendors[dev.VID]; ok {
		info.Name = v
	}
	var p *port.USBPort
	if t.Iface >= 0 {
		p, err = port.OpenUSB(ctx, dev, t.Iface)
	} else {
		p, _, _, err = modem.FindAT(ctx, dev, probeTimeout)
	}
	if err != nil {
		return nil, info, fmt.Errorf("%04x:%04x: %w", dev.VID, dev.PID, err)
	}
	info.Port = p.Name()
	return p, info, nil
}

// Pick chooses a device: the one matching sel, or the only known module.
func Pick(devs []usb.Device, sel string) (usb.Device, error) {
	if sel != "" {
		var matches []usb.Device
		for _, d := range devs {
			if d.Key() == sel || fmt.Sprintf("%d.%d", d.Bus, d.Address) == sel ||
				strings.EqualFold(fmt.Sprintf("%04x:%04x", d.VID, d.PID), sel) {
				matches = append(matches, d)
			}
		}
		switch len(matches) {
		case 0:
			return usb.Device{}, fmt.Errorf("%w matching %q (see `modemist list --all`)", ErrNotFound, sel)
		case 1:
			return matches[0], nil
		}
		return usb.Device{}, fmt.Errorf("%d devices match %q; use BUS.ADDR from `modemist list`", len(matches), sel)
	}
	var cell []usb.Device
	for _, d := range devs {
		if modem.IsCellularVendor(d.VID) {
			cell = append(cell, d)
		}
	}
	switch len(cell) {
	case 0:
		return usb.Device{}, ErrNotFound
	case 1:
		return cell[0], nil
	}
	var keys []string
	for _, d := range cell {
		keys = append(keys, fmt.Sprintf("%s (%04x:%04x)", d.Key(), d.VID, d.PID))
	}
	return usb.Device{}, fmt.Errorf("several modules found: %s; pick one with --dev", strings.Join(keys, ", "))
}
