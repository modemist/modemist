package modem

import (
	"fmt"
	"sort"

	"github.com/modemist/modemist/internal/usb"
)

// Interface class codes we care about.
const (
	ClassCDC       = 0x02
	ClassCDCData   = 0x0A
	ClassVendor    = 0xFF
	SubClassACM    = 0x02
	SubClassADB    = 0x42
	ProtocolADB    = 0x01
	ProtocolQCDIAG = 0x30 // Qualcomm DIAG on Quectel/Fibocom vendor interfaces
)

// Role is our guess at what an interface is.
func Role(itf usb.Interface) string {
	switch {
	case itf.Class == ClassVendor && itf.SubClass == SubClassADB && itf.Protocol == ProtocolADB:
		return "adb"
	case itf.Class == ClassVendor && itf.SubClass == 0xFF && itf.Protocol == ProtocolQCDIAG:
		return "diag?"
	case itf.Class == ClassVendor:
		if _, _, ok := itf.BulkPair(); ok {
			return "vendor serial / net"
		}
		return "vendor"
	case itf.Class == ClassCDC && itf.SubClass == SubClassACM:
		return "cdc-acm (OS serial driver)"
	case itf.Class == ClassCDC && itf.SubClass == 0x06:
		return "cdc-ecm (network)"
	case itf.Class == ClassCDC && itf.SubClass == 0x0D:
		return "cdc-ncm (network)"
	case itf.Class == ClassCDC && itf.SubClass == 0x0E:
		return "cdc-mbim (network)"
	case itf.Class == 0xE0 && itf.SubClass == 0x01 && itf.Protocol == 0x03:
		return "rndis (network)"
	case itf.Class == 0xEF && itf.SubClass == 0x04 && itf.Protocol == 0x01:
		return "rndis (network)"
	case itf.Class == ClassCDCData:
		return "cdc-data"
	}
	return fmt.Sprintf("class %02x", itf.Class)
}

// ATCandidates returns the vendor-specific interfaces worth probing with
// "AT", best first: the documented AT interface, then other vendor serial
// interfaces in number order, DIAG last, ADB never. CDC ACM interfaces are
// owned by the OS serial driver; open them as a tty instead.
func ATCandidates(dev usb.Device) []int {
	known := -1
	if m, ok := Lookup(dev.VID, dev.PID); ok {
		known = m.ATInterface
	}
	type cand struct {
		num   int
		score int
	}
	var cs []cand
	for _, itf := range dev.Interfaces {
		if itf.Class != ClassVendor {
			continue
		}
		if itf.SubClass == SubClassADB && itf.Protocol == ProtocolADB {
			continue
		}
		if _, _, ok := itf.BulkPair(); !ok {
			continue
		}
		score := 10
		switch {
		case itf.Number == known:
			score = 0
		case itf.Protocol == ProtocolQCDIAG:
			score = 20
		case itf.SubClass == 0xFF && itf.Protocol == 0xFF:
			score = 15 // usually QMI / RMNET network on Qualcomm modules
		}
		cs = append(cs, cand{itf.Number, score})
	}
	sort.SliceStable(cs, func(i, j int) bool {
		if cs[i].score != cs[j].score {
			return cs[i].score < cs[j].score
		}
		return cs[i].num < cs[j].num
	})
	out := make([]int, len(cs))
	for i, c := range cs {
		out[i] = c.num
	}
	return out
}

// HasACM reports whether the device has a CDC ACM interface (AT may live
// there; the OS exposes it as /dev/cu.usbmodem* or /dev/ttyACM*).
func HasACM(dev usb.Device) bool {
	for _, itf := range dev.Interfaces {
		if itf.Class == ClassCDC && itf.SubClass == SubClassACM {
			return true
		}
	}
	return false
}
