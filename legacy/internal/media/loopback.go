package media

import (
	"context"
	"math"
	"sync"
	"time"
)

// Loopback is a test source (fake modules): the far end plays back what it
// hears after Delay, with a short beep every two seconds when Beep is set,
// so a silent line can be told from a dead one.
type Loopback struct {
	Delay time.Duration // default 500 ms
	Beep  bool
}

func (l Loopback) Name() string { return "loopback (test)" }

func (l Loopback) Open(context.Context) (Endpoint, error) {
	d := l.Delay
	if d <= 0 {
		d = 500 * time.Millisecond
	}
	return &loopEndpoint{lag: int(d / (20 * time.Millisecond)), beep: l.Beep, next: time.Now()}, nil
}

type loopEndpoint struct {
	mu      sync.Mutex
	queue   [][]int16 // frames heard, oldest first
	lag     int       // frames held back before playing
	playing bool
	beep    bool
	frames  int
	next    time.Time
	closed  bool
}

func (e *loopEndpoint) ReadFrame(ctx context.Context, buf []int16) error {
	e.mu.Lock()
	wait := time.Until(e.next) // one frame per 20 ms, like a sound card
	e.next = e.next.Add(20 * time.Millisecond)
	if wait < -time.Second {
		e.next = time.Now().Add(20 * time.Millisecond)
	}
	e.mu.Unlock()
	if wait > 0 {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(wait):
		}
	}
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.closed {
		return context.Canceled
	}
	clear(buf)
	if len(e.queue) >= e.lag {
		e.playing = true
	}
	if e.playing && len(e.queue) > 0 {
		copy(buf, e.queue[0])
		e.queue = e.queue[1:]
	} else {
		e.playing = false
	}
	if e.beep && e.frames%100 < 5 { // 100 ms of 440 Hz every 2 s
		for i := range buf {
			t := float64(e.frames*FrameSamples+i) / Rate
			buf[i] += int16(3000 * math.Sin(2*math.Pi*440*t))
		}
	}
	e.frames++
	return nil
}

func (e *loopEndpoint) WriteFrame(buf []int16) error {
	e.mu.Lock()
	defer e.mu.Unlock()
	e.queue = append(e.queue, append([]int16(nil), buf...))
	if max := 2*e.lag + 10; len(e.queue) > max {
		e.queue = e.queue[len(e.queue)-max:]
	}
	return nil
}

func (e *loopEndpoint) Close() error {
	e.mu.Lock()
	e.closed = true
	e.mu.Unlock()
	return nil
}
