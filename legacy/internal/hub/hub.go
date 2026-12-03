// Package hub runs every module plugged into this computer: it scans for
// devices, opens their AT port, tells modules apart by IMEI and keeps one
// device.Manager per module. A module that reboots or changes its USB mode
// comes back with a new USB address (and on Fibocom a new PID) but the
// same IMEI, so it gets its old manager back.
package hub

import (
	"context"
	"errors"
	"fmt"
	"io"
	"sort"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/baseline"
	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/setup"
)

// Config configures a Hub.
type Config struct {
	Scanner      device.Scanner
	ScanInterval time.Duration // default 2 s
	CmdTimeout   time.Duration // for reading the IMEI; default 3 s
	RetryMax     time.Duration // longest wait before opening a failed device again; default 30 s
	// Manager is the template for each module's manager; Open is unused
	// and Logf gets the module id as a prefix.
	Manager device.Config
	// Setup configures each module's setup wizard (host, waits).
	Setup setup.Options
	Logf  func(format string, args ...any)
}

// ModuleInfo is one module in the list.
type ModuleInfo struct {
	ID        string    `json:"id"` // short hash of the IMEI; stays the same across reboots
	Connected bool      `json:"connected"`
	Name      string    `json:"name,omitempty"`
	Model     string    `json:"model,omitempty"`
	IMEI      string    `json:"imei,omitempty"`
	Port      string    `json:"port,omitempty"`
	USB       string    `json:"usb,omitempty"` // BUS.ADDR while connected
	Profile   string    `json:"profile,omitempty"`
	LastSeen  time.Time `json:"last_seen"`
	// Setup is the setup wizard in short: whether network and SMS work and
	// whether the app should bring the wizard up (Attention).
	Setup *setup.Summary `json:"setup,omitempty"`
}

// DeviceInfo is a plugged-in device that is not (or not yet) a module.
type DeviceInfo struct {
	device.Candidate
	Status string `json:"status"` // probing, failed, no_at, duplicate
	Error  string `json:"error,omitempty"`
}

// List is what GET /api/v1/modules returns.
type List struct {
	Modules []ModuleInfo `json:"modules"`
	Devices []DeviceInfo `json:"devices"`
}

// Event is a manager event stamped with its module, or a list change.
type Event struct {
	Type    string            `json:"type"` // state, urc, sms, call, modules, setup
	Module  string            `json:"module,omitempty"`
	State   *device.State     `json:"state,omitempty"`
	SMS     *device.SMSBox    `json:"sms,omitempty"`
	Call    *device.CallState `json:"call,omitempty"`
	Line    string            `json:"line,omitempty"`
	Modules *List             `json:"modules,omitempty"`
	Setup   *setup.Report     `json:"setup,omitempty"`
	Time    time.Time         `json:"time"`
}

// Module is one module the hub knows.
type Module struct {
	*device.Manager // the module's live state, AT, SMS and features
	ID              string

	hub       *Hub
	connected bool
	key       string
	info      device.Info
	imei      string
	lastSeen  time.Time
	setup     *setup.Runner
}

// Hub finds modules and runs them.
type Hub struct {
	cfg Config

	mu      sync.Mutex
	mods    map[string]*Module
	order   []string               // ids in the order they were first seen
	busy    map[string]bool        // keys being probed or attached
	failed  map[string]*failure    // keys that could not be opened
	devices map[string]*DeviceInfo // keys shown in List.Devices
	subs    map[chan Event]struct{}
	ctx     context.Context
	onNew   []func(*Module) // called once per new module (setup hooks)
	wg      sync.WaitGroup  // probes and connections, so Run can wait for them
}

type failure struct {
	until time.Time
	wait  time.Duration
	msg   string
}

