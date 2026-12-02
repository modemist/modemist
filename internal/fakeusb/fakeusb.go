// Package fakeusb pretends to be a USB bus with fake modules on it, for
// the hub's tests and for `modemist serve --fake N` (developing the web UI
// and the setup wizard without hardware). Modules can be unplugged and
// plugged in again under a new address, as a reboot does.
package fakeusb

import (
	"fmt"
	"io"
	"net"
	"sort"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/fakemodem"
)

// Bus implements device.Scanner.
type Bus struct {
	mu      sync.Mutex
	devs    map[string]*dev
	failing map[string]error
	next    int // next USB address
}

type dev struct {
	cand  device.Candidate
	modem *fakemodem.Modem
	conns []net.Conn
}

// New returns an empty bus.
func New() *Bus {
	return &Bus{devs: map[string]*dev{}, failing: map[string]error{}, next: 4}
}

// Plug adds a module at the next free address and returns its key.
func (b *Bus) Plug(m *fakemodem.Modem) string {
	b.mu.Lock()
	key := fmt.Sprintf("001.%03d", b.next)
	b.next++
	b.mu.Unlock()
	b.PlugAt(key, m)
	return key
}

// PlugAt adds a module under a given key.
func (b *Bus) PlugAt(key string, m *fakemodem.Modem) {
	b.mu.Lock()
	defer b.mu.Unlock()
	b.devs[key] = &dev{cand: device.Candidate{Key: key, VID: 0x2c7c, PID: 0x0801, Name: "Fake RM520N"}, modem: m}
}

// PlugCandidate adds a device that has no fake modem behind it (e.g. one in
// flashing mode).
func (b *Bus) PlugCandidate(c device.Candidate) {
	b.mu.Lock()
	defer b.mu.Unlock()
	b.devs[c.Key] = &dev{cand: c}
}

// Unplug removes a device and breaks its open connections.
func (b *Bus) Unplug(key string) *fakemodem.Modem {
	b.mu.Lock()
	defer b.mu.Unlock()
	d := b.devs[key]
	if d == nil {
		return nil
	}
	for _, c := range d.conns {
		c.Close()
	}
	delete(b.devs, key)
	return d.modem
}

// Fail makes opening a key fail (nil clears it), as when another program
// holds the port.
func (b *Bus) Fail(key string, err error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if err == nil {
		delete(b.failing, key)
	} else {
		b.failing[key] = err
	}
}

// RebootOnCommand makes the modem's restart commands (AT+CFUN=1,1 and
// AT+CFUN=15) unplug it and plug it in again under a new address after
// downtime, keeping its settings, like a real module on USB.
func (b *Bus) RebootOnCommand(m *fakemodem.Modem, downtime time.Duration) {
	m.OnReboot(func() {
		b.mu.Lock()
		key := ""
		for k, d := range b.devs {
			if d.modem == m {
				key = k
			}
		}
		b.mu.Unlock()
		if key == "" {
			return
		}
		go func() {
			time.Sleep(50 * time.Millisecond) // let the OK go out first
			b.Unplug(key)
			time.Sleep(downtime)
			m.Boot()
			b.Plug(m)
		}()
	})
}

// Scan implements device.Scanner.
func (b *Bus) Scan() ([]device.Candidate, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	var out []device.Candidate
	for _, d := range b.devs {
		out = append(out, d.cand)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Key < out[j].Key })
	return out, nil
}

// Open implements device.Scanner.
func (b *Bus) Open(c device.Candidate) (io.ReadWriteCloser, device.Info, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if err := b.failing[c.Key]; err != nil {
		return nil, device.Info{}, err
	}
	d := b.devs[c.Key]
	if d == nil || d.modem == nil {
		return nil, device.Info{}, device.ErrNotFound
	}
	x, y := net.Pipe()
	d.conns = append(d.conns, y)
	go d.modem.Serve(y)
	return x, device.Info{Port: "fake:" + c.Key, VID: c.VID, PID: c.PID, Key: c.Key, Name: c.Name}, nil
}

// WithIMEI returns a fake RM520N with this IMEI.
func WithIMEI(imei string) *fakemodem.Modem {
	m := fakemodem.New()
	m.Set("AT+CGSN", imei, "OK")
	return m
}
