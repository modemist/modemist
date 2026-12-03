//go:build windows

package device

import (
	"errors"
	"fmt"
	"io"
	"strings"

	"golang.org/x/sys/windows"
	"golang.org/x/sys/windows/registry"

	"github.com/modemist/modemist/internal/port"
)

// Scan implements Scanner.
func (s *COMScanner) Scan() ([]Candidate, error) {
	ifaces, err := usbInterfaces()
	if err != nil {
		return nil, err
	}
	return s.candidates(ifaces), nil
}

// Open implements Scanner.
func (s *COMScanner) Open(c Candidate) (io.ReadWriteCloser, Info, error) {
	s.mu.Lock()
	cp, ok := s.ports[c.Key]
	s.mu.Unlock()
	if !ok {
		return nil, Info{}, ErrNotFound
	}
	p, err := port.OpenTTY(cp.name)
	if err != nil {
		return nil, Info{}, err
	}
	return p, Info{Port: p.Name(), VID: cp.vid, PID: cp.pid, Key: cp.name, Name: c.Name, Mode: c.Mode}, nil
}

// openDefault (no --tty): the only module's AT COM port, or --dev VID:PID.
func openDefault(t Target) (port.Port, Info, error) {
	s := &COMScanner{Dev: t.Dev}
	cands, err := s.Scan()
	if err != nil {
		return nil, Info{}, err
	}
	var usable []Candidate
	var why []string
	for _, c := range cands {
		if c.NoAT {
			why = append(why, c.Reason)
			continue
		}
		usable = append(usable, c)
	}
	switch len(usable) {
	case 0:
		if len(why) > 0 {
			return nil, Info{}, errors.New(strings.Join(why, "; "))
		}
		return nil, Info{}, ErrNotFound
	case 1:
		rw, info, err := s.Open(usable[0])
		if err != nil {
			return nil, info, err
		}
		return rw.(port.Port), info, nil
	}
	var names []string
	for _, c := range usable {
		names = append(names, fmt.Sprintf("%s (%04x:%04x)", c.Key, c.VID, c.PID))
	}
	return nil, Info{}, fmt.Errorf("several modules found: %s; pick one with --tty COMx", strings.Join(names, ", "))
}

// usbInterfaces lists the present USB devices and interfaces with the COM
// port that belongs to each (from the device's registry key, PortName).
func usbInterfaces() ([]usbIface, error) {
	set, err := windows.SetupDiGetClassDevsEx(nil, "USB", 0, windows.DIGCF_PRESENT|windows.DIGCF_ALLCLASSES, 0, "")
	if err != nil {
		return nil, err
	}
	defer set.Close()
	var out []usbIface
	for i := 0; ; i++ {
		data, err := set.EnumDeviceInfo(i)
		if errors.Is(err, windows.ERROR_NO_MORE_ITEMS) {
			break
		}
		if err != nil {
			continue
		}
		id, err := set.DeviceInstanceID(data)
		if err != nil {
			continue
		}
		f, ok := parseInstanceID(id)
		if !ok {
			continue
		}
		if h, err := set.OpenDevRegKey(data, windows.DICS_FLAG_GLOBAL, 0, windows.DIREG_DEV, windows.KEY_READ); err == nil {
			k := registry.Key(h)
			if name, _, err := k.GetStringValue("PortName"); err == nil && strings.HasPrefix(strings.ToUpper(name), "COM") {
				f.port = name
			}
			k.Close()
		}
		out = append(out, f)
	}
	return out, nil
}
