package device

import (
	"errors"
	"io"
	"sync"
	"testing"
	"time"
)

// chanPort is a PacketPort the way Kotlin would implement one.
type chanPort struct {
	in     chan []byte
	mu     sync.Mutex
	out    []byte
	closed chan struct{}
	once   sync.Once
}

func (c *chanPort) ReadPacket(timeoutMs int) ([]byte, error) {
	select {
	case b := <-c.in:
		return b, nil
	case <-c.closed:
		return nil, io.EOF
	case <-time.After(time.Duration(timeoutMs) * time.Millisecond):
		return nil, nil
	}
}
func (c *chanPort) Write(b []byte) (int, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.out = append(c.out, b...)
	return len(b), nil
}
func (c *chanPort) Close() error { c.once.Do(func() { close(c.closed) }); return nil }

func TestPacketReadWriter(t *testing.T) {
	p := &chanPort{in: make(chan []byte, 4), closed: make(chan struct{})}
	rw := PacketReadWriter(p)
	p.in <- []byte("\r\nOK\r\n")
	buf := make([]byte, 3)
	var got []byte
	for len(got) < 6 {
		n, err := rw.Read(buf) // small buffer: the packet comes out in pieces
		if err != nil {
			t.Fatal(err)
		}
		got = append(got, buf[:n]...)
	}
	if string(got) != "\r\nOK\r\n" {
		t.Fatalf("%q", got)
	}
	rw.Write([]byte("AT\r"))
	if string(p.out) != "AT\r" {
		t.Fatalf("%q", p.out)
	}
	done := make(chan error)
	go func() { _, err := rw.Read(buf); done <- err }()
	time.Sleep(50 * time.Millisecond) // empty packets do not end the read
	rw.Close()
	if err := <-done; !errors.Is(err, io.EOF) {
		t.Fatalf("after close: %v", err)
	}
}
