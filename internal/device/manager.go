package device

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"strings"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/baseline"
	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/internal/profile"
)

// Identity is read once per connection.
type Identity struct {
	Manufacturer string `json:"manufacturer,omitempty"`
	Model        string `json:"model,omitempty"`
	Revision     string `json:"revision,omitempty"`
	IMEI         string `json:"imei,omitempty"`
	ICCID        string `json:"iccid,omitempty"`
}

// Signal combines +CSQ and +CESQ.
type Signal struct {
	baseline.CSQ
	baseline.CESQ
}

// Network is registration and operator.
type Network struct {
	Operator baseline.Operator      `json:"operator"`
	LTE      *baseline.Registration `json:"lte,omitempty"`
	NR       *baseline.Registration `json:"nr,omitempty"`
	CS       *baseline.Registration `json:"cs,omitempty"`
	IMS      *baseline.IMS          `json:"ims,omitempty"` // AT+CIREG?; nil = not supported
}

// State is everything the UI shows. It only uses standard commands; fields a
// module does not support stay empty.
type State struct {
	Connected bool         `json:"connected"`
	Device    *Info        `json:"device,omitempty"`
	Identity  Identity     `json:"identity"`
	Profile   *ProfileInfo `json:"profile,omitempty"` // module profile in use; nil = standard commands only
	SIM       string       `json:"sim,omitempty"`
	Radio     *int         `json:"radio,omitempty"` // +CFUN: 1 full, 0/4 off
	Signal    Signal       `json:"signal"`
	Network   Network      `json:"network"`
	Error     string       `json:"error,omitempty"`
	// ConnectedAt is when this connection started; RegisteredSince when the
	// module last became registered (nil = not registered). The setup
	// wizard waits on them before judging registration and IMS.
	ConnectedAt     time.Time  `json:"connected_at,omitempty"`
	Ready           bool       `json:"ready,omitempty"` // the first status read of this connection is done
	RegisteredSince *time.Time `json:"registered_since,omitempty"`
	UpdatedAt       time.Time  `json:"updated_at"`
}

// Registered reports whether any of LTE, 5G or 2G/3G is registered.
func (n Network) Registered() bool {
	for _, r := range []*baseline.Registration{n.LTE, n.NR, n.CS} {
		if r != nil && r.IsRegistered() {
			return true
		}
	}
	return false
}

// Event is pushed to subscribers.
type Event struct {
	Type  string    `json:"type"` // "state", "urc" or "sms"
	State *State    `json:"state,omitempty"`
	SMS   *SMSBox   `json:"sms,omitempty"`
	Line  string    `json:"line,omitempty"`
	Time  time.Time `json:"time"`
}

// Opener opens the AT port. Tests replace it with a fake.
type Opener func() (io.ReadWriteCloser, Info, error)

// Config configures a Manager.
type Config struct {
	Open         Opener
	PollInterval time.Duration     // status refresh; default 5 s
	CmdTimeout   time.Duration     // per status command; default 3 s
	RetryMax     time.Duration     // longest wait between reconnect attempts; default 10 s
	Store        SMSStore          // message archive; nil = in memory only
	Profiles     *profile.Registry // module profiles; nil = built-in ones
	// NoSMS leaves messages alone (a one-shot command such as `modemist
	// setup` must not list them: listing marks them read on the module).
	NoSMS bool
	Logf  func(format string, args ...any)
}

// Manager keeps one module connected and its State fresh.
type Manager struct {
	cfg Config

	mu    sync.Mutex
	state State
	sess  *at.Session
	subs  map[chan Event]struct{}
	kick  chan struct{}

	profiles *profile.Registry
	prof     *profile.Profile // profile of the connected module

	// SMS
	smsMu   sync.Mutex // one SMS operation at a time (they switch modes / storages)
	store   SMSStore
	scope   string // SIM the messages belong to ("iccid:…")
	box     SMSBox
	smsJobs chan smsJob
}

