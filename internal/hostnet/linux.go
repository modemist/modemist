//go:build linux && !android

package hostnet

import (
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

// namesForUSB walks /sys/class/net/*/device up to the USB device and
// compares its busnum / devnum.
func namesForUSB(bus, addr int, vid, pid uint16) ([]string, error) {
	ents, err := os.ReadDir("/sys/class/net")
	if err != nil {
		return nil, err
	}
	var out []string
	for _, e := range ents {
		dev, err := filepath.EvalSymlinks(filepath.Join("/sys/class/net", e.Name(), "device"))
		if err != nil {
			continue
		}
		for d := dev; d != "/" && d != "."; d = filepath.Dir(d) {
			b, errB := readInt(filepath.Join(d, "busnum"))
			a, errA := readInt(filepath.Join(d, "devnum"))
			if errB != nil || errA != nil {
				continue
			}
			if b == bus && a == addr {
				out = append(out, e.Name())
			}
			break
		}
	}
	return out, nil
}

func readInt(path string) (int, error) {
	b, err := os.ReadFile(path)
	if err != nil {
		return 0, err
	}
	return strconv.Atoi(strings.TrimSpace(string(b)))
}