// New returns a Hub; call Run to start it.
func New(cfg Config) *Hub {
	if cfg.ScanInterval <= 0 {
		cfg.ScanInterval = 2 * time.Second
	}
	if cfg.CmdTimeout <= 0 {
		cfg.CmdTimeout = 3 * time.Second
	}
	if cfg.RetryMax <= 0 {
		cfg.RetryMax = 30 * time.Second
	}
	if cfg.Logf == nil {
		cfg.Logf = func(string, ...any) {}
	}
	return &Hub{
		cfg: cfg, mods: map[string]*Module{}, busy: map[string]bool{}, failed: map[string]*failure{},
		devices: map[string]*DeviceInfo{}, subs: map[chan Event]struct{}{},
	}
}

// ModuleID turns an IMEI (or another stable key) into the short id used in
// URLs, so the IMEI itself never appears there.
func ModuleID(key string) string { return device.ModuleID(key) }

// Run scans until ctx is done.
func (h *Hub) Run(ctx context.Context) {
	h.mu.Lock()
	h.ctx = ctx
	h.mu.Unlock()
	tick := time.NewTicker(h.cfg.ScanInterval)
	defer tick.Stop()
	for {
		h.scan(ctx)
		select {
		case <-ctx.Done():
			h.wg.Wait() // every port closed: the caller may close USB now
			return
		case <-tick.C:
		}
	}
}

// Rescan scans now instead of at the next tick (tests, after a reboot).
func (h *Hub) Rescan() {
	h.mu.Lock()
	ctx := h.ctx
	h.mu.Unlock()
	if ctx != nil {
		h.scan(ctx)
	}
}

func (h *Hub) scan(ctx context.Context) {
	if ctx.Err() != nil {
		return
	}
	cands, err := h.cfg.Scanner.Scan()
	if err != nil {
		h.cfg.Logf("scan: %v", err)
		return
	}
	now := time.Now()
	present := map[string]bool{}
	changed := false
	h.mu.Lock()
	for _, c := range cands {
		present[c.Key] = true
		if c.NoAT {
			if d, ok := h.devices[c.Key]; !ok || d.Status != "no_at" {
				h.devices[c.Key] = &DeviceInfo{Candidate: c, Status: "no_at", Error: c.Reason}
				h.cfg.Logf("%s (%s): %s", c.Key, c.Name, c.Reason)
				changed = true
			}
			continue
		}
		if h.busy[c.Key] {
			continue
		}
		if f := h.failed[c.Key]; f != nil && now.Before(f.until) {
			continue
		}
		h.busy[c.Key] = true
		h.devices[c.Key] = &DeviceInfo{Candidate: c, Status: "probing"}
		changed = true
		h.wg.Add(1)
		go func() {
			defer h.wg.Done()
			h.probe(ctx, c)
		}()
	}
	for k := range h.failed {
		if !present[k] {
			delete(h.failed, k)
		}
	}
	for k := range h.devices {
		if !present[k] && !h.busy[k] {
			delete(h.devices, k)
			changed = true
		}
	}
	h.mu.Unlock()
	if changed {
		h.publishList()
	}
}

// probe opens a new device, reads its IMEI and hands it to its manager.
func (h *Hub) probe(ctx context.Context, c device.Candidate) {
	rw, info, err := h.cfg.Scanner.Open(c)
	if err != nil {
		h.fail(c, "failed", err.Error())
		return
	}
	if info.Name == "" {
		info.Name = c.Name
	}
	s := at.NewSession(rw)
	_, _ = s.Exec(ctx, "AT", h.cfg.CmdTimeout) // sync; the first answer may carry junk
	imei := ""
	if r, err := s.Exec(ctx, "AT+CGSN", h.cfg.CmdTimeout); err == nil && r.OK() {
		imei = baseline.ParseIMEI(r.Lines)
	}
	if ctx.Err() != nil {
		s.Close()
		h.release(c.Key)
		return
	}
	idKey := "imei:" + imei
	if imei == "" {
		// No IMEI: known only while it stays plugged in.
		idKey = "usb:" + c.Key
	}
	mod, isNew := h.module(ctx, ModuleID(idKey))
	h.mu.Lock()
	if mod.connected {
		h.mu.Unlock()
		s.Close()
		h.fail(c, "duplicate", "another port of a module that is already connected")
		return
	}
	mod.connected, mod.key, mod.info, mod.imei, mod.lastSeen = true, c.Key, info, imei, time.Now()
	delete(h.devices, c.Key)
	delete(h.failed, c.Key)
	hooks := h.onNew
	h.mu.Unlock()
	if isNew {
		for _, fn := range hooks {
			fn(mod)
		}
	}
	h.publishList()
	h.wg.Add(1)
	go func() {
		defer h.wg.Done()
		if err := mod.Attach(ctx, s, info); err != nil {
			h.cfg.Logf("[%s] %v", mod.ID, err)
		}
		h.mu.Lock()
		mod.connected, mod.key, mod.lastSeen = false, "", time.Now()
		h.mu.Unlock()
		h.release(c.Key)
		h.publishList()
	}()
}

