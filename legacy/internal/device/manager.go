package device

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"strings"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/baseline"
	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/internal/media"
	"github.com/modemist/modemist/internal/profile"
	"github.com/modemist/modemist/internal/voice"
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
	// RadioOffByUser: turned off on purpose (SetRadio, or AT+CFUN=0/4 in
	// the terminal); cleared once the radio reads as on again.
	RadioOffByUser bool    `json:"radio_off_by_user,omitempty"`
	Signal         Signal  `json:"signal"`
	Network        Network `json:"network"`
	Error          string  `json:"error,omitempty"`
	// ConnectedAt is when this connection started; RegisteredSince when the
	// module last became registered (nil = not registered). The setup
	// wizard waits on them before judging registration and IMS.
	// Data is the module's own data connection (PDP contexts); nil = the
	// module does not answer AT+CGACT?.
	Data            *DataState `json:"data,omitempty"`
	ConnectedAt     time.Time  `json:"connected_at,omitempty"`
	Ready           bool       `json:"ready,omitempty"` // the first status read of this connection is done
	RegisteredSince *time.Time `json:"registered_since,omitempty"`
	UpdatedAt       time.Time  `json:"updated_at"`
}

// DataState says whether the module has a data connection up.
type DataState struct {
	Up       bool                  `json:"up"` // a data (not IMS / emergency) context is active
	Since    *time.Time            `json:"since,omitempty"`
	Contexts []baseline.PDPContext `json:"contexts"`
}

