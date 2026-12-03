package media

import (
	"context"
	"fmt"
	"strconv"
	"strings"
	"sync"
)

// Card is a sound card on this computer.
type Card struct {
	ID      string `json:"id"` // the system's id for it (CoreAudio UID)
	Name    string `json:"name"`
	Model   string `json:"model,omitempty"` // CoreAudio model UID; for USB "<product>:<VID>:<PID>"
	Inputs  int    `json:"inputs"`
	Outputs int    `json:"outputs"`
	USB     bool   `json:"usb,omitempty"`
	VID     int    `json:"vid,omitempty"`
	PID     int    `json:"pid,omitempty"`
}

// usbIDs reads ":VVVV:PPPP" (hex) at the end of a model UID.
func usbIDs(model string) (vid, pid int, ok bool) {
	parts := strings.Split(model, ":")
	if len(parts) < 3 {
		return 0, 0, false
	}
	v, err1 := strconv.ParseUint(parts[len(parts)-2], 16, 16)
	p, err2 := strconv.ParseUint(parts[len(parts)-1], 16, 16)
	if err1 != nil || err2 != nil {
		return 0, 0, false
	}
	return int(v), int(p), true
}

// HostCard is the module's USB sound card on this computer, found by the
// module's USB IDs (or by ID when the user picked one).
type HostCard struct {
	VID, PID int
	ID       string // a card picked by the user; overrides VID / PID
}

func (h HostCard) Name() string {
	if h.ID != "" {
		return "sound card " + h.ID
	}
	return fmt.Sprintf("the module's USB sound card (%04x:%04x)", h.VID, h.PID)
}

// Find returns the matching card with both input and output.
func (h HostCard) Find() (Card, error) {
	cards, err := Cards()
	if err != nil {
		return Card{}, err
	}
	for _, c := range cards {
		if c.Inputs == 0 || c.Outputs == 0 {
			continue
		}
		if (h.ID != "" && c.ID == h.ID) || (h.ID == "" && c.USB && c.VID == h.VID && c.PID == h.PID && h.VID != 0) {
			return c, nil
		}
	}
	return Card{}, fmt.Errorf("%w: %s is not among this computer's sound cards", ErrNoSource, h.Name())
}

func (h HostCard) Open(ctx context.Context) (Endpoint, error) {
	c, err := h.Find()
	if err != nil {
		return nil, err
	}
	return openCard(c)
}

// cardEndpoint is shared by the platform code: capture fills frames,
// playback drains play.
type cardEndpoint struct {
	frames chan []int16 // captured, 20 ms each

	mu     sync.Mutex
	play   []int16 // waiting to be played
	closed bool
	stop   func()
}

const maxPlay = Rate / 2 // 500 ms queued at most

func newCardEndpoint() *cardEndpoint {
	return &cardEndpoint{frames: make(chan []int16, 25)}
}

// captured is called by the platform with whatever the card delivered.
func (e *cardEndpoint) captured(samples []int16, pending *[]int16) {
	*pending = append(*pending, samples...)
	for len(*pending) >= FrameSamples {
		f := append([]int16(nil), (*pending)[:FrameSamples]...)
		*pending = (*pending)[FrameSamples:]
		select {
		case e.frames <- f:
		default: // nobody reads fast enough: drop
		}
	}
}

// fill is called by the platform for playback; it pads with silence.
func (e *cardEndpoint) fill(out []int16) {
	e.mu.Lock()
	n := copy(out, e.play)
	e.play = e.play[n:]
	e.mu.Unlock()
	clear(out[n:])
}

func (e *cardEndpoint) ReadFrame(ctx context.Context, buf []int16) error {
	select {
	case <-ctx.Done():
		return ctx.Err()
	case f, ok := <-e.frames:
		if !ok {
			return context.Canceled
		}
		copy(buf, f)
		return nil
	}
}

func (e *cardEndpoint) WriteFrame(buf []int16) error {
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.closed {
		return nil
	}
	e.play = append(e.play, buf...)
	if len(e.play) > maxPlay {
		e.play = e.play[len(e.play)-maxPlay:]
	}
	return nil
}

func (e *cardEndpoint) Close() error {
	e.mu.Lock()
	if e.closed {
		e.mu.Unlock()
		return nil
	}
	e.closed = true
	stop := e.stop
	e.mu.Unlock()
	if stop != nil {
		stop()
	}
	return nil
}