func (h *Hub) release(key string) {
	h.mu.Lock()
	delete(h.busy, key)
	delete(h.devices, key)
	h.mu.Unlock()
}

// fail remembers that a device could not be used and when to try again.
func (h *Hub) fail(c device.Candidate, status, msg string) {
	h.mu.Lock()
	f := h.failed[c.Key]
	if f == nil {
		f = &failure{wait: h.cfg.ScanInterval}
		h.failed[c.Key] = f
	} else if f.wait < h.cfg.RetryMax {
		f.wait *= 2
		if f.wait > h.cfg.RetryMax {
			f.wait = h.cfg.RetryMax
		}
	}
	f.until = time.Now().Add(f.wait)
	if msg != f.msg {
		h.cfg.Logf("%s (%s): %s", c.Key, c.Name, msg)
		f.msg = msg
	}
	delete(h.busy, c.Key)
	h.devices[c.Key] = &DeviceInfo{Candidate: c, Status: status, Error: msg}
	h.mu.Unlock()
	h.publishList()
}

// module returns the module with this id, creating it if needed.
func (h *Hub) module(ctx context.Context, id string) (*Module, bool) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if m, ok := h.mods[id]; ok {
		return m, false
	}
	cfg := h.cfg.Manager
	cfg.Open = func() (io.ReadWriteCloser, device.Info, error) { return nil, device.Info{}, errors.New("hub-managed") }
	logf := h.cfg.Logf
	cfg.Logf = func(format string, args ...any) { logf("[%s] "+format, append([]any{id}, args...)...) }
	mod := &Module{ID: id, Manager: device.NewManager(cfg), hub: h}
	h.mods[id] = mod
	h.order = append(h.order, id)
	events, _ := mod.Manager.Subscribe()
	go func() {
		listed := "" // model and profile shown in the list
		for ev := range events {
			h.publish(Event{Type: ev.Type, Module: id, State: ev.State, SMS: ev.SMS, Call: ev.Call, Line: ev.Line, Time: ev.Time})
			if ev.State != nil && ev.State.Connected {
				key := ev.State.Identity.Model
				if ev.State.Profile != nil {
					key += "/" + ev.State.Profile.ID
				}
				if key != listed {
					listed = key
					h.publishList()
				}
			}
		}
	}()
	var (
		sumMu   sync.Mutex
		lastSum setup.Summary
	)
	mod.setup = setup.NewRunner(id, mod.Manager, h.cfg.Setup, func(r setup.Report) {
		h.publish(Event{Type: "setup", Module: id, Setup: &r, Time: time.Now()})
		sum := setup.Summarize(r)
		sumMu.Lock()
		changed := sum != lastSum
		lastSum = sum
		sumMu.Unlock()
		if changed { // the list carries the summary
			h.publishList()
		}
	})
	watch, _ := mod.Manager.Subscribe()
	go mod.setup.Watch(ctx, watch)
	return mod, true
}

// OnNewModule registers a hook that runs once for every module the hub
// creates (before its manager first connects).
func (h *Hub) OnNewModule(fn func(*Module)) {
	h.mu.Lock()
	h.onNew = append(h.onNew, fn)
	h.mu.Unlock()
}

