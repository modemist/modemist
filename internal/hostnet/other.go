//go:build !darwin && !linux

package hostnet

func namesForUSB(bus, addr int, vid, pid uint16) ([]string, error) { return nil, ErrUnsupported }