// DataContext returns the context used for data: the active non-IMS one,
// else the lowest-numbered non-IMS one (usually cid 1).
func (d *DataState) DataContext() *baseline.PDPContext {
	if d == nil {
		return nil
	}
	var first *baseline.PDPContext
	for i := range d.Contexts {
		c := &d.Contexts[i]
		if c.IMS {
			continue
		}
		if c.Active {
			return c
		}
		if first == nil {
			first = c
		}
	}
	return first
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
	Type  string     `json:"type"` // "state", "urc", "sms" or "call"
	State *State     `json:"state,omitempty"`
	SMS   *SMSBox    `json:"sms,omitempty"`
	Call  *CallState `json:"call,omitempty"`
	Line  string     `json:"line,omitempty"`
	Time  time.Time  `json:"time"`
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
	// NoCalls: no caller ID setup, no call tracking (one-shot commands).
	NoCalls bool
	// SoundSource carries every call's sound instead of the module's own
	// (fake modules use a loopback; inside a module, the sound stream).
	SoundSource media.Source
	// SoundIPs: addresses WebRTC may use; none = loopback (on a computer).
	// Inside a module: its USB network address.
	SoundIPs []net.IP
	// ModuleBackend: the address of the copy of Modemist inside the module
	// ("http://192.168.225.1:7280"); empty = look for it on the module's
	// network interface. NoSoundRelay: never pass the sound on (this copy
	// runs inside the module).
	ModuleBackend string
	NoSoundRelay  bool
	// KeepInModule: do not delete received messages from the module after
	// archiving them. They are never deleted when Store is nil (in-memory
	// archive), since they would be lost on exit.
	KeepInModule bool
	Logf         func(format string, args ...any)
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

	// data contexts: +CGDCONT / +CGCONTRDP are re-read when +CGACT? changes
	// and every pdpEvery polls
	pdp      []baseline.PDPContext
	pdpAct   string
	pdpPolls int

	// SMS
	smsMu sync.Mutex // one SMS operation at a time (they switch modes / storages)
	store SMSStore
	scope string // SIM the messages belong to ("iccid:…")
	// autoClean: delete received messages from the module once archived;
	// reclaimTried: parts tried this connection (one try each)
	autoClean    bool
	reclaimTried map[string]bool
	box          SMSBox
	smsJobs      chan smsJob

	// Calls
	callMu   sync.Mutex
	call     callTracker
	callKick chan struct{}
	audio    voice.Status // the call sound's state (package voice)
	sound    soundState   // the page's sound connection
	relay    relay        // the module's own copy of Modemist, if any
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
		store: st, smsJobs: make(chan smsJob, 16), profiles: reg, callKick: make(chan struct{}, 1),
		box:       SMSBox{Messages: []SMS{}},
		autoClean: cfg.Store != nil && !cfg.KeepInModule && !cfg.NoSMS,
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
	if err == nil && r.OK() {
		c := strings.ReplaceAll(strings.ToUpper(cmd), " ", "")
		switch c {
		case "AT+CFUN=0", "AT+CFUN=4":
			m.setState(func(st *State) { st.RadioOffByUser = true })
		}
		if strings.HasPrefix(c, "ATD") || c == "ATA" || c == "ATH" || c == "AT+CHUP" {
			m.kickCalls() // the call list follows AT+CLCC
		}
	}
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
		m.pdp, m.pdpAct, m.pdpPolls = nil, "", 0 // only the serve loop touches these
		m.callGone()
		m.setState(func(st *State) { *st = State{Error: "module disconnected"} })
		// The archive stays visible (and archive-only messages deletable).
		m.rebuildBox(m.curScope(), baseline.Storage{}, "module disconnected")
	}()
	m.setState(func(st *State) { *st = State{Connected: true, Device: &inf, ConnectedAt: time.Now()} })
	m.smsMu.Lock()
	m.reclaimTried = map[string]bool{} // one try per part per connection
	m.smsMu.Unlock()

	// URCs: forward to subscribers; some of them mean the status changed.
	go func() {
		for line := range s.URCs() {
			m.mu.Lock()
			m.publishLocked(Event{Type: "urc", Line: line, Time: time.Now()})
			m.mu.Unlock()
			if mem, idx, ok := baseline.ParseCMTI(line); ok {
				m.kickSMS(smsJob{mem: mem, index: idx})
			}
			if !m.cfg.NoCalls {
				m.callURC(line)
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
		m.setBox(SMSBox{SIM: scopeFor(id), Off: true, Error: "messages are not read in this mode"})
	case m.smsSetup(ctx, s):
		smsOK = true
		m.fullSync(ctx, s, "")
	default:
		m.rebuildBox(scopeFor(id), baseline.Storage{}, "module does not support PDU-mode SMS")
	}

	if !m.cfg.NoCalls {
		m.callSetup(ctx, s)
		m.audioPrepare(ctx, s)
	}

	tick := time.NewTicker(m.cfg.PollInterval)
	defer tick.Stop()
	callTick := time.NewTicker(callPollEvery)
	defer callTick.Stop()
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
		case <-callTick.C:
			if !m.cfg.NoCalls && m.callBusy() {
				m.pollCalls(ctx, s)
			}
		case <-m.callKick:
			if !m.cfg.NoCalls {
				m.pollCalls(ctx, s)
			}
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
	data := m.pollData(ctx, s)
	m.setState(func(st *State) {
		st.SIM, st.Radio, st.Signal, st.Network, st.Error, st.Ready = sim, radio, sig, netw, "", true
		if radio != nil && *radio == 1 {
			st.RadioOffByUser = false
		}
		if data != nil && data.Up && st.Data != nil && st.Data.Up && st.Data.Since != nil {
			data.Since = st.Data.Since
		} else if data != nil && data.Up {
			now := time.Now()
			data.Since = &now
		}
		st.Data = data
		switch {
		case !netw.Registered():
			st.RegisteredSince = nil
		case st.RegisteredSince == nil:
			now := time.Now()
			st.RegisteredSince = &now
		}
	})
}

// pdpEvery: re-read APNs and addresses at least this often (in polls).
const pdpEvery = 12

// pollData reads which contexts are active (+CGACT?, every poll) and, when
// that changed or now and then, their APNs (+CGDCONT?) and addresses
// (+CGCONTRDP). nil when the module does not answer +CGACT?.
func (m *Manager) pollData(ctx context.Context, s *at.Session) *DataState {
	r, ok := m.exec(ctx, s, "AT+CGACT?")
	if !ok || !r.OK() {
		return nil
	}
	act := baseline.ParseCGACT(r.Lines)
	key := fmt.Sprint(act)
	m.pdpPolls++
	if key != m.pdpAct || m.pdpPolls >= pdpEvery || m.pdp == nil {
		m.pdpAct, m.pdpPolls = key, 0
		var ctxs []baseline.PDPContext
		if r, ok := m.exec(ctx, s, "AT+CGDCONT?"); ok && r.OK() {
			ctxs = baseline.ParseCGDCONT(r.Lines)
		}
		addrs := map[int]baseline.ContextAddrs{}
		anyActive := false
		for _, on := range act {
			anyActive = anyActive || on
		}
		if anyActive {
			if r, ok := m.exec(ctx, s, "AT+CGCONTRDP"); ok && r.OK() {
				addrs = baseline.ParseCGCONTRDP(r.Lines)
			}
		}
		for i := range ctxs {
			if a, ok := addrs[ctxs[i].CID]; ok {
				ctxs[i].Addrs, ctxs[i].DNS = a.Addrs, a.DNS
			}
		}
		if ctxs == nil {
			ctxs = []baseline.PDPContext{}
		}
		m.pdp = ctxs
	}
	d := &DataState{Contexts: append([]baseline.PDPContext(nil), m.pdp...)}
	for i := range d.Contexts {
		c := &d.Contexts[i]
		c.Active = act[c.CID]
		if !c.Active {
			c.Addrs, c.DNS = nil, nil
		}
		if c.Active && !c.IMS {
			d.Up = true
		}
	}
	if len(d.Contexts) == 0 { // +CGDCONT? unanswered: judge by cid 1
		d.Up = act[1]
	}
	return d
}
