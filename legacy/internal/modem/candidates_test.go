package modem

import (
	"reflect"
	"strings"
	"testing"

	"github.com/modemist/modemist/internal/usb"
)

func bulkItf(num int, class, sub, proto uint8) usb.Interface {
	return usb.Interface{Number: num, Class: class, SubClass: sub, Protocol: proto, Endpoints: []usb.Endpoint{
		{Address: 0x81 + uint8(num), Type: usb.TransferBulk, MaxPacketSize: 512},
		{Address: 0x01 + uint8(num), Type: usb.TransferBulk, MaxPacketSize: 512},
	}}
}

func TestATCandidatesRM520N(t *testing.T) {
	// 0 DIAG, 1 GNSS, 2 AT, 3 Modem, 4 QMI (+ interrupt endpoint)
	dev := usb.Device{VID: 0x2C7C, PID: 0x0801, Interfaces: []usb.Interface{
		bulkItf(0, 0xFF, 0xFF, 0x30),
		bulkItf(1, 0xFF, 0x00, 0x00),
		bulkItf(2, 0xFF, 0x00, 0x00),
		bulkItf(3, 0xFF, 0x00, 0x00),
		bulkItf(4, 0xFF, 0xFF, 0xFF),
	}}
	got := ATCandidates(dev)
	want := []int{2, 1, 3, 4, 0} // 4 is FF/FF/FF (QMI), probed after the plain vendor ports
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %v want %v", got, want)
	}
}

func TestATCandidatesSkipsADBAndNetwork(t *testing.T) {
	// FM150 GTUSBMODE 18: 0 DIAG, 1 Modem, 2 AT, 3 Pipe, 4/5 ECM, 6 ADB
	dev := usb.Device{VID: 0x2CB7, PID: 0x0105, Interfaces: []usb.Interface{
		bulkItf(0, 0xFF, 0xFF, 0x30),
		bulkItf(1, 0xFF, 0x00, 0x00),
		bulkItf(2, 0xFF, 0x00, 0x00),
		bulkItf(3, 0xFF, 0x00, 0x00),
		{Number: 4, Class: ClassCDC, SubClass: 0x06},
		bulkItf(5, ClassCDCData, 0, 0),
		bulkItf(6, 0xFF, 0x42, 0x01),
	}}
	got := ATCandidates(dev)
	want := []int{2, 1, 3, 0}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %v want %v", got, want)
	}
}

func TestUnknownPIDProbesInOrder(t *testing.T) {
	dev := usb.Device{VID: 0x2CB7, PID: 0x0A05, Interfaces: []usb.Interface{
		bulkItf(0, 0xFF, 0x00, 0x00),
		bulkItf(2, 0xFF, 0x00, 0x00),
	}}
	if got := ATCandidates(dev); !reflect.DeepEqual(got, []int{0, 2}) {
		t.Fatalf("got %v", got)
	}
}

func TestLookupSharedID(t *testing.T) {
	// 2c7c:0125 is Quectel's EC25 ID; DJI's QDC507 can be switched to it.
	m, ok := Lookup(0x2C7C, 0x0125)
	if !ok || m.ATInterface != 2 || !strings.Contains(m.Name, " or ") {
		t.Fatalf("got %+v", m)
	}
	m, ok = Lookup(0x2CA3, 0x4006)
	if !ok || m.ATInterface != 2 || strings.Contains(m.Name, " or ") {
		t.Fatalf("DJI's own ID: got %+v", m)
	}
}
