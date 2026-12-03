package device

import (
	"context"
	"fmt"
	"reflect"
	"regexp"
	"slices"
	"strings"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/baseline"
	"github.com/modemist/modemist/internal/profile"
	"github.com/modemist/modemist/internal/store"
	"github.com/modemist/modemist/internal/voice"
)

// Call statuses. One voice call at a time is handled; held, waiting,
// several or multi-party calls show as "other", where only hanging up is
// offered.
const (
	CallIdle     = "idle"
	CallIncoming = "incoming"
	CallDialing  = "dialing"
	CallAlerting = "alerting"
	CallActive   = "active"
	CallOther    = "other"
)

// CallState is the module's current call. AT+CLCC is the truth: a command
// answering OK only means the module took it, and RING / +CLIP / NO CARRIER
// only make the call list be read again sooner (as in SimHolder).
type CallState struct {
	Status    string              `json:"status"`
	Direction string              `json:"direction,omitempty"` // "in" or "out"
	Number    string              `json:"number,omitempty"`
	Since     *time.Time          `json:"since,omitempty"` // ringing / dialling began; once active, when answered
	Calls     []baseline.CLCCCall `json:"calls,omitempty"` // the voice calls AT+CLCC reports
	LogID     uint64              `json:"log_id,omitempty"`
	Error     string              `json:"error,omitempty"`
}

// Calls is the current call, the SIM's call log and what the profile says
// about call audio.
type Calls struct {
	Current CallState          `json:"current"`
	Log     []store.CallRecord `json:"log"` // newest first
	SIM     string             `json:"sim"`
	// Audio: how far the call sound is (the profile's audio template and
	// its state; see package voice).
	Audio voice.Status `json:"audio"`
	Sound Sound        `json:"sound"` // the page's sound connection
}

// CallError is a call request that was not done.
type CallError struct {
	Reason string
	Kind   string // "input" (bad request), "state" (not now), "module" (the module refused)
}

func (e *CallError) Error() string { return e.Reason }

const (
	callPollEvery = time.Second      // AT+CLCC while a call is going on
	ringGrace     = 8 * time.Second  // a RING without AT+CLCC listing the call stays this long
	dialGrace     = 5 * time.Second  // a new outgoing call may take this long to show in AT+CLCC
	dialTimeout   = 60 * time.Second // some modules answer ATD only once the call is up
	callCmdTime   = 20 * time.Second
)

var (
	dialable = regexp.MustCompile(`^\+?[0-9*#]{1,40}$`)
	dtmfKeys = regexp.MustCompile(`^[0-9*#A-Da-d]{1,32}$`)
)

type callTracker struct {
	st       CallState
	rec      *store.CallRecord // log entry of the current call
	scope    string
	empties  int // AT+CLCC empty this many times in a row
	lastRing time.Time
	clip     string // number from +CLIP before AT+CLCC lists the call
	hungUp   bool   // hang-up asked here (rejected / cancelled)
	answered bool
	listed   bool // AT+CLCC has shown this call (the grace periods are over)
}

func (t *callTracker) copyState() CallState {
	st := t.st
	st.Calls = slices.Clone(t.st.Calls)
	return st
}

func (m *Manager) callSnapshot() CallState {
	m.callMu.Lock()
	defer m.callMu.Unlock()
	if m.call.st.Status == "" {
		return CallState{Status: CallIdle}
	}
	return m.call.copyState()
}

func (m *Manager) callBusy() bool {
	st := m.callSnapshot()
	return st.Status != CallIdle
}

func (m *Manager) publishCall(st CallState) {
	m.mu.Lock()
	m.publishLocked(Event{Type: "call", Call: &st, Time: time.Now()})
	m.mu.Unlock()
	go m.syncSound() // the call's sound follows its state
}

func (m *Manager) kickCalls() {
	select {
	case m.callKick <- struct{}{}:
	default:
	}
}

// callScope is the SIM the call log belongs to (the same as the messages').
func (m *Manager) callScope() string {
	if s := m.curScope(); s != "" {
		return s
	}
	return scopeFor(m.State().Identity)
}

