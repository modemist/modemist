// Package media carries the call sound between a module and the web page:
// the module's side is an Endpoint (its USB sound card, a byte stream, or
// a test loopback) and the page's side is one WebRTC connection per module.
// Sound is 8 kHz mono 16-bit in 20 ms frames; on the wire it is G.711 μ-law
// (PCMU), which every browser speaks, so no codec library is needed. Echo
// cancellation is the browser's (the page asks for it with getUserMedia).
package media

import (
	"context"
	"errors"
)

// Sound format.
const (
	Rate         = 8000
	FrameSamples = 160 // 20 ms
)

// Endpoint is the module's side of an active call.
type Endpoint interface {
	// ReadFrame fills buf (FrameSamples) with the far end's voice; it
	// blocks until a frame is ready, so it sets the pace.
	ReadFrame(ctx context.Context, buf []int16) error
	// WriteFrame hands our voice (FrameSamples) to the module; it does not
	// block (a frame that does not fit is dropped).
	WriteFrame(buf []int16) error
	Close() error
}

// Source opens the Endpoint when a call is answered.
type Source interface {
	Name() string
	Open(ctx context.Context) (Endpoint, error)
}

// ErrNoSource: nothing can carry this module's call sound on this computer.
var ErrNoSource = errors.New("no call sound source for this module on this computer")

// ------------------------------------------------------------------ G.711 μ-law

const ulawBias = 0x84

// ulawEncode turns one 16-bit sample into μ-law (ITU-T G.711).
func ulawEncode(s int16) byte {
	v := int(s)
	sign := 0
	if v < 0 {
		v, sign = -v, 0x80
	}
	if v > 32635 {
		v = 32635
	}
	v += ulawBias
	exp := 7
	for mask := 0x4000; v&mask == 0 && exp > 0; mask >>= 1 {
		exp--
	}
	mant := (v >> (exp + 3)) & 0x0F
	return ^byte(sign | exp<<4 | mant)
}

// ulawDecode turns one μ-law byte into a 16-bit sample.
func ulawDecode(b byte) int16 {
	b = ^b
	sign := b & 0x80
	exp := int(b>>4) & 0x07
	mant := int(b & 0x0F)
	v := ((mant << 3) + ulawBias) << exp
	v -= ulawBias
	if sign != 0 {
		v = -v
	}
	return int16(v)
}

// EncodeULaw encodes samples into dst (len(samples) bytes).
func EncodeULaw(dst []byte, samples []int16) []byte {
	dst = dst[:0]
	for _, s := range samples {
		dst = append(dst, ulawEncode(s))
	}
	return dst
}

// DecodeULaw decodes μ-law bytes into dst.
func DecodeULaw(dst []int16, data []byte) []int16 {
	dst = dst[:0]
	for _, b := range data {
		dst = append(dst, ulawDecode(b))
	}
	return dst
}
