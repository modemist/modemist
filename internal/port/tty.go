//go:build darwin || linux

package port

import (
	"fmt"
	"os"

	"golang.org/x/sys/unix"
)

// TTYPort is a serial device opened in raw mode.
type TTYPort struct {
	f *os.File
}

// OpenTTY opens a serial device (e.g. /dev/cu.usbmodem1101, /dev/ttyUSB2) in
// raw 8N1 mode. The baud rate does not matter for USB serial; 115200 is set
// for real UARTs.
func OpenTTY(path string) (*TTYPort, error) {
	f, err := os.OpenFile(path, os.O_RDWR|unix.O_NOCTTY|unix.O_NONBLOCK, 0)
	if err != nil {
		return nil, err
	}
	rc, err := f.SyscallConn()
	if err != nil {
		f.Close()
		return nil, err
	}
	var terr error
	if err := rc.Control(func(fd uintptr) { terr = makeRaw(int(fd)) }); err != nil {
		f.Close()
		return nil, err
	}
	if terr != nil {
		f.Close()
		return nil, fmt.Errorf("%s: set raw mode: %w", path, terr)
	}
	return &TTYPort{f: f}, nil
}

func makeRaw(fd int) error {
	t, err := unix.IoctlGetTermios(fd, ioctlGetTermios)
	if err != nil {
		return err
	}
	t.Iflag &^= unix.IGNBRK | unix.BRKINT | unix.PARMRK | unix.ISTRIP | unix.INLCR | unix.IGNCR | unix.ICRNL | unix.IXON | unix.IXOFF
	t.Oflag &^= unix.OPOST
	t.Lflag &^= unix.ECHO | unix.ECHONL | unix.ICANON | unix.ISIG | unix.IEXTEN
	t.Cflag &^= unix.CSIZE | unix.PARENB | unix.CSTOPB
	t.Cflag |= unix.CS8 | unix.CREAD | unix.CLOCAL
	t.Cc[unix.VMIN] = 1
	t.Cc[unix.VTIME] = 0
	setSpeed(t, 115200)
	return unix.IoctlSetTermios(fd, ioctlSetTermios, t)
}

// Name is the device path.
func (p *TTYPort) Name() string { return "tty:" + p.f.Name() }

func (p *TTYPort) Read(b []byte) (int, error)  { return p.f.Read(b) }
func (p *TTYPort) Write(b []byte) (int, error) { return p.f.Write(b) }

// Close closes the device; a blocked Read returns.
func (p *TTYPort) Close() error { return p.f.Close() }
