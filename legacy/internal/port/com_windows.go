//go:build windows

package port

import (
	"errors"
	"io"
	"strings"
	"sync/atomic"
	"unsafe"

	"golang.org/x/sys/windows"
)

// TTYPort is a COM port (the AT port of a module whose vendor driver is
// installed shows up as one).
type TTYPort struct {
	h      windows.Handle
	name   string
	closed atomic.Bool
}

// OpenTTY opens "COM5" (or `\\.\COM5`) at 115200 8N1 with DTR / RTS on.
// Reads wait at most 200 ms at a time, so Close is noticed promptly.
func OpenTTY(path string) (*TTYPort, error) {
	name := strings.TrimPrefix(path, `\\.\`)
	p, err := windows.UTF16PtrFromString(`\\.\` + name)
	if err != nil {
		return nil, err
	}
	h, err := windows.CreateFile(p, windows.GENERIC_READ|windows.GENERIC_WRITE, 0, nil, windows.OPEN_EXISTING, 0, 0)
	if err != nil {
		return nil, &OpenError{Path: name, Err: err}
	}
	var dcb windows.DCB
	dcb.DCBlength = uint32(unsafe.Sizeof(dcb))
	if err := windows.GetCommState(h, &dcb); err != nil {
		windows.CloseHandle(h)
		return nil, &OpenError{Path: name, Err: err}
	}
	dcb.BaudRate = 115200
	dcb.ByteSize = 8
	dcb.Parity = windows.NOPARITY
	dcb.StopBits = windows.ONESTOPBIT
	dcb.Flags = 0x1 | windows.DTR_CONTROL_ENABLE | windows.RTS_CONTROL_ENABLE // fBinary
	if err := windows.SetCommState(h, &dcb); err != nil {
		windows.CloseHandle(h)
		return nil, &OpenError{Path: name, Err: err}
	}
	to := windows.CommTimeouts{
		ReadIntervalTimeout:        0xFFFFFFFF,
		ReadTotalTimeoutMultiplier: 0xFFFFFFFF,
		ReadTotalTimeoutConstant:   200,
		WriteTotalTimeoutConstant:  2000,
	}
	if err := windows.SetCommTimeouts(h, &to); err != nil {
		windows.CloseHandle(h)
		return nil, &OpenError{Path: name, Err: err}
	}
	windows.PurgeComm(h, windows.PURGE_RXCLEAR|windows.PURGE_TXCLEAR)
	return &TTYPort{h: h, name: name}, nil
}

// OpenError says which port could not be opened (often: another program
// has it, or the module just went away).
type OpenError struct {
	Path string
	Err  error
}

func (e *OpenError) Error() string { return e.Path + ": " + e.Err.Error() }
func (e *OpenError) Unwrap() error { return e.Err }

// Name implements Port.
func (p *TTYPort) Name() string { return "tty:" + p.name }

// Read blocks until data arrives or the port is closed.
func (p *TTYPort) Read(b []byte) (int, error) {
	for {
		if p.closed.Load() {
			return 0, io.EOF
		}
		var n uint32
		if err := windows.ReadFile(p.h, b, &n, nil); err != nil {
			if p.closed.Load() {
				return 0, io.EOF
			}
			return 0, err
		}
		if n > 0 {
			return int(n), nil
		}
	}
}

// Write implements io.Writer.
func (p *TTYPort) Write(b []byte) (int, error) {
	if p.closed.Load() {
		return 0, errors.New("port closed")
	}
	var n uint32
	err := windows.WriteFile(p.h, b, &n, nil)
	return int(n), err
}

// Close implements io.Closer.
func (p *TTYPort) Close() error {
	if p.closed.Swap(true) {
		return nil
	}
	return windows.CloseHandle(p.h)
}
