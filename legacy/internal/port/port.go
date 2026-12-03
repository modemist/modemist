// Package port provides the byte pipes that carry AT commands: a libusb bulk
// port for vendor-specific interfaces, and a plain serial (tty) port for
// modules whose AT port is a standard CDC ACM serial device or for anything
// the OS already exposes as /dev/cu.* or /dev/ttyUSB*.
package port

import "io"

// Port is a bidirectional byte stream to one AT-capable interface.
type Port interface {
	io.ReadWriteCloser
	Name() string
}
