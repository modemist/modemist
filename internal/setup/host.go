package setup

import (
	"os"
	"runtime"
	"slices"
)

// Host is the computer Modemist runs on, as far as USB network modes go:
// which interface types its own drivers handle without installing anything.
type Host struct {
	Kind   string   `json:"kind"`   // macos, windows11, windows10, linux, android, openwrt
	Name   string   `json:"name"`   // for people
	Prefer string   `json:"prefer"` // the key in a profile's usb_prefer
	Nets   []string `json:"nets"`   // usable USB network types (usb_modes net values)
}

// hosts is plan §3.4: what each system's own drivers can use.
var hosts = map[string]Host{
	"macos":     {Kind: "macos", Name: "macOS", Prefer: "macos", Nets: []string{"ecm", "ncm"}},
	"windows11": {Kind: "windows11", Name: "Windows 11", Prefer: "windows", Nets: []string{"ncm", "mbim"}},
	"windows10": {Kind: "windows10", Name: "Windows 10", Prefer: "windows", Nets: []string{"mbim", "rndis"}},
	"linux":     {Kind: "linux", Name: "Linux", Prefer: "linux", Nets: []string{"qmi", "ecm", "ncm", "mbim", "rndis"}},
	"android":   {Kind: "android", Name: "Android", Prefer: "android", Nets: []string{"ecm", "ncm"}},
	"openwrt":   {Kind: "openwrt", Name: "OpenWrt", Prefer: "openwrt", Nets: []string{"qmi"}},
}

// HostKinds lists the known host kinds.
func HostKinds() []string {
	var out []string
	for k := range hosts {
		out = append(out, k)
	}
	slices.Sort(out)
	return out
}

// HostByKind returns a host description by kind.
func HostByKind(kind string) (Host, bool) {
	h, ok := hosts[kind]
	return h, ok
}

// DetectHost works out what this computer is.
func DetectHost() Host {
	switch runtime.GOOS {
	case "darwin":
		return hosts["macos"]
	case "android":
		return hosts["android"]
	case "windows":
		return hosts[windowsKind()]
	case "linux":
		if _, err := os.Stat("/etc/openwrt_release"); err == nil {
			return hosts["openwrt"]
		}
		return hosts["linux"]
	}
	return Host{Kind: runtime.GOOS, Name: runtime.GOOS, Prefer: runtime.GOOS}
}

// Usable reports whether this computer can use a USB network type.
func (h Host) Usable(net string) bool { return slices.Contains(h.Nets, net) }
