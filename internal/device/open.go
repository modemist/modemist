//go:build cgo

package device

import (
	"errors"
	"fmt"
	"io"
	"os"
	"strings"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/modem"
	"github.com/modemist/modemist/internal/port"
	"github.com/modemist/modemist/internal/usb"
)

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

// matchSel reports whether a device matches a --dev selector.
func matchSel(d usb.Device, sel string) bool {
	return d.Key() == sel || fmt.Sprintf("%d.%d", d.Bus, d.Address) == sel ||
		strings.EqualFold(fmt.Sprintf("%04x:%04x", d.VID, d.PID), sel)
}

// Pick chooses a device: the one matching sel, or the only known module.
func Pick(devs []usb.Device, sel string) (usb.Device, error) {
	if sel != "" {
		var matches []usb.Device
		for _, d := range devs {
			if matchSel(d, sel) {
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

// USBScanner finds modules on USB for the hub.
type USBScanner struct {
	Ctx *usb.Context
	// Dev limits scanning to devices matching this selector (VID:PID or
	// BUS.ADDR, any vendor); empty = every device of a known module vendor.
	Dev          string
	Iface        int // AT interface number; -1 = probe
	ProbeTimeout time.Duration

	mu   sync.Mutex
	seen map[string]usb.Device
}

// Scan implements Scanner. It runs every few seconds while modules are in
// use, so it reads only the descriptors libusb caches and never opens a
// device (no string descriptors).
func (u *USBScanner) Scan() ([]Candidate, error) {
	devs, err := u.Ctx.List(nil)
	if err != nil {
		return nil, err
	}
	seen := map[string]usb.Device{}
	var out []Candidate
	for _, d := range devs {
		if u.Dev != "" && !matchSel(d, u.Dev) || u.Dev == "" && !modem.IsCellularVendor(d.VID) {
			continue
		}
		c := Candidate{Key: d.Key(), VID: d.VID, PID: d.PID}
		if m, ok := modem.Lookup(d.VID, d.PID); ok {
			c.Name, c.Mode = m.Name, m.Mode
			switch {
			case m.Download:
				c.NoAT, c.Reason = true, "flashing mode: no AT port"
			case m.NoAT && u.Iface < 0:
				c.NoAT, c.Reason = true, "this USB mode has no AT port"
			}
		} else if v, ok := modem.Vendors[d.VID]; ok {
			c.Name = v
		}
		seen[c.Key] = d
		out = append(out, c)
	}
	u.mu.Lock()
	u.seen = seen
	u.mu.Unlock()
	return out, nil
}

// Open implements Scanner: it probes for the AT port (or opens Iface).
func (u *USBScanner) Open(c Candidate) (io.ReadWriteCloser, Info, error) {
	u.mu.Lock()
	dev, ok := u.seen[c.Key]
	u.mu.Unlock()
	if !ok {
		return nil, Info{}, ErrNotFound
	}
	info := Info{VID: dev.VID, PID: dev.PID, Key: dev.Key(), Name: c.Name, Mode: c.Mode}
	var (
		p   *port.USBPort
		err error
	)
	if u.Iface >= 0 {
		p, err = port.OpenUSB(u.Ctx, dev, u.Iface)
	} else {
		timeout := u.ProbeTimeout
		if timeout <= 0 {
			timeout = 1500 * time.Millisecond
		}
		p, _, _, err = modem.FindAT(u.Ctx, dev, timeout)
	}
	if err != nil {
		return nil, info, fmt.Errorf("%04x:%04x: %w", dev.VID, dev.PID, err)
	}
	info.Port = p.Name()
	return p, info, nil
}

// TTYScanner offers one serial device (--tty) to the hub.
type TTYScanner struct{ Path string }

// Scan implements Scanner.
func (t TTYScanner) Scan() ([]Candidate, error) {
	if _, err := os.Stat(t.Path); err != nil {
		return nil, nil
	}
	return []Candidate{{Key: "tty:" + t.Path, Name: "serial port"}}, nil
}

// Open implements Scanner.
func (t TTYScanner) Open(c Candidate) (io.ReadWriteCloser, Info, error) {
	p, err := port.OpenTTY(t.Path)
	if err != nil {
		return nil, Info{}, err
	}
	return p, Info{Port: p.Name()}, nil
}