// startCallLocked begins tracking a call and its log entry.
func (m *Manager) startCallLocked(dir, number, status string, now time.Time) {
	scope := m.callScope()
	rec := store.CallRecord{Direction: dir, Number: number, StartedAt: now, Result: "ongoing"}
	id, err := m.store.AddCall(scope, rec)
	if err != nil {
		m.cfg.Logf("calls: store: %v", err)
	}
	rec.ID = id
	m.call = callTracker{rec: &rec, scope: scope, lastRing: m.call.lastRing, clip: m.call.clip,
		st: CallState{Status: status, Direction: dir, Number: number, Since: &now, LogID: id}}
}

func (m *Manager) saveCallLocked() {
	if r := m.call.rec; r != nil && r.ID != 0 {
		if _, err := m.store.UpdateCall(m.call.scope, *r); err != nil {
			m.cfg.Logf("calls: store: %v", err)
		}
	}
}

// finishLocked ends the current call; terminal is the line that ended it
// (NO CARRIER, BUSY, NO ANSWER, a failed ATD's final result) or "".
func (m *Manager) finishLocked(terminal string) {
	t := &m.call
	if r := t.rec; r != nil {
		now := time.Now()
		r.EndedAt = &now
		if r.Number == "" {
			r.Number = t.st.Number
		}
		switch {
		case t.answered:
			r.Result = "answered"
		case r.Direction == "in" && t.hungUp:
			r.Result = "rejected"
		case r.Direction == "in":
			r.Result, r.New = "missed", true
		case terminal == "BUSY":
			r.Result = "busy"
		case terminal == "NO ANSWER":
			r.Result = "no_answer"
		case t.hungUp:
			r.Result = "cancelled"
		default:
			r.Result = "failed"
		}
		m.saveCallLocked()
	}
	m.call = callTracker{st: CallState{Status: CallIdle}}
}

// callURC handles the call-related unsolicited lines.
func (m *Manager) callURC(line string) {
	u := strings.ToUpper(strings.TrimSpace(line))
	switch {
	case u == "RING" || strings.HasPrefix(u, "+CRING:"):
		m.ringing("")
	case strings.HasPrefix(u, "+CLIP:"):
		if n, ok := baseline.ParseCLIP(line); ok {
			m.ringing(n)
		}
	case u == "NO CARRIER" || u == "BUSY" || u == "NO ANSWER":
		m.callMu.Lock()
		changed := m.call.st.Status != "" && m.call.st.Status != CallIdle
		if changed {
			m.finishLocked(u)
		}
		st := m.call.copyState()
		m.callMu.Unlock()
		if changed {
			m.publishCall(st)
		}
	case strings.HasPrefix(u, "+CCWA:"), strings.HasPrefix(u, "VOICE CALL:"), strings.HasPrefix(u, "MISSED_CALL:"):
	default:
		return
	}
	m.kickCalls()
}

// ringing: an incoming call announced by RING (number "") or +CLIP.
func (m *Manager) ringing(number string) {
	now := time.Now()
	m.callMu.Lock()
	m.call.lastRing = now
	if number != "" {
		m.call.clip = number
	}
	changed := false
	switch m.call.st.Status {
	case "", CallIdle:
		m.startCallLocked("in", m.call.clip, CallIncoming, now)
		changed = true
	case CallIncoming:
		if m.call.st.Number == "" && m.call.clip != "" {
			m.call.st.Number = m.call.clip
			if m.call.rec != nil {
				m.call.rec.Number = m.call.clip
				m.saveCallLocked()
			}
			changed = true
		}
	}
	st := m.call.copyState()
	m.callMu.Unlock()
	if changed {
		m.publishCall(st)
	}
}

