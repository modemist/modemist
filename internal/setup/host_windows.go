package setup

import "golang.org/x/sys/windows"

// windowsKind tells Windows 11 (build 22000 and later) from Windows 10.
func windowsKind() string {
	if v := windows.RtlGetVersion(); v != nil && v.BuildNumber >= 22000 {
		return "windows11"
	}
	return "windows10"
}
