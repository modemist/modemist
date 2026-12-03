//go:build windows && !cgo

package main

import (
	"fmt"

	"github.com/modemist/modemist/internal/device"
)

// defaultScanner finds modules by the COM port of their AT interface (the
// vendor's driver creates it; without it the module is listed as needing
// the driver).
func defaultScanner(f deviceFlags) (device.Scanner, func(), error) {
	return &device.COMScanner{Dev: *f.dev}, func() {}, nil
}

// listPlatform lists modules and their AT COM ports.
func listPlatform() (bool, error) {
	s := &device.COMScanner{}
	cands, err := s.Scan()
	if err != nil {
		return true, err
	}
	if len(cands) == 0 {
		fmt.Println("No cellular module found.")
		return true, nil
	}
	for _, c := range cands {
		fmt.Printf("%04x:%04x  %s\n", c.VID, c.PID, c.Name)
		if c.NoAT {
			fmt.Printf("    %s\n\n", c.Reason)
			continue
		}
		fmt.Printf("    AT port: %s (use --tty %s)\n\n", c.Key, c.Key)
	}
	return true, nil
}
