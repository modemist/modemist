//go:build windows

package hostnet

import (
	"errors"
	"fmt"
	"strings"
	"unsafe"

	"golang.org/x/sys/windows"
	"golang.org/x/sys/windows/registry"
)

// netClass is the registry class of network adapters.
const netClass = `SYSTEM\CurrentControlSet\Control\Network\{4D36E972-E325-11CE-BFC1-08002BE10318}`

// namesForUSB matches adapters to the device by VID / PID (each adapter's
// Connection\PnPInstanceId names the USB interface it sits on). Windows
// gives no bus address here, so two modules of the same model cannot be
// told apart; both modules' adapters are returned.
func namesForUSB(bus, addr int, vid, pid uint16) ([]string, error) {
	k, err := registry.OpenKey(registry.LOCAL_MACHINE, netClass, registry.ENUMERATE_SUB_KEYS)
	if err != nil {
		return nil, err
	}
	defer k.Close()
	guids, err := k.ReadSubKeyNames(-1)
	if err != nil {
		return nil, err
	}
	want := fmt.Sprintf(`USB\VID_%04X&PID_%04X`, vid, pid)
	mine := map[string]bool{}
	for _, g := range guids {
		ck, err := registry.OpenKey(k, g+`\Connection`, registry.QUERY_VALUE)
		if err != nil {
			continue
		}
		id, _, err := ck.GetStringValue("PnPInstanceId")
		ck.Close()
		if err == nil && strings.HasPrefix(strings.ToUpper(id), want) {
			mine[strings.ToUpper(g)] = true
		}
	}
	if len(mine) == 0 {
		return nil, nil
	}
	// adapter GUID -> the name Go's net package uses (the friendly name)
	size := uint32(16 << 10)
	var buf []byte
	for i := 0; i < 3; i++ {
		buf = make([]byte, size)
		err = windows.GetAdaptersAddresses(windows.AF_UNSPEC, windows.GAA_FLAG_INCLUDE_PREFIX, 0,
			(*windows.IpAdapterAddresses)(unsafe.Pointer(&buf[0])), &size)
		if !errors.Is(err, windows.ERROR_BUFFER_OVERFLOW) {
			break
		}
	}
	if err != nil {
		return nil, err
	}
	var out []string
	for a := (*windows.IpAdapterAddresses)(unsafe.Pointer(&buf[0])); a != nil; a = a.Next {
		if mine[strings.ToUpper(windows.BytePtrToString(a.AdapterName))] {
			out = append(out, windows.UTF16PtrToString(a.FriendlyName))
		}
	}
	return out, nil
}
