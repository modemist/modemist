// Package at runs AT command sessions over a byte stream.
//
// It is written for many different modules, so it is tolerant about framing:
// lines may end in CRLF, LF or CR; the module may or may not echo; text may be
// non-ASCII (text-mode SMS). Only the 3GPP 27.007 / 27.005 basics are assumed.
package at

// Event is one thing the framer recognised in the byte stream.
type Event struct {
	Line   string // a complete, non-empty line without line terminators
	Prompt bool   // the "> " prompt that asks for SMS text / PDU
}

// maxLine guards against a port that streams binary data with no newlines.
const maxLine = 64 * 1024

// Framer splits a byte stream into lines and prompt events.
type Framer struct {
	buf []byte
}

// Feed consumes a chunk and calls emit for each recognised event.
func (f *Framer) Feed(chunk []byte, emit func(Event)) {
	for _, b := range chunk {
		switch b {
		case '\r', '\n':
			if len(f.buf) > 0 {
				emit(Event{Line: string(f.buf)})
				f.buf = f.buf[:0]
			}
		default:
			f.buf = append(f.buf, b)
			// The SMS prompt is "> " with no line terminator after it.
			if len(f.buf) == 2 && f.buf[0] == '>' && f.buf[1] == ' ' {
				f.buf = f.buf[:0]
				emit(Event{Prompt: true})
				continue
			}
			if len(f.buf) >= maxLine {
				emit(Event{Line: string(f.buf)})
				f.buf = f.buf[:0]
			}
		}
	}
}

// Pending returns bytes received after the last line break (for diagnostics).
func (f *Framer) Pending() string { return string(f.buf) }