// Module returns a module by id.
func (h *Hub) Module(id string) (*Module, bool) {
	h.mu.Lock()
	defer h.mu.Unlock()
	m, ok := h.mods[id]
	return m, ok
}

// Modules returns every known module, in the order they were first seen.
func (h *Hub) Modules() []*Module {
	h.mu.Lock()
	defer h.mu.Unlock()
	out := make([]*Module, 0, len(h.order))
	for _, id := range h.order {
		out = append(out, h.mods[id])
	}
	return out
}

// Info describes the module for the list.
func (m *Module) Info() ModuleInfo {
	st := m.State()
	var sum *setup.Summary
	if m.setup != nil {
		s := setup.Summarize(m.setup.Report())
		sum = &s
	}
	m.hub.mu.Lock()
	defer m.hub.mu.Unlock()
	mi := ModuleInfo{ID: m.ID, Connected: m.connected, Name: m.info.Name, Model: st.Identity.Model,
		IMEI: m.imei, LastSeen: m.lastSeen, Setup: sum}
	if m.connected {
		mi.Port, mi.USB = m.info.Port, m.info.Key
	}
	if st.Profile != nil {
		mi.Profile = st.Profile.ID
	}
	return mi
}

// Connected reports whether the module is plugged in and its port open.
func (m *Module) Connected() bool {
	m.hub.mu.Lock()
	defer m.hub.mu.Unlock()
	return m.connected
}

// USB returns the device's USB info while it is connected.
func (m *Module) USB() (device.Info, bool) {
	m.hub.mu.Lock()
	defer m.hub.mu.Unlock()
	return m.info, m.connected
}

// List returns the modules and the devices that are not modules (yet).
func (h *Hub) List() List {
	out := List{Modules: []ModuleInfo{}, Devices: []DeviceInfo{}}
	for _, m := range h.Modules() {
		out.Modules = append(out.Modules, m.Info())
	}
	h.mu.Lock()
	for _, d := range h.devices {
		out.Devices = append(out.Devices, *d)
	}
	h.mu.Unlock()
	sort.Slice(out.Devices, func(i, j int) bool { return out.Devices[i].Key < out.Devices[j].Key })
	return out
}

// Subscribe returns all modules' events plus list changes. Slow
// subscribers lose events rather than blocking the modules.
func (h *Hub) Subscribe() (<-chan Event, func()) {
	ch := make(chan Event, 128)
	h.mu.Lock()
	h.subs[ch] = struct{}{}
	h.mu.Unlock()
	return ch, func() {
		h.mu.Lock()
		if _, ok := h.subs[ch]; ok {
			delete(h.subs, ch)
			close(ch)
		}
		h.mu.Unlock()
	}
}

func (h *Hub) publish(ev Event) {
	h.mu.Lock()
	defer h.mu.Unlock()
	for ch := range h.subs {
		select {
		case ch <- ev:
		default:
		}
	}
}

func (h *Hub) publishList() {
	l := h.List()
	h.publish(Event{Type: "modules", Modules: &l, Time: time.Now()})
}

// SetupReport returns the setup wizard's latest report for the module.
func (m *Module) SetupReport() setup.Report { return m.setup.Report() }

// CheckSetup runs the setup checks now (read-only).
func (m *Module) CheckSetup(ctx context.Context) setup.Report { return m.setup.Check(ctx) }

// ApplySetup applies the chosen setup suggestions in the background (see
// setup.Runner.Apply); progress comes as "setup" events.
func (m *Module) ApplySetup(items []string, inputs map[string]string, force bool) error {
	return m.setup.Apply(items, inputs, force)
}

// DismissSetup hides a setup item for this module on this computer
// (hide=false shows it again).
func (m *Module) DismissSetup(item string, hide bool) (setup.Report, error) {
	return m.setup.Dismiss(item, hide)
}

// String is for logs.
func (m *Module) String() string { return fmt.Sprintf("module %s", m.ID) }