// pollCalls reads AT+CLCC and applies it.
func (m *Manager) pollCalls(ctx context.Context, s *at.Session) {
	r, ok := m.exec(ctx, s, "AT+CLCC")
	if !ok {
		return
	}
	if !r.OK() {
		m.callMu.Lock()
		changed := m.call.st.Error == ""
		m.call.st.Error = "the module does not answer AT+CLCC: " + r.Final
		if m.call.st.Status == "" {
			m.call.st.Status = CallIdle
		}
		st := m.call.copyState()
		m.callMu.Unlock()
		if changed {
			m.publishCall(st)
		}
		return
	}
	calls, err := baseline.ParseCLCC(r.Lines)
	if err != nil {
		m.cfg.Logf("calls: %v", err) // a list read wrongly must not end or invent calls
		return
	}
	var voice []baseline.CLCCCall
	for _, c := range calls {
		if c.Voice() {
			voice = append(voice, c)
		}
	}
	m.applyCalls(voice, time.Now())
}

var clccStatus = map[int]string{0: CallActive, 2: CallDialing, 3: CallAlerting, 4: CallIncoming}

func (m *Manager) applyCalls(voice []baseline.CLCCCall, now time.Time) {
	m.callMu.Lock()
	t := &m.call
	if t.st.Status == "" {
		t.st.Status = CallIdle
	}
	before := t.copyState()
	t.st.Error = ""
	switch {
	case len(voice) == 0:
		switch {
		case t.st.Status == CallIdle:
		case t.st.Status == CallIncoming && !t.listed && now.Sub(t.lastRing) < ringGrace:
			// RING came, the list does not show the call yet
		case t.st.Status == CallDialing && !t.listed && t.st.Since != nil && now.Sub(*t.st.Since) < dialGrace:
		default:
			t.empties++
			if t.empties >= 2 { // twice empty: the call is over (one empty read may be a race)
				m.finishLocked("")
			}
		}
	case len(voice) == 1 && !voice[0].Multiparty && clccStatus[voice[0].State] != "":
		c := voice[0]
		t.empties = 0
		dir := "out"
		if c.Incoming {
			dir = "in"
		}
		status := clccStatus[c.State]
		if t.st.Status == CallIdle { // started elsewhere (the AT terminal) or there when we connected
			m.startCallLocked(dir, c.Number, status, now)
		}
		t.listed = true
		if c.Number != "" && t.st.Number == "" {
			t.st.Number = c.Number
			if t.rec != nil {
				t.rec.Number = c.Number
				m.saveCallLocked()
			}
		}
		if status == CallActive && !t.answered {
			t.answered = true
			t.st.Since = &now
			if t.rec != nil {
				t.rec.AnsweredAt = &now
				m.saveCallLocked()
			}
		}
		t.st.Status, t.st.Direction = status, dir
	default:
		t.empties = 0
		if t.st.Status == CallIdle {
			dir := "out"
			if voice[0].Incoming {
				dir = "in"
			}
			m.startCallLocked(dir, voice[0].Number, CallOther, now)
		}
		t.listed = true
		for _, c := range voice {
			if c.State == 0 && !t.answered {
				t.answered = true
				if t.rec != nil {
					t.rec.AnsweredAt = &now
					m.saveCallLocked()
				}
			}
		}
		t.st.Status = CallOther
	}
	if t.st.Status == CallIdle {
		t.st.Calls = nil
	} else {
		t.st.Calls = slices.Clone(voice)
	}
	st := t.copyState()
	changed := !reflect.DeepEqual(before, st)
	m.callMu.Unlock()
	if changed {
		m.publishCall(st)
	}
}

// callSetup runs once per connection: caller ID on, then the call list
// (a call may already be going on).
func (m *Manager) callSetup(ctx context.Context, s *at.Session) {
	m.exec(ctx, s, "AT+CLIP=1") // most modules do not keep it across restarts
	m.pollCalls(ctx, s)
}

// callGone ends a call when the module goes away.
func (m *Manager) callGone() {
	m.callMu.Lock()
	m.audio = voice.Status{} // read again on the next connect
	busy := m.call.st.Status != "" && m.call.st.Status != CallIdle
	if busy {
		m.finishLocked("")
	}
	st := m.call.copyState()
	m.callMu.Unlock()
	if busy {
		m.publishCall(st)
	}
}

