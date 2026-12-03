//go:build darwin

package hostnet

import (
	"context"
	"os/exec"
	"time"
)

func namesForUSB(bus, addr int, vid, pid uint16) ([]string, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	out, err := exec.CommandContext(ctx, "/usr/sbin/ioreg", "-r", "-c", "IOUSBHostDevice", "-l", "-w0").Output()
	if err != nil {
		return nil, err
	}
	return parseIOReg(string(out), bus, addr, vid, pid), nil
}
