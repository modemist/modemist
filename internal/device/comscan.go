package device

import (
	"fmt"
	"sort"
	"strings"
	"sync"

	"github.com/modemist/modemist/internal/modem"
)

// The Windows scanner's logic that needs no Windows API (testable anywhere).

// COMScanner finds modules on Windows. There is no libusb here: the AT
// port is reached through the COM port the vendor's driver creates for
// the module's AT interface. When the module is plugged in but that
// interface has no COM port, the driver is missing; the candidate says so
// and where to get it (12-02: drivers are not bundled, the app links).
type COMScanner struct {
	Dev string // only this VID:PID; empty = every known module vendor

	mu    sync.Mutex
	ports map[string]comPort
}

type comPort struct {
	name     string // COM5
	vid, pid uint16
	mi       int
}

// candidates turns the present USB interfaces into hub candidates (split
// out so it can be tested without Windows).
func (s *COMScanner) candidates(ifaces []usbIface) []Candidate {
	byDev := map[string][]usbIface{}
	for _, f := range ifaces {
		if s.Dev != "" && !strings.EqualFold(fmt.Sprintf("%04x:%04x", f.vid, f.pid), s.Dev) {
			continue
		}
		if s.Dev == "" && !modem.IsCellularVendor(f.vid) {
			continue
		}
		byDev[f.parent] = append(byDev[f.parent], f)
	}
	ports := map[string]comPort{}
	var out []Candidate
	for parent, fs := range byDev {
		sort.Slice(fs, func(i, j int) bool { return fs[i].mi < fs[j].mi })
		vid, pid := fs[0].vid, fs[0].pid
		c := Candidate{VID: vid, PID: pid}
		atIface := -1
		if m, ok := modem.Lookup(vid, pid); ok {
			c.Name, c.Mode = m.Name, m.Mode
			atIface = m.ATInterface
			if m.Download || m.NoAT {
				c.Key, c.NoAT, c.Reason = "usb:"+parent, true, "no AT port in this mode"
				out = append(out, c)
				continue
			}
		} else if v, ok := modem.Vendors[vid]; ok {
			c.Name = v
		}
		offered := 0
		for _, f := range fs {
			if f.port == "" || (atIface >= 0 && f.mi != atIface) {
				continue
			}
			cc := c
			cc.Key = f.port
			ports[f.port] = comPort{name: f.port, vid: vid, pid: pid, mi: f.mi}
			out = append(out, cc)
			offered++
		}
		if offered == 0 {
			c.Key, c.NoAT = "usb:"+parent, true
			c.Reason = "the AT port has no driver (no COM port)"
			if atIface >= 0 {
				c.Reason = fmt.Sprintf("interface %d (the AT port) has no driver (no COM port)", atIface)
			}
			if url := modem.WindowsDriver(vid, pid); url != "" {
				c.Reason += "; install the vendor's USB driver: " + url
			} else {
				c.Reason += "; install the vendor's USB serial driver"
			}
			out = append(out, c)
		}
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Key < out[j].Key })
	s.mu.Lock()
	s.ports = ports
	s.mu.Unlock()
	return out
}

// usbIface is one present USB interface (or a single-interface device).
type usbIface struct {
	vid, pid uint16
	mi       int    // interface number; -1 = not a composite child
	parent   string // groups the interfaces of one device
	port     string // "COM5", or "" when no COM port belongs to it
}

// parseInstanceID reads "USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002".
func parseInstanceID(id string) (f usbIface, ok bool) {
	parts := strings.Split(strings.ToUpper(id), `\`)
	if len(parts) < 3 || parts[0] != "USB" {
		return f, false
	}
	f.mi = -1
	for _, kv := range strings.Split(parts[1], "&") {
		var v int
		switch {
		case strings.HasPrefix(kv, "VID_"):
			if _, err := fmt.Sscanf(kv[4:], "%x", &v); err != nil {
				return f, false
			}
			f.vid = uint16(v)
		case strings.HasPrefix(kv, "PID_"):
			if _, err := fmt.Sscanf(kv[4:], "%x", &v); err != nil {
				return f, false
			}
			f.pid = uint16(v)
		case strings.HasPrefix(kv, "MI_"):
			if _, err := fmt.Sscanf(kv[3:], "%x", &v); err != nil {
				return f, false
			}
			f.mi = v
		}
	}
	if f.vid == 0 {
		return f, false
	}
	// Interfaces of one device share the instance path minus the last
	// "&nnnn" (the interface's own number).
	inst := parts[2]
	if f.mi >= 0 {
		if i := strings.LastIndex(inst, "&"); i > 0 {
			inst = inst[:i]
		}
	}
	f.parent = fmt.Sprintf("%04X:%04X/%s", f.vid, f.pid, inst)
	return f, true
}
