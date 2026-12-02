package hostnet

import (
	"reflect"
	"testing"
)

// Trimmed `ioreg -r -c IOUSBHostDevice -l -w0` shape: a module behind a
// hub with an ECM interface, and a second module of the same model.
const sample = `+-o USB3 Gen2 Hub@08100000  <class IOUSBHostDevice, id 0x1, registered, matched, active, busy 0 (1 ms), retain 49>
  | {
  |   "idVendor" = 1452
  |   "idProduct" = 32778
  |   "USB Address" = 1
  |   "locationID" = 135266304
  | }
  +-o AppleUSB30Hub@08100000  <class AppleUSB30Hub, id 0x2, registered, matched, active, busy 0 (1 ms), retain 24>
  | +-o usb3-hub-port1@08110000  <class AppleUSB30HubPort, id 0x3, registered, matched, active, busy 0 (0 ms), retain 13>
  | | +-o RM520N-GL@08110000  <class IOUSBHostDevice, id 0x4, registered, matched, active, busy 0 (5 ms), retain 30>
  | |   | {
  | |   |   "idProduct" = 2049
  | |   |   "idVendor" = 11388
  | |   |   "USB Address" = 5
  | |   |   "locationID" = 135331840
  | |   | }
  | |   +-o IOUSBHostInterface@4  <class IOUSBHostInterface, id 0x5, registered, matched, active, busy 0 (0 ms), retain 9>
  | |   | |   "idVendor" = 11388
  | |   | +-o AppleUSBECMControl  <class AppleUSBECMControl, id 0x6, registered, matched, active, busy 0 (0 ms), retain 7>
  | |   | +-o AppleUserECM  <class AppleUserECM, id 0x7, registered, matched, active, busy 0 (0 ms), retain 9>
  | |   |   +-o en7  <class IOUserEthernetInterface, id 0x8, registered, matched, active, busy 0 (0 ms), retain 9>
  | |   |       {
  | |   |         "BSD Name" = "en7"
  | |   |       }
  | +-o usb3-hub-port2@08120000  <class AppleUSB30HubPort, id 0x9, registered, matched, active, busy 0 (0 ms), retain 13>
  |   +-o RM520N-GL@08120000  <class IOUSBHostDevice, id 0xa, registered, matched, active, busy 0 (5 ms), retain 30>
  |     | {
  |     |   "idProduct" = 2049
  |     |   "idVendor" = 11388
  |     |   "USB Address" = 6
  |     |   "locationID" = 135397376
  |     | }
  |     +-o IOUSBHostInterface@4  <class IOUSBHostInterface, id 0xb, registered, matched, active, busy 0 (0 ms), retain 9>
  |       +-o en8  <class IOUserEthernetInterface, id 0xc, registered, matched, active, busy 0 (0 ms), retain 9>
  |           {
  |             "BSD Name" = "en8"
  |           }
+-o Disk@01100000  <class IOUSBHostDevice, id 0xd, registered, matched, active, busy 0 (5 ms), retain 30>
    {
      "idVendor" = 1234
      "idProduct" = 1
      "USB Address" = 2
      "locationID" = 17825792
    }
    +-o IOMedia  <class IOMedia, id 0xe, registered, matched, active, busy 0 (0 ms), retain 9>
        {
          "BSD Name" = "disk4"
        }
`

func TestParseIOReg(t *testing.T) {
	cases := []struct {
		bus, addr int
		want      []string
	}{
		{8, 5, []string{"en7"}},
		{8, 6, []string{"en8"}},
		{8, 7, nil},
		{1, 2, nil}, // a disk is not a network interface
	}
	for _, c := range cases {
		vid, pid := uint16(0x2c7c), uint16(0x0801)
		if c.bus == 1 {
			vid, pid = 1234, 1
		}
		if got := parseIOReg(sample, c.bus, c.addr, vid, pid); !reflect.DeepEqual(got, c.want) {
			t.Errorf("%d.%d: got %v want %v", c.bus, c.addr, got, c.want)
		}
	}
	// The hub itself has no interfaces of its own (its children are devices).
	if got := parseIOReg(sample, 8, 1, 1452, 32778); got != nil {
		t.Errorf("hub: %v", got)
	}
}
