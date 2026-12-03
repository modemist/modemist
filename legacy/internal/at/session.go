package at

import (
	"context"
	"errors"
	"fmt"
	"io"
	"strings"
	"sync"
	"time"
)

// ErrTimeout means no final result code arrived in time.
var ErrTimeout = errors.New("at: timeout waiting for final result")

// ErrClosed means the session (or the port under it) is gone.
var ErrClosed = errors.New("at: session closed")

// Response is the outcome of one command.
type Response struct {
	Command  string
	Lines    []string // information text, without echo and final result
	Final    string   // "OK", "ERROR", "+CME ERROR: 10", ... ; empty on timeout
	Prompted bool     // the module asked for SMS text with "> "
	Elapsed  time.Duration
}

// OK reports whether the final result code was OK.
func (r Response) OK() bool { return r.Final == "OK" }

// Text joins the information lines.
func (r Response) Text() string { return strings.Join(r.Lines, "\n") }

// IsFinal reports whether line is a final result code (V.250 / 27.007 / 27.005).
func IsFinal(line string) bool {
	switch line {
	case "OK", "ERROR", "NO CARRIER", "BUSY", "NO ANSWER", "NO DIALTONE", "ABORTED":
		return true
	}
	return strings.HasPrefix(line, "+CME ERROR") ||
		strings.HasPrefix(line, "+CMS ERROR") ||
		line == "CONNECT" || strings.HasPrefix(line, "CONNECT ")
}

// urcPrefixes are lines that are unsolicited even while a command is running,
// unless the running command asked for exactly that prefix.
var urcPrefixes = []string{
	"RING", "+CRING:", "+CLIP:", "+CCWA:", "NO CARRIER",
	"+CMTI:", "+CMT:", "+CDS:", "+CDSI:", "+CBM:", "+CUSD:",
	"+CREG:", "+CGREG:", "+CEREG:", "+C5GREG:", "+CGEV:",
	"+CPIN:", "RDY", "+CFUN:", "POWERED DOWN",
	"+QIND:", "+QUSIM:", "+QSIMSTAT:", "+QNETDEVSTATUS:",
	"+SIM READY", "^SIMST:", "^MODE:", "^RSSI:", "^HCSQ:",
	"VOICE CALL:", "MISSED_CALL:", // Quectel call notices
}

// responsePrefix returns the "+XYZ:" a command's own response starts with,
// e.g. "AT+CREG?" -> "+CREG:", "AT+QENG=..." -> "+QENG:".
func responsePrefix(cmd string) string {
	c := strings.ToUpper(strings.TrimSpace(cmd))
	if !strings.HasPrefix(c, "AT") || len(c) < 4 {
		return ""
	}
	c = c[2:]
	if c[0] != '+' && c[0] != '^' && c[0] != '$' && c[0] != '#' {
		return ""
	}
	end := strings.IndexAny(c, "=?")
	if end < 0 {
		end = len(c)
	}
	return c[:end] + ":"
}

func looksUnsolicited(line, ownPrefix string) bool {
	u := strings.ToUpper(line)
	if ownPrefix != "" && strings.HasPrefix(u, ownPrefix) {
		return false
	}
	for _, p := range urcPrefixes {
		if strings.HasPrefix(u, p) {
			return true
		}
	}
	return false
}

// PromptFunc is called when the module sends "> ". It returns the text to
// send (Ctrl-Z is appended) or cancel=true to send ESC instead.
type PromptFunc func() (payload string, cancel bool)

type active struct {
	cmd          string
	prefix       string
	sawEcho      bool
	skippedStale bool   // dropped one final that came before our echo
	payload      string // SMS text we sent; modules may echo it back
	events       chan Event
}

type echoState int

const (
	echoUnknown echoState = iota
	echoOn
	echoOff
)

// echoCommand reports whether cmd is a basic command that switches echo
// (ATE0 / ATE1, possibly combined like "AT&FE0").
func echoCommand(cmd string) (echoState, bool) {
	u := strings.ToUpper(strings.TrimSpace(cmd))
	if !strings.HasPrefix(u, "AT") || strings.ContainsAny(u, "+^$#=") {
		return echoUnknown, false
	}
	switch {
	case strings.Contains(u, "E0"):
		return echoOff, true
	case strings.Contains(u, "E1"):
		return echoOn, true
	}
	return echoUnknown, false
}