// NewManager returns a Manager; call Run to start it.
func NewManager(cfg Config) *Manager {
	if cfg.PollInterval <= 0 {
		cfg.PollInterval = 5 * time.Second
	}
	if cfg.CmdTimeout <= 0 {
		cfg.CmdTimeout = 3 * time.Second
	}
	if cfg.RetryMax <= 0 {
		cfg.RetryMax = 10 * time.Second
	}
	if cfg.Logf == nil {
		cfg.Logf = func(string, ...any) {}
	}
	var st SMSStore = newMemStore()
	if cfg.Store != nil {
		st = cfg.Store
	}
	reg := cfg.Profiles
	if reg == nil {
		reg, _ = profile.Builtin()
	}
	return &Manager{
		cfg: cfg, subs: map[chan Event]struct{}{}, kick: make(chan struct{}, 1),
		store: st, smsJobs: make(chan smsJob, 16), profiles: reg,
		box: SMSBox{Messages: []SMS{}},
	}
}

// State returns a copy of the current state.
func (m *Manager) State() State {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.state
}

// Subscribe returns a channel of events and a cancel function. Slow
// subscribers lose events rather than blocking the module.
func (m *Manager) Subscribe() (<-chan Event, func()) {
	ch := make(chan Event, 64)
	m.mu.Lock()
	m.subs[ch] = struct{}{}
	m.mu.Unlock()
	return ch, func() {
		m.mu.Lock()
		if _, ok := m.subs[ch]; ok {
			delete(m.subs, ch)
			close(ch)
		}
		m.mu.Unlock()
	}
}

func (m *Manager) publishLocked(ev Event) {
	for ch := range m.subs {
		select {
		case ch <- ev:
		default:
		}
	}
}

// setState replaces the state and publishes it if anything visible changed.
func (m *Manager) setState(update func(*State)) {
	m.mu.Lock()
	defer m.mu.Unlock()
	old := m.state
	update(&m.state)
	if sameState(old, m.state) {
		m.state.UpdatedAt = old.UpdatedAt
		return
	}
	m.state.UpdatedAt = time.Now()
	st := m.state
	m.publishLocked(Event{Type: "state", State: &st, Time: st.UpdatedAt})
}

func sameState(a, b State) bool {
	a.UpdatedAt, b.UpdatedAt = time.Time{}, time.Time{}
	ja, _ := json.Marshal(a)
	jb, _ := json.Marshal(b)
	return string(ja) == string(jb)
}

// Refresh asks for a status update soon.
func (m *Manager) Refresh() {
	select {
	case m.kick <- struct{}{}:
	default:
	}
}

// ErrNotConnected is returned by Exec when no module is connected.
var ErrNotConnected = errors.New("no module connected")

// GuardError is returned by Exec for flagged commands.
type GuardError struct{ guard.Finding }

func (e *GuardError) Error() string { return fmt.Sprintf("%s: %s", e.Level, e.Reason) }

// Exec runs a command for the user (AT terminal). Blocked commands are
// refused; risky ones need force. text answers a "> " prompt; empty cancels.
func (m *Manager) Exec(ctx context.Context, cmd string, timeout time.Duration, force bool, text string) (at.Response, error) {
	p, s := m.current()
	if f := m.guardFor(p, cmd); f.Level == guard.Block || (f.Level >= guard.Warn && !force) {
		return at.Response{Command: cmd}, &GuardError{f}
	}
	if s == nil {
		return at.Response{Command: cmd}, ErrNotConnected
	}
	r, err := s.ExecPrompt(ctx, cmd, timeout, func() (string, bool) { return text, text == "" })
	m.Refresh() // the command may have changed something we display
	return r, err
}

// Run connects, polls and reconnects until ctx is done.
func (m *Manager) Run(ctx context.Context) {
	wait := time.Second
	lastErr := ""
	for ctx.Err() == nil {
		rw, info, err := m.cfg.Open()
		if err != nil {
			msg := err.Error()
			if errors.Is(err, ErrNotFound) {
				msg = "no module found"
			}
			if msg != lastErr {
				m.cfg.Logf("waiting for module: %s", msg)
				lastErr = msg
			}
			m.setState(func(s *State) { *s = State{Error: msg} })
			select {
			case <-ctx.Done():
				return
			case <-time.After(wait):
			}
			if wait < m.cfg.RetryMax {
				wait *= 2
				if wait > m.cfg.RetryMax {
					wait = m.cfg.RetryMax
				}
			}
			continue
		}
		wait, lastErr = time.Second, ""
		m.cfg.Logf("connected: %s", info.Port)
		m.serve(ctx, rw, info)
		m.cfg.Logf("disconnected: %s", info.Port)
	}
}

