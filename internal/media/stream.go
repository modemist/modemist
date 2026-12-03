package media

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"strings"
	"sync"
)

// Stream carries the call sound as raw 8 kHz mono signed 16-bit
// little-endian samples over a byte stream: inside a module, what a program
// tapping the call sound hands over (a local TCP port, a FIFO or a device
// file); the far end's voice comes out of it, ours goes into it.
type Stream struct {
	Label string
	Dial  func(ctx context.Context) (io.ReadWriteCloser, error)
}

// StreamAt makes a Stream from "tcp://host:port" or a file path.
func StreamAt(spec string) (Stream, error) {
	switch {
	case strings.HasPrefix(spec, "tcp://"):
		addr := strings.TrimPrefix(spec, "tcp://")
		if _, _, err := net.SplitHostPort(addr); err != nil {
			return Stream{}, fmt.Errorf("sound stream %q: %v", spec, err)
		}
		return Stream{Label: spec, Dial: func(ctx context.Context) (io.ReadWriteCloser, error) {
			var d net.Dialer
			return d.DialContext(ctx, "tcp", addr)
		}}, nil
	case strings.HasPrefix(spec, "/"):
		return Stream{Label: spec, Dial: func(context.Context) (io.ReadWriteCloser, error) {
			return os.OpenFile(spec, os.O_RDWR, 0)
		}}, nil
	}
	return Stream{}, fmt.Errorf("sound stream %q: use tcp://host:port or a file path", spec)
}

func (s Stream) Name() string { return "sound stream " + s.Label }

func (s Stream) Open(ctx context.Context) (Endpoint, error) {
	if s.Dial == nil {
		return nil, ErrNoSource
	}
	rw, err := s.Dial(ctx)
	if err != nil {
		return nil, fmt.Errorf("%s: %w", s.Name(), err)
	}
	e := &streamEndpoint{rw: rw, frames: make(chan []int16, 25), out: make(chan []byte, 25), done: make(chan struct{})}
	go e.reader()
	go e.writer()
	return e, nil
}

type streamEndpoint struct {
	rw     io.ReadWriteCloser
	frames chan []int16 // the far end, 20 ms each
	out    chan []byte  // our voice, waiting to be written
	done   chan struct{}
	once   sync.Once
}

func (e *streamEndpoint) reader() {
	defer close(e.frames)
	raw := make([]byte, FrameSamples*2)
	for {
		if _, err := io.ReadFull(e.rw, raw); err != nil {
			return
		}
		f := make([]int16, FrameSamples)
		for i := range f {
			f[i] = int16(binary.LittleEndian.Uint16(raw[2*i:]))
		}
		select {
		case e.frames <- f:
		default: // nobody reads fast enough: drop
		}
	}
}

func (e *streamEndpoint) writer() {
	for {
		select {
		case <-e.done:
			return
		case b := <-e.out:
			if _, err := e.rw.Write(b); err != nil {
				return
			}
		}
	}
}

func (e *streamEndpoint) ReadFrame(ctx context.Context, buf []int16) error {
	select {
	case <-ctx.Done():
		return ctx.Err()
	case f, ok := <-e.frames:
		if !ok {
			return errors.New("the sound stream ended")
		}
		copy(buf, f)
		return nil
	}
}

func (e *streamEndpoint) WriteFrame(buf []int16) error {
	b := make([]byte, 2*len(buf))
	for i, s := range buf {
		binary.LittleEndian.PutUint16(b[2*i:], uint16(s))
	}
	select {
	case e.out <- b:
	case <-e.done:
	default: // the stream is behind: drop
	}
	return nil
}

func (e *streamEndpoint) Close() error {
	e.once.Do(func() {
		close(e.done)
		e.rw.Close()
	})
	return nil
}