// maxOwed caps how many final results we wait for from timed-out commands.
const maxOwed = 3

// owedExpiry: after this long, stop assuming a timed-out command will answer.
const owedExpiry = 2 * time.Minute

// Session owns one AT port. Commands run one at a time; everything that is
// not part of a running command is delivered as a URC.
type Session struct {
	rw    io.ReadWriteCloser
	trace func(dir string, data []byte)

	cmdMu sync.Mutex // one command at a time

	mu     sync.Mutex
	cur    *active
	closed bool
	err    error
	// The module answers commands strictly in order. When a command times
	// out, its final result may still arrive later; owed counts those so the
	// next command does not take them as its own.
	owed      int
	owedSince time.Time
	echo      echoState

	urcs chan string
	done chan struct{}
}

// Option configures a Session.
type Option func(*Session)

// WithTrace calls fn for every chunk read ("<") or written (">").
func WithTrace(fn func(dir string, data []byte)) Option {
	return func(s *Session) { s.trace = fn }
}

// NewSession starts reading from rw.
func NewSession(rw io.ReadWriteCloser, opts ...Option) *Session {
	s := &Session{
		rw:   rw,
		urcs: make(chan string, 256),
		done: make(chan struct{}),
	}
	for _, o := range opts {
		o(s)
	}
	go s.readLoop()
	return s
}

// URCs delivers unsolicited lines. The channel is closed when the session ends.
// If nobody reads it, old URCs are dropped rather than blocking the port.
func (s *Session) URCs() <-chan string { return s.urcs }

// Done is closed when the reader stops (port closed or device gone).
func (s *Session) Done() <-chan struct{} { return s.done }

// Err returns why the reader stopped, if it did.
func (s *Session) Err() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.err
}

func (s *Session) readLoop() {
	defer close(s.done)
	defer close(s.urcs)
	var fr Framer
	buf := make([]byte, 4096)
	for {
		n, err := s.rw.Read(buf)
		if n > 0 {
			if s.trace != nil {
				s.trace("<", buf[:n])
			}
			fr.Feed(buf[:n], s.dispatch)
		}
		if err != nil {
			s.mu.Lock()
			if !s.closed && !errors.Is(err, io.EOF) {
				s.err = err
			}
			s.closed = true
			s.mu.Unlock()
			return
		}
	}
}

func (s *Session) dispatch(ev Event) {
	s.mu.Lock()
	cur := s.cur
	s.mu.Unlock()
	if cur != nil {
		if ev.Prompt || !looksUnsolicited(ev.Line, cur.prefix) || IsFinal(ev.Line) {
			select {
			case cur.events <- ev:
				return
			default: // the command already gave up; treat as unsolicited
			}
		}
	}
	if ev.Prompt {
		return // a stray prompt with no command running: ignore
	}
	if IsFinal(ev.Line) {
		s.mu.Lock()
		if s.owed > 0 {
			s.owed-- // a timed-out command finally answered
		}
		s.mu.Unlock()
	}
	s.pushURC(ev.Line)
}

// pushURC delivers a line on the URC channel without ever blocking the reader.
func (s *Session) pushURC(line string) {
	select {
	case s.urcs <- line:
	default: // drop the oldest to keep the port flowing
		select {
		case <-s.urcs:
		default:
		}
		select {
		case s.urcs <- line:
		default:
		}
	}
}

func (s *Session) write(data string) error {
	if s.trace != nil {
		s.trace(">", []byte(data))
	}
	_, err := s.rw.Write([]byte(data))
	return err
}

// Exec runs one command and waits for its final result code. A "> " prompt
// is cancelled with ESC; use ExecPrompt for commands that take text.
func (s *Session) Exec(ctx context.Context, cmd string, timeout time.Duration) (Response, error) {
	return s.ExecPrompt(ctx, cmd, timeout, nil)
}

