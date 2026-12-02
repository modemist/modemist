//go:build cgo

package modem

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/port"
	"github.com/modemist/modemist/internal/usb"
)

// ProbeResult is what happened when we sent "AT" to one interface.
type ProbeResult struct {
	Interface int
	OK        bool
	Final     string // final result code, if any
	Err       error
}

// probeOnce sends "AT" and waits for a final result code.
func probeOnce(p port.Port, timeout time.Duration) (string, error) {
	s := at.NewSession(p)
	defer s.Close()
	ctx := context.Background()
	// The first command after opening sometimes gets lost while the module
	// sets up the port, so try twice.
	var last error
	for i := 0; i < 2; i++ {
		r, err := s.Exec(ctx, "AT", timeout)
		if err == nil {
			return r.Final, nil
		}
		last = err
		if !errors.Is(err, at.ErrTimeout) {
			break
		}
	}
	return "", last
}

// Probe sends "AT" to one interface and reports whether it answered OK.
// The port is closed afterwards.
func Probe(ctx *usb.Context, dev usb.Device, iface int, timeout time.Duration) ProbeResult {
	res := ProbeResult{Interface: iface}
	p, err := port.OpenUSB(ctx, dev, iface)
	if err != nil {
		res.Err = err
		return res
	}
	res.Final, res.Err = probeOnce(p, timeout)
	res.OK = res.Final == "OK"
	return res
}

// FindAT tries the candidate interfaces of dev in order and returns the
// first one that answers "AT" with OK, opened and ready to use.
func FindAT(ctx *usb.Context, dev usb.Device, timeout time.Duration) (*port.USBPort, int, []ProbeResult, error) {
	if m, ok := Lookup(dev.VID, dev.PID); ok && m.NoAT {
		return nil, -1, nil, fmt.Errorf("%s in %s: this mode has no AT port", m.Name, m.Mode)
	}
	cands := ATCandidates(dev)
	if len(cands) == 0 {
		if HasACM(dev) {
			return nil, -1, nil, errors.New("no vendor-specific serial interface; the AT port is probably CDC ACM — use --tty /dev/cu.usbmodem… (macOS) or /dev/ttyACM… (Linux)")
		}
		return nil, -1, nil, errors.New("no interface that could be an AT port")
	}
	var results []ProbeResult
	for _, iface := range cands {
		r := Probe(ctx, dev, iface, timeout)
		results = append(results, r)
		if r.OK {
			p, err := port.OpenUSB(ctx, dev, iface)
			if err != nil {
				return nil, -1, results, err
			}
			return p, iface, results, nil
		}
	}
	return nil, -1, results, errors.New("no interface answered AT with OK")
}
