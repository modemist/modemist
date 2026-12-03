package device

import "testing"

func TestParseInstanceID(t *testing.T) {
	f, ok := parseInstanceID(`USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002`)
	if !ok || f.vid != 0x2c7c || f.pid != 0x0801 || f.mi != 2 || f.parent != "2C7C:0801/6&2A9E1B&0" {
		t.Fatalf("%+v %v", f, ok)
	}
	g, _ := parseInstanceID(`USB\VID_2C7C&PID_0801&MI_04\6&2A9E1B&0&0004`)
	if g.parent != f.parent {
		t.Fatalf("interfaces of one device: %q vs %q", g.parent, f.parent)
	}
	if d, ok := parseInstanceID(`USB\VID_2C7C&PID_0801\8C1A2B3C`); !ok || d.mi != -1 {
		t.Fatalf("parent device %+v", d)
	}
	if _, ok := parseInstanceID(`PCI\VEN_8086&DEV_1234\3&11583659&0&00`); ok {
		t.Fatal("not USB")
	}
}

func TestCOMCandidates(t *testing.T) {
	s := &COMScanner{}
	rm := func(mi int, port, inst string) usbIface {
		return usbIface{vid: 0x2c7c, pid: 0x0801, mi: mi, port: port, parent: "2C7C:0801/" + inst}
	}
	got := s.candidates([]usbIface{
		// module A with the Quectel driver: AT port (interface 2) is COM7
		rm(0, "COM5", "A"), rm(1, "COM6", "A"), rm(2, "COM7", "A"), rm(3, "COM8", "A"), rm(4, "", "A"),
		// module B without the driver: no COM ports at all
		rm(0, "", "B"), rm(2, "", "B"),
		// a mouse
		{vid: 0x046d, pid: 0xc52b, mi: 0, parent: "046D:C52B/X"},
	})
	if len(got) != 2 {
		t.Fatalf("%+v", got)
	}
	if got[0].Key != "COM7" || got[0].NoAT {
		t.Errorf("module A: %+v", got[0])
	}
	if !got[1].NoAT || got[1].Key != "usb:2C7C:0801/B" || got[1].Reason == "" {
		t.Errorf("module B: %+v", got[1])
	}
	if _, ok := s.ports["COM7"]; !ok || len(s.ports) != 1 {
		t.Errorf("ports %+v", s.ports)
	}
}