// ErrBusy means the manager already has a connection.
var ErrBusy = errors.New("module already connected")

// Attach runs the module on a session someone else opened (the hub reads
// the IMEI first to know which manager it belongs to) until the port goes
// away or ctx ends. The session is closed when Attach returns.
func (m *Manager) Attach(ctx context.Context, s *at.Session, info Info) error {
	m.mu.Lock()
	busy := m.sess != nil
	if !busy {
		m.sess = s
	}
	m.mu.Unlock()
	if busy {
		s.Close()
		return ErrBusy
	}
	m.cfg.Logf("connected: %s", info.Port)
	m.serveSession(ctx, s, info)
	m.cfg.Logf("disconnected: %s", info.Port)
	return nil
}

// serve runs one connection until the port goes away or ctx ends.
func (m *Manager) serve(ctx context.Context, rw io.ReadWriteCloser, info Info) {
	s := at.NewSession(rw)
	m.mu.Lock()
	m.sess = s
	m.mu.Unlock()
	m.serveSession(ctx, s, info)
}

func (m *Manager) serveSession(ctx context.Context, s *at.Session, info Info) {
	defer s.Close()
	inf := info
	defer func() {
		m.mu.Lock()
		m.sess = nil
		m.prof = nil
		m.mu.Unlock()
		m.setState(func(st *State) { *st = State{Error: "module disconnected"} })
		// The archive stays visible (and archive-only messages deletable).
		m.rebuildBox(m.curScope(), baseline.Storage{}, "module disconnected")
	}()
	m.setState(func(st *State) { *st = State{Connected: true, Device: &inf, ConnectedAt: time.Now()} })

	// URCs: forward to subscribers; some of them mean the status changed.
	go func() {
		for line := range s.URCs() {
			m.mu.Lock()
			m.publishLocked(Event{Type: "urc", Line: line, Time: time.Now()})
			m.mu.Unlock()
			if mem, idx, ok := baseline.ParseCMTI(line); ok {
				m.kickSMS(smsJob{mem: mem, index: idx})
			}
			u := strings.ToUpper(line)
			for _, p := range []string{"+CEREG:", "+C5GREG:", "+CREG:", "+CPIN:", "+CFUN:", "+CIREGU:", "+QIND:", "+QUSIM:"} {
				if strings.HasPrefix(u, p) {
					m.Refresh()
					break
				}
			}
		}
	}()

	// Sync with the module, then read identity once.
	_, _ = s.Exec(ctx, "AT", m.cfg.CmdTimeout)
	id := m.readIdentity(ctx, s)
	var prof *profile.Profile
	if m.profiles != nil {
		prof = m.profiles.Match(inf.VID, inf.PID, id.Model)
	}
	m.mu.Lock()
	m.prof = prof
	m.mu.Unlock()
	var pinfo *ProfileInfo
	if prof != nil {
		pinfo = &ProfileInfo{ID: prof.ID, Name: prof.Name, File: prof.File}
		m.cfg.Logf("profile: %s (%s)", prof.ID, prof.File)
	} else {
		m.cfg.Logf("profile: none for %q; standard commands only", id.Model)
	}
	m.setState(func(st *State) { st.Identity, st.Profile = id, pinfo })
	m.poll(ctx, s)
	smsOK := false
	switch {
	case m.cfg.NoSMS:
		m.rebuildBox(scopeFor(id), baseline.Storage{}, "messages are not read in this mode")
	case m.smsSetup(ctx, s):
		smsOK = true
		m.fullSync(ctx, s, "")
	default:
		m.rebuildBox(scopeFor(id), baseline.Storage{}, "module does not support PDU-mode SMS")
	}

	tick := time.NewTicker(m.cfg.PollInterval)
	defer tick.Stop()
	full := time.NewTicker(fullSyncEvery)
	defer full.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-s.Done():
			return
		case <-tick.C:
			m.poll(ctx, s)
		case <-m.kick:
			m.poll(ctx, s)
		case job := <-m.smsJobs:
			switch {
			case !smsOK:
			case job.full:
				m.fullSync(ctx, s, job.mem)
			default:
				m.readOne(ctx, s, job.mem, job.index)
			}
		case <-full.C:
			if smsOK {
				m.fullSync(ctx, s, "")
			}
		}
	}
}

