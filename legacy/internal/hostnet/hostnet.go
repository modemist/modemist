// Package hostnet finds the network interfaces this computer made for a
// USB device (the module's ECM / NCM / RNDIS / MBIM interface), so the
// setup wizard can say whether one appeared and got an address. It matches
// by USB bus and address, which tells apart two modules of the same model.
package hostnet

import (
	"errors"
	"net"
	"strings"
)

// NIC is one network interface.
type NIC struct {
	Name string   `json:"name"`
	Up   bool     `json:"up"`
	IPv4 []string `json:"ipv4,omitempty"` // without link-local 169.254.x.x
	IPv6 []string `json:"ipv6,omitempty"` // global ones only
}

// HasAddress reports whether the interface got a usable address.
func (n NIC) HasAddress() bool { return len(n.IPv4) > 0 || len(n.IPv6) > 0 }

// ErrUnsupported means this system's lookup is not written yet.
var ErrUnsupported = errors.New("finding a USB device's network interface is not supported on this system yet")

// ForUSB lists the interfaces of the USB device at bus / address.
func ForUSB(bus, addr int, vid, pid uint16) ([]NIC, error) {
	names, err := namesForUSB(bus, addr, vid, pid)
	if err != nil {
		return nil, err
	}
	var out []NIC
	for _, n := range names {
		out = append(out, describe(n))
	}
	return out, nil
}

func describe(name string) NIC {
	nic := NIC{Name: name}
	ifc, err := net.InterfaceByName(name)
	if err != nil {
		return nic
	}
	nic.Up = ifc.Flags&net.FlagUp != 0
	addrs, _ := ifc.Addrs()
	for _, a := range addrs {
		ipn, ok := a.(*net.IPNet)
		if !ok {
			continue
		}
		switch ip := ipn.IP; {
		case ip.To4() != nil && !ip.IsLinkLocalUnicast():
			nic.IPv4 = append(nic.IPv4, ip.String())
		case ip.To4() == nil && ip.IsGlobalUnicast():
			nic.IPv6 = append(nic.IPv6, ip.String())
		}
	}
	return nic
}

// isNetName keeps interface names and drops disks ("disk4") and the like.
func isNetName(s string) bool {
	for _, p := range []string{"en", "eth", "usb", "wwan", "rmnet", "wwp", "enx"} {
		if strings.HasPrefix(s, p) {
			return true
		}
	}
	return false
}