// Dial calls a number: ATD<number>; (27.007). The call log entry is made
// before the command goes out.
func (m *Manager) Dial(ctx context.Context, number string) (CallState, error) {
	number = strings.NewReplacer(" ", "", "-", "").Replace(strings.TrimSpace(number))
	if !dialable.MatchString(number) {
		return CallState{}, &CallError{"a number may hold digits, * and # (and a leading +), up to 40", "input"}
	}
	_, s := m.current()
	if s == nil {
		return CallState{}, ErrNotConnected
	}
	if m.cfg.NoCalls {
		return CallState{}, &CallError{"calls are off in this mode", "state"}
	}
	now := time.Now()
	m.callMu.Lock()
	if m.call.st.Status != "" && m.call.st.Status != CallIdle {
		st := m.call.copyState()
		m.callMu.Unlock()
		return st, &CallError{"there is a call already", "state"}
	}
	m.startCallLocked("out", number, CallDialing, now)
	id := m.call.st.LogID
	st := m.call.copyState()
	m.callMu.Unlock()
	m.publishCall(st)

	r, err := s.Exec(ctx, "ATD"+number+";", dialTimeout)
	switch {
	case err != nil:
		m.kickCalls() // AT+CLCC tells whether the call is up
		return m.callSnapshot(), fmt.Errorf("ATD: %w (whether the call goes on follows AT+CLCC)", err)
	case !r.OK():
		m.callMu.Lock()
		if m.call.st.LogID == id && m.call.st.Status != CallIdle {
			m.finishLocked(r.Final)
		}
		st := m.call.copyState()
		m.callMu.Unlock()
		m.publishCall(st)
		return st, &CallError{"the call did not go through: " + r.Final, "module"}
	}
	m.kickCalls()
	return m.callSnapshot(), nil
}

// Answer takes the incoming call (ATA).
func (m *Manager) Answer(ctx context.Context) (CallState, error) {
	_, s := m.current()
	if s == nil {
		return CallState{}, ErrNotConnected
	}
	if st := m.callSnapshot(); st.Status != CallIncoming {
		return st, &CallError{"no incoming call to answer", "state"}
	}
	r, err := s.Exec(ctx, "ATA", callCmdTime)
	m.kickCalls()
	if err != nil {
		return m.callSnapshot(), err
	}
	if !r.OK() {
		return m.callSnapshot(), &CallError{"the module did not answer the call: " + r.Final, "module"}
	}
	return m.callSnapshot(), nil
}

// Hangup ends every call: the profile's command, else AT+CHUP (27.007),
// else ATH.
func (m *Manager) Hangup(ctx context.Context) (CallState, error) {
	p, s := m.current()
	if s == nil {
		return CallState{}, ErrNotConnected
	}
	m.callMu.Lock()
	if m.call.st.Status == "" || m.call.st.Status == CallIdle {
		m.callMu.Unlock()
		return CallState{Status: CallIdle}, &CallError{"no call to hang up", "state"}
	}
	m.call.hungUp = true
	m.callMu.Unlock()
	cmd := "AT+CHUP"
	if p != nil && p.Voice != nil && p.Voice.Hangup != "" {
		cmd = p.Voice.Hangup
	}
	r, err := s.Exec(ctx, cmd, callCmdTime)
	if err == nil && !r.OK() && cmd == "AT+CHUP" {
		r, err = s.Exec(ctx, "ATH", callCmdTime)
	}
	m.kickCalls()
	if err != nil {
		return m.callSnapshot(), err
	}
	if !r.OK() {
		return m.callSnapshot(), &CallError{"the module did not hang up: " + r.Final, "module"}
	}
	return m.callSnapshot(), nil
}

// SendDTMF sends keys during an answered call, one AT+VTS each (or the
// profile's command).
func (m *Manager) SendDTMF(ctx context.Context, keys string) error {
	if !dtmfKeys.MatchString(keys) {
		return &CallError{"keys: 0-9, *, #, A-D, up to 32", "input"}
	}
	p, s := m.current()
	if s == nil {
		return ErrNotConnected
	}
	if m.callSnapshot().Status != CallActive {
		return &CallError{"keys need an answered call", "state"}
	}
	tmpl := "AT+VTS={digit}"
	if p != nil && p.Voice != nil && p.Voice.DTMF != "" {
		tmpl = p.Voice.DTMF
	}
	for _, k := range strings.ToUpper(keys) {
		cmd := strings.ReplaceAll(tmpl, "{digit}", string(k))
		r, err := s.Exec(ctx, cmd, callCmdTime)
		if err != nil {
			return err
		}
		if !r.OK() {
			return &CallError{cmd + ": " + r.Final, "module"}
		}
	}
	return nil
}

