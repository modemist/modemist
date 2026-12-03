//go:build darwin || linux || windows

package device

import (
	"io"
	"os"
	"runtime"

	"github.com/modemist/modemist/internal/port"
)

// TTYScanner offers one serial device (--tty) to the hub.
type TTYScanner struct{ Path string }

// Scan implements Scanner.
func (t TTYScanner) Scan() ([]Candidate, error) {
	if runtime.GOOS != "windows" { // COM ports are not files
		if _, err := os.Stat(t.Path); err != nil {
			return nil, nil
		}
	}
	return []Candidate{{Key: "tty:" + t.Path, Name: "serial port"}}, nil
}

// Open implements Scanner.
func (t TTYScanner) Open(c Candidate) (io.ReadWriteCloser, Info, error) {
	p, err := port.OpenTTY(t.Path)
	if err != nil {
		return nil, Info{}, err
	}
	return p, Info{Port: p.Name()}, nil
}