// ExecPrompt runs a command that may ask for text (AT+CMGS, AT+CMGW, ...).
func (s *Session) ExecPrompt(ctx context.Context, cmd string, timeout time.Duration, onPrompt PromptFunc) (Response, error) {
	cmd = strings.TrimRight(cmd, "\r\n")
	resp := Response{Command: cmd}

	s.cmdMu.Lock()
	defer s.cmdMu.Unlock()

	s.mu.Lock()
	if s.owed > 0 && time.Since(s.owedSince) > owedExpiry {
		s.owed = 0
	}
	if s.closed {
		err := s.err
		s.mu.Unlock()
		if err == nil {
			err = ErrClosed
		}
		return resp, err
	}
	a := &active{cmd: cmd, prefix: responsePrefix(cmd), events: make(chan Event, 64)}
	s.cur = a
	s.mu.Unlock()
	defer func() {
		s.mu.Lock()
		s.cur = nil
		s.mu.Unlock()
	}()

	start := time.Now()
	if err := s.write(cmd + "\r"); err != nil {
		return resp, err
	}
	timer := time.NewTimer(timeout)
	defer timer.Stop()

	for {
		select {
		case ev := <-a.events:
			if ev.Prompt {
				resp.Prompted = true
				payload, cancel := "", true
				if onPrompt != nil {
					payload, cancel = onPrompt()
				}
				var err error
				if cancel {
					err = s.write("\x1b")
				} else {
					a.payload = payload
					err = s.write(payload + "\x1a")
				}
				if err != nil {
					return resp, err
				}
				timer.Reset(timeout)
				continue
			}
			line := ev.Line
			if !a.sawEcho && strings.EqualFold(strings.TrimSpace(line), strings.TrimSpace(cmd)) {
				// Our echo: the module has reached this command. Anything
				// collected before it was left over from an earlier command.
				a.sawEcho = true
				for _, l := range resp.Lines {
					s.pushURC(l)
				}
				resp.Lines = nil
				s.mu.Lock()
				s.owed = 0
				s.echo = echoOn
				s.mu.Unlock()
				continue
			}
			if !a.sawEcho {
				s.mu.Lock()
				owed, echo := s.owed, s.echo
				if owed > 0 && IsFinal(line) {
					s.owed--
				}
				s.mu.Unlock()
				if owed > 0 {
					s.pushURC(line) // belongs to a command that timed out
					continue
				}
				if echo == echoOn && IsFinal(line) && !a.skippedStale {
					// Echo is on but this final came before our echo: it is
					// left over (e.g. from another program). Skip it once.
					a.skippedStale = true
					for _, l := range resp.Lines {
						s.pushURC(l)
					}
					resp.Lines = nil
					s.pushURC(line)
					continue
				}
			}
			if a.payload != "" && strings.Trim(line, " \t\x1a") == strings.TrimSpace(a.payload) {
				a.payload = ""
				continue // echo of the SMS text
			}
			if IsFinal(line) {
				resp.Final = line
				resp.Elapsed = time.Since(start)
				s.mu.Lock()
				if a.sawEcho {
					s.echo = echoOn
				} else {
					s.echo = echoOff
				}
				if v, ok := echoCommand(cmd); ok && resp.OK() {
					s.echo = v
				}
				s.mu.Unlock()
				return resp, nil
			}
			resp.Lines = append(resp.Lines, line)
		case <-timer.C:
			resp.Elapsed = time.Since(start)
			s.mu.Lock()
			if a.skippedStale {
				// The final we skipped was probably ours: echo is off now.
				s.echo = echoOff
			} else if s.owed < maxOwed {
				if s.owed == 0 {
					s.owedSince = time.Now()
				}
				s.owed++
			}
			s.mu.Unlock()
			return resp, ErrTimeout
		case <-ctx.Done():
			resp.Elapsed = time.Since(start)
			return resp, ctx.Err()
		case <-s.done:
			resp.Elapsed = time.Since(start)
			if err := s.Err(); err != nil {
				return resp, fmt.Errorf("%w: %v", ErrClosed, err)
			}
			return resp, ErrClosed
		}
	}
}

// Close closes the port; the reader goroutine ends.
func (s *Session) Close() error {
	s.mu.Lock()
	s.closed = true
	s.mu.Unlock()
	err := s.rw.Close()
	<-s.done
	return err
}