// Calls returns the current call, the log (newest first) and the
// profile's call-audio template.
func (m *Manager) Calls() (Calls, error) {
	out := Calls{Current: m.callSnapshot(), SIM: m.callScope()}
	log, err := m.store.Calls(out.SIM)
	slices.Reverse(log)
	out.Log = log
	if out.Log == nil {
		out.Log = []store.CallRecord{}
	}
	m.callMu.Lock()
	out.Audio = m.audio
	m.callMu.Unlock()
	if out.Audio.State == "" {
		out.Audio = voice.Status{State: voice.StateNotDescribed}
	}
	out.Sound = m.SoundInfo()
	return out, err
}

// DeleteCallLog removes one entry of the current SIM's call log.
func (m *Manager) DeleteCallLog(id uint64) error {
	if m.callSnapshot().LogID == id {
		return &CallError{"that call is still going on", "state"}
	}
	ok, err := m.store.DeleteCall(m.callScope(), id)
	if err != nil {
		return err
	}
	if !ok {
		return ErrNotFound
	}
	return nil
}

// MarkCallsSeen clears the "new" mark of the missed calls.
func (m *Manager) MarkCallsSeen() error {
	return m.store.MarkCallsSeen(m.callScope())
}

// ------------------------------------------------------------------ call audio

// sessionModule lets an audio template send commands on the session.
type sessionModule struct{ s *at.Session }

func (v sessionModule) Exec(ctx context.Context, cmd string, timeout time.Duration) (at.Response, error) {
	return v.s.Exec(ctx, cmd, timeout)
}

func (m *Manager) setAudio(st voice.Status) {
	m.callMu.Lock()
	changed := !reflect.DeepEqual(m.audio, st)
	m.audio = st
	cs := m.call.copyState()
	m.callMu.Unlock()
	if cs.Status == "" {
		cs.Status = CallIdle
	}
	if changed {
		m.publishCall(cs) // the calls page reloads and sees the new audio state
	}
}

// audioPrepare runs once per connection: the template's per-connect
// commands, then its status.
func (m *Manager) audioPrepare(ctx context.Context, s *at.Session) {
	p, _ := m.current()
	var v *profile.Voice
	if p != nil {
		v = p.Voice
	}
	m.setAudio(voice.Prepare(ctx, sessionModule{s}, v))
}

// AudioStatus returns how far the call sound is; refresh reads it again
// from the module (without changing anything).
func (m *Manager) AudioStatus(ctx context.Context, refresh bool) (voice.Status, error) {
	if !refresh {
		m.callMu.Lock()
		defer m.callMu.Unlock()
		return m.audio, nil
	}
	p, s := m.current()
	if s == nil {
		return voice.Status{}, ErrNotConnected
	}
	var v *profile.Voice
	if p != nil {
		v = p.Voice
	}
	st := voice.StatusOf(ctx, sessionModule{s}, v)
	m.setAudio(st)
	return st, nil
}

// AudioSetup sends the one-time steps the user approved (all offered steps
// when ids is empty; risky ones need confirm). restart says whether the
// module must restart for them to take effect.
func (m *Manager) AudioSetup(ctx context.Context, ids []string, confirm bool) (st voice.Status, restart bool, err error) {
	p, s := m.current()
	if s == nil {
		return voice.Status{}, false, ErrNotConnected
	}
	var v *profile.Voice
	if p != nil {
		v = p.Voice
	}
	restart, err = voice.Setup(ctx, sessionModule{s}, v, ids, confirm)
	st = voice.StatusOf(ctx, sessionModule{s}, v)
	m.setAudio(st)
	return st, restart, err
}
