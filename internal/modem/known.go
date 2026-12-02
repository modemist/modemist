// Package modem finds cellular modules on USB and their AT port.
package modem

// Vendors whose USB devices are cellular modules (or whose vendor-specific
// interfaces are safe to probe with "AT"). Only these are probed
// automatically; anything else needs an explicit --dev or --tty, so we never
// send AT to an Arduino or a 3D printer by accident.
var Vendors = map[uint16]string{
	0x2C7C: "Quectel",
	0x2CB7: "Fibocom",
	0x1508: "Fibocom",
	0x1E0E: "SIMCom",
	0x1BC7: "Telit",
	0x1199: "Sierra Wireless",
	0x05C6: "Qualcomm",
	0x12D1: "Huawei",
	0x19D2: "ZTE",
	0x2DEE: "MeiG",
	0x1782: "UNISOC",
}

// Model is what we know about one USB VID:PID from vendor documents.
// None of these entries have been checked on hardware yet.
type Model struct {
	VID, PID uint16
	Name     string
	Mode     string // which USB mode produces this PID
	// ATInterface is the bInterfaceNumber of the AT port, or -1 when the
	// documents do not say (probe) or the mode has none (see NoAT).
	ATInterface int
	NoAT        bool   // this mode has no dedicated AT port
	Download    bool   // flashing mode: no AT at all
	Source      string // where the numbers come from
}

const (
	srcQuectelUSB = "Quectel Linux USB Driver User Guide V3.1, table 1"
	srcFibocomFM  = "Fibocom GobiNet/RMNET Dial Guide (Linux) V1.0.8, ch. 2"
	srcFibocom650 = "Fibocom FG621 & Fx650 USB Driver Installation Guide (Windows) V1.0.0, ch. 3"
)

// Models lists the modules the project has researched (see docs).
var Models = []Model{
	// Quectel, Qualcomm X62 / X65 family. PID does not change with usbnet.
	{0x2C7C, 0x0801, "Quectel RM520N / RM530N / RG520N family", "any usbnet (0 QMI, 1 ECM, 2 MBIM, 3 RNDIS)", 2, false, false, srcQuectelUSB},
	// Quectel, Qualcomm X55. 0 DM, 1 NMEA, 2 AT, 3 Modem.
	{0x2C7C, 0x0800, "Quectel RM500Q / RM502Q / RG500Q family", "any usbnet", 2, false, false, srcQuectelUSB + "; Microsoft Update Catalog Quectel Ports 30.0.65.2 (MI_00-02)"},
	// Quectel, UNISOC UDX710. 2 DIAG, 3 Log, 4 AT, 5 Modem, 6 GNSS.
	{0x2C7C, 0x0900, "Quectel RM500U / RG500U / RG200U family", "usbnet 1 ECM / 3 RNDIS / 5 NCM", 4, false, false, srcQuectelUSB},

	// Fibocom FM150 / FG150 (Qualcomm X55). PID and AT interface change with GTUSBMODE.
	{0x2CB7, 0x0104, "Fibocom FM150 / FG150", "GTUSBMODE 32 (RMNET, default) or 17 (RMNET+ADB)", 2, false, false, srcFibocomFM},
	{0x2CB7, 0x0105, "Fibocom FM150 / FG150", "GTUSBMODE 33 (ECM) or 18 (ECM+ADB)", 2, false, false, srcFibocomFM},
	{0x2CB7, 0x0107, "Fibocom FM150 / FG150", "GTUSBMODE 20 (Modem only)", -1, true, false, srcFibocomFM},
	{0x2CB7, 0x0108, "Fibocom FM150 / FG150", "GTUSBMODE 21 (Modem + AT)", 1, false, false, srcFibocomFM},
	{0x2CB7, 0x0109, "Fibocom FM150 / FG150", "GTUSBMODE 22 (RMNET)", 1, false, false, srcFibocomFM},
	{0x2CB7, 0x010A, "Fibocom FM150 / FG150", "GTUSBMODE 23 (ECM)", 1, false, false, srcFibocomFM},
	{0x2CB7, 0x010F, "Fibocom FM150 / FG150", "GTUSBMODE 28 (MBIM only)", -1, true, false, srcFibocomFM},
	{0x2CB7, 0x0110, "Fibocom FM150 / FG150", "GTUSBMODE 29 (MBIM)", 2, false, false, srcFibocomFM},
	{0x2CB7, 0x0111, "Fibocom FM150 / FG150", "GTUSBMODE 30 (MBIM)", 4, false, false, srcFibocomFM},

	// Fibocom FM650 / FG650 (UNISOC UDX710). Every mode has an AT port; the
	// interface number is not documented, so it is probed.
	{0x2CB7, 0x0A04, "Fibocom FM650 / FG650", "GTUSBMODE 34 (ECM) or 35 (ECM+ADB)", -1, false, false, srcFibocom650},
	{0x2CB7, 0x0A05, "Fibocom FM650 / FG650", "GTUSBMODE 36 (NCM, default) or 37 (NCM+ADB)", -1, false, false, srcFibocom650},
	{0x2CB7, 0x0A06, "Fibocom FM650 / FG650", "GTUSBMODE 38 (RNDIS) or 39 (RNDIS+ADB)", -1, false, false, srcFibocom650},
	{0x2CB7, 0x0A07, "Fibocom FM650 / FG650", "GTUSBMODE 40/41 (MBIM, PID inferred)", -1, false, false, "inferred from " + srcFibocom650},

	// Flashing modes.
	{0x05C6, 0x9008, "Qualcomm emergency download (EDL)", "flashing mode", -1, true, true, "common knowledge"},
	{0x1782, 0x4D00, "UNISOC download mode", "flashing mode", -1, true, true, "common knowledge"},
}

// Lookup returns what we know about vid:pid.
func Lookup(vid, pid uint16) (Model, bool) {
	for _, m := range Models {
		if m.VID == vid && m.PID == pid {
			return m, true
		}
	}
	return Model{}, false
}

// IsCellularVendor reports whether vid belongs to a known module vendor.
func IsCellularVendor(vid uint16) bool {
	_, ok := Vendors[vid]
	return ok
}