func (m *Manager) exec(ctx context.Context, s *at.Session, cmd string) (at.Response, bool) {
	r, err := s.Exec(ctx, cmd, m.cfg.CmdTimeout)
	return r, err == nil
}

func (m *Manager) readIdentity(ctx context.Context, s *at.Session) Identity {
	var id Identity
	if r, ok := m.exec(ctx, s, "AT+CGMI"); ok && r.OK() {
		id.Manufacturer = baseline.Text(r.Lines, "+CGMI:")
	}
	if r, ok := m.exec(ctx, s, "AT+CGMM"); ok && r.OK() {
		id.Model = baseline.Text(r.Lines, "+CGMM:")
	}
	if r, ok := m.exec(ctx, s, "AT+CGMR"); ok && r.OK() {
		id.Revision = baseline.Text(r.Lines, "+CGMR:")
	}
	if r, ok := m.exec(ctx, s, "AT+CGSN"); ok && r.OK() {
		id.IMEI = baseline.ParseIMEI(r.Lines)
	}
	if r, ok := m.exec(ctx, s, baseline.ICCIDCommand); ok && r.OK() {
		id.ICCID = baseline.ParseICCID(r.Lines)
	}
	return id
}

// poll refreshes SIM, radio, signal and network with standard commands.
func (m *Manager) poll(ctx context.Context, s *at.Session) {
	var (
		sim   string
		radio *int
		sig   Signal
		netw  Network
	)
	if r, ok := m.exec(ctx, s, "AT+CPIN?"); ok {
		sim = baseline.SIMState(r.Lines, r.Final)
	}
	if r, ok := m.exec(ctx, s, "AT+CFUN?"); ok && r.OK() {
		if n, err := baseline.ParseCFUN(r.Lines); err == nil {
			radio = &n
		}
	}
	if r, ok := m.exec(ctx, s, "AT+CSQ"); ok && r.OK() {
		sig.CSQ, _ = baseline.ParseCSQ(r.Lines)
	}
	if r, ok := m.exec(ctx, s, "AT+CESQ"); ok && r.OK() {
		sig.CESQ, _ = baseline.ParseCESQ(r.Lines)
	}
	if r, ok := m.exec(ctx, s, "AT+COPS?"); ok && r.OK() {
		netw.Operator, _ = baseline.ParseCOPS(r.Lines)
	}
	for _, q := range []struct {
		cmd, prefix string
		dst         **baseline.Registration
	}{
		{"AT+CEREG?", "+CEREG:", &netw.LTE},
		{"AT+C5GREG?", "+C5GREG:", &netw.NR},
		{"AT+CREG?", "+CREG:", &netw.CS},
	} {
		if r, ok := m.exec(ctx, s, q.cmd); ok && r.OK() {
			if reg, err := baseline.ParseReg(r.Lines, q.prefix); err == nil {
				*q.dst = &reg
			}
		}
	}
	if r, ok := m.exec(ctx, s, "AT+CIREG?"); ok && r.OK() {
		if ims, err := baseline.ParseCIREG(r.Lines); err == nil {
			netw.IMS = &ims
		}
	}
	m.setState(func(st *State) {
		st.SIM, st.Radio, st.Signal, st.Network, st.Error, st.Ready = sim, radio, sig, netw, "", true
		switch {
		case !netw.Registered():
			st.RegisteredSince = nil
		case st.RegisteredSince == nil:
			now := time.Now()
			st.RegisteredSince = &now
		}
	})
}
