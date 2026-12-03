package device

import (
	"errors"
	"io"
	"sort"
	"sync"
)

// Bridge is a Scanner for ports that something outside Go opened and hands
// over: on Android the app opens the module with the system's USB API (the
// user grants access) and passes its byte stream in; tests pass pipes.
// The hub then treats it like any other device: reads the IMEI, runs a
// manager, re-identifies it after a restart (which on Android is a new
// device, so the app plugs it in again under a new key).
type Bridge struct {
	mu    sync.Mutex
	ports map[string]*bridged
}

type bridged struct {
	c     Candidate
	rw    io.ReadWriteCloser
	info  Info
	taken bool
}

// ErrPortTaken: the hub already has this port open.
var ErrPortTaken = errors.New("port already handed over")

// NewBridge returns an empty bridge.
func NewBridge() *Bridge { return &Bridge{ports: map[string]*bridged{}} }

// Plug offers an open AT port. c.Key must be new for every attach (the
// platform's device id plus a counter works); Info.Port names it in logs.
func (b *Bridge) Plug(c Candidate, rw io.ReadWriteCloser, info Info) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if old := b.ports[c.Key]; old != nil {
		old.rw.Close()
	}
	if info.Port == "" {
		info.Port = "bridge:" + c.Key
	}
	if info.Key == "" {
		info.Key = c.Key
	}
	info.VID, info.PID = c.VID, c.PID
	if info.Name == "" {
		info.Name = c.Name
	}
	b.ports[c.Key] = &bridged{c: c, rw: rw, info: info}
}

// Unplug says the device is gone; its port is closed, which ends the
// module's connection in the hub.
func (b *Bridge) Unplug(key string) {
	b.mu.Lock()
	p := b.ports[key]
	delete(b.ports, key)
	b.mu.Unlock()
	if p != nil {
		p.rw.Close()
	}
}

// Scan implements Scanner.
func (b *Bridge) Scan() ([]Candidate, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	out := make([]Candidate, 0, len(b.ports))
	for _, p := range b.ports {
		out = append(out, p.c)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Key < out[j].Key })
	return out, nil
}

// Open implements Scanner: each handed-over port can be opened once.
func (b *Bridge) Open(c Candidate) (io.ReadWriteCloser, Info, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	p := b.ports[c.Key]
	if p == nil {
		return nil, Info{}, ErrNotFound
	}
	if p.taken {
		return nil, p.info, ErrPortTaken
	}
	p.taken = true
	return p.rw, p.info, nil
}

// PacketPort is how a platform hands a port over when it cannot fill a Go
// buffer in place: gomobile copies byte slices between Kotlin and Go, so a
// Kotlin Read(p) would write into a copy. ReadPacket instead returns what
// arrived (empty after timeoutMs with nothing new; an error once closed).
type PacketPort interface {
	ReadPacket(timeoutMs int) ([]byte, error)
	Write(b []byte) (int, error)
	Close() error
}

// PacketReadWriter turns a PacketPort into the io.ReadWriteCloser the AT
// session reads from.
func PacketReadWriter(p PacketPort) io.ReadWriteCloser { return &packetRW{p: p} }

type packetRW struct {
	p    PacketPort
	mu   sync.Mutex
	rest []byte
}

func (r *packetRW) Read(b []byte) (int, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	for len(r.rest) == 0 {
		pkt, err := r.p.ReadPacket(200)
		if err != nil {
			return 0, err
		}
		r.rest = pkt
	}
	n := copy(b, r.rest)
	r.rest = r.rest[n:]
	return n, nil
}

func (r *packetRW) Write(b []byte) (int, error) { return r.p.Write(b) }
func (r *packetRW) Close() error                { return r.p.Close() }
