//go:build cgo

package port

import (
	"errors"
	"fmt"
	"io"
	"sync"
	"sync/atomic"
	"time"

	"github.com/modemist/modemist/internal/usb"
)

// pollInterval bounds how long Close waits for an in-flight bulk read.
const pollInterval = 200 * time.Millisecond

// USBPort talks to one vendor-specific (class 0xFF) interface through libusb.
// That is how the AT port of most Qualcomm / UNISOC based modules looks: the
// OS has no driver for it, so we can claim it from user space.
type USBPort struct {
	name  string
	h     *usb.Handle
	iface int
	in    usb.Endpoint
	out   usb.Endpoint

	readMu  sync.Mutex
	writeMu sync.Mutex
	pending []byte
	buf     []byte
	closed  atomic.Bool
	once    sync.Once
}

// OpenUSB opens dev, claims interface iface and asserts DTR/RTS on it.
func OpenUSB(ctx *usb.Context, dev usb.Device, iface int) (*USBPort, error) {
	var itf *usb.Interface
	for i := range dev.Interfaces {
		if dev.Interfaces[i].Number == iface {
			itf = &dev.Interfaces[i]
			break
		}
	}
	if itf == nil {
		return nil, fmt.Errorf("device %04x:%04x has no interface %d", dev.VID, dev.PID, iface)
	}
	in, out, ok := itf.BulkPair()
	if !ok {
		return nil, fmt.Errorf("interface %d has no bulk IN/OUT pair", iface)
	}
	h, err := ctx.Open(dev.Bus, dev.Address)
	if err != nil {
		return nil, err
	}
	if err := h.Claim(iface); err != nil {
		h.Close()
		return nil, fmt.Errorf("%w (is another program using this port?)", err)
	}
	p := &USBPort{
		name:  fmt.Sprintf("usb:%04x:%04x@%s#%d", dev.VID, dev.PID, dev.Key(), iface),
		h:     h,
		iface: iface,
		in:    in,
		out:   out,
		buf:   make([]byte, 16*1024),
	}
	// SET_CONTROL_LINE_STATE(DTR|RTS) on the interface, the way Linux's
	// usb_wwan / option driver does when a tty is opened. Some modules only
	// send URCs once DTR is up. Errors are ignored: not every port needs it.
	_, _ = h.Control(0x21, 0x22, 0x0003, uint16(iface), nil, time.Second)
	return p, nil
}

// Name identifies the port, e.g. "usb:2c7c:0801@001.004#2".
func (p *USBPort) Name() string { return p.name }

// Read blocks until data arrives, the port is closed, or the device is gone.
func (p *USBPort) Read(b []byte) (int, error) {
	p.readMu.Lock()
	defer p.readMu.Unlock()
	for {
		if len(p.pending) > 0 {
			n := copy(b, p.pending)
			p.pending = p.pending[n:]
			return n, nil
		}
		if p.closed.Load() {
			return 0, io.EOF
		}
		n, err := p.h.Bulk(p.in.Address, p.buf, pollInterval)
		if n > 0 {
			p.pending = p.buf[:n]
			continue
		}
		if errors.Is(err, usb.ErrTimeout) {
			continue
		}
		if err != nil {
			if p.closed.Load() {
				return 0, io.EOF
			}
			return 0, err
		}
	}
}

// Write sends b. AT traffic is small; we still loop for partial writes.
func (p *USBPort) Write(b []byte) (int, error) {
	p.writeMu.Lock()
	defer p.writeMu.Unlock()
	if p.closed.Load() {
		return 0, io.ErrClosedPipe
	}
	total := 0
	for total < len(b) {
		n, err := p.h.Bulk(p.out.Address, b[total:], 5*time.Second)
		total += n
		if err != nil {
			return total, err
		}
	}
	// A transfer that is an exact multiple of the max packet size needs a
	// zero-length packet so the device sees the end of it.
	if mps := p.out.MaxPacketSize; mps > 0 && len(b)%mps == 0 {
		_, _ = p.h.Bulk(p.out.Address, []byte{}, time.Second)
	}
	return total, nil
}

// Close drops DTR, releases the interface and closes the device handle.
func (p *USBPort) Close() error {
	p.once.Do(func() {
		p.closed.Store(true)
		// Wait for an in-flight bulk read (at most pollInterval) and writes.
		p.readMu.Lock()
		p.writeMu.Lock()
		_, _ = p.h.Control(0x21, 0x22, 0x0000, uint16(p.iface), nil, time.Second)
		_ = p.h.Release(p.iface)
		p.h.Close()
		p.writeMu.Unlock()
		p.readMu.Unlock()
	})
	return nil
}
