package setup

import (
	"context"
	"fmt"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/device"
)

// Report is the wizard's view of one module.
type Report struct {
	Module      string    `json:"module"`
	Host        Host      `json:"host"`
	Items       []Item    `json:"items"`
	Suggestions int       `json:"suggestions"` // fixes offered and not hidden
	Waiting     bool      `json:"waiting"`     // some checks wait; they run again by themselves
	Running     bool      `json:"running"`     // a check is running now
	CheckedAt   time.Time `json:"checked_at,omitzero"`
	Apply       *Progress `json:"apply,omitempty"` // the last (or running) apply
	// FirstTime: this connection is the module's first on this computer;
	// the app opens the wizard for it.
	FirstTime bool `json:"first_time,omitempty"`
}

// Summary is the short form the module list carries, so an app can tell
// whether to bring the wizard up without reading every item.
type Summary struct {
	Checked     bool   `json:"checked"`
	Running     bool   `json:"running,omitempty"`
	Applying    bool   `json:"applying,omitempty"`
	Waiting     bool   `json:"waiting,omitempty"`
	Suggestions int    `json:"suggestions"`
	Network     string `json:"network"` // ok, wait, down, off (radio off), unknown
	SMS         string `json:"sms"`     // ok, wait, down, off, unknown
	FirstTime   bool   `json:"first_time,omitempty"`
	// Attention: show the wizard now (first time here, or suggestions).
	Attention bool `json:"attention,omitempty"`
}

// Summarize boils a report down.
func Summarize(r Report) Summary {
	s := Summary{Checked: !r.CheckedAt.IsZero(), Running: r.Running, Waiting: r.Waiting,
		Suggestions: r.Suggestions, FirstTime: r.FirstTime, Network: "unknown", SMS: "unknown"}
	s.Applying = r.Apply != nil && r.Apply.Running
	byID := map[string]Status{}
	for _, it := range r.Items {
		byID[it.ID] = it.Status
	}
	word := map[Status]string{OK: "ok", Wait: "wait", Info: "down", Failed: "down"}
	// Network: this computer's interface with an address is what counts;
	// where that cannot be checked, the module's own data connection.
	switch nic, data, radio := byID["host_nic"], byID["data"], byID["radio"]; {
	case radio == Info || radio == Suggest:
		s.Network = "off"
	case nic == OK:
		s.Network = "ok"
	case data == Wait:
		s.Network = "wait"
	case nic == Info:
		s.Network = "down"
	case word[data] != "":
		s.Network = word[data]
	}
	switch sms := byID["sms"]; {
	case sms == Skip:
		s.SMS = "off"
	case word[sms] != "":
		s.SMS = word[sms]
	}
	s.Attention = s.Checked && !s.Applying && (s.FirstTime || s.Suggestions > 0)
	return s
}

// Runner keeps one module's report: it checks when the module connects,
// again while checks wait for the network, and on demand.
type Runner struct {
	id      string
	mod     Module
	opt     Options
	publish func(Report)

	// RecheckEvery: how often waiting checks run again; GiveUp: stop
	// re-checking this long after the module connected.
	RecheckEvery time.Duration
	GiveUp       time.Duration

	checkMu  sync.Mutex // one check (or apply) at a time
	mu       sync.Mutex
	rep      Report
	applying bool
	hidden   Dismissals
	// firstTime is worked out once per connection (seenConn).
	firstTime bool
	seenConn  time.Time
	base      context.Context // for applies that outlive a request (set by Watch)
}

// NewRunner returns a runner for one module; publish (may be nil) gets
// every new report.
func NewRunner(id string, mod Module, opt Options, publish func(Report)) *Runner {
	opt.defaults()
	if publish == nil {
		publish = func(Report) {}
	}
	if opt.Store == nil {
		opt.Store = &MemStore{} // remembered only while the program runs
	}
	r := &Runner{id: id, mod: mod, opt: opt, publish: publish, RecheckEvery: 10 * time.Second,
		GiveUp: 5 * time.Minute, rep: Report{Module: id, Host: opt.Host, Items: []Item{}}, hidden: Dismissals{}}
	if d, err := opt.Store.Load(id); err == nil && d != nil {
		r.hidden = d
	}
	return r
}

// Report returns the latest report.
func (r *Runner) Report() Report {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.copyLocked()
}

func (r *Runner) copyLocked() Report {
	rep := r.rep
	rep.Items = append([]Item(nil), r.rep.Items...)
	if r.rep.Apply != nil {
		a := *r.rep.Apply
		a.Steps = append([]Step(nil), a.Steps...)
		rep.Apply = &a
	}
	return rep
}

func (r *Runner) update(fn func(*Report)) Report {
	r.mu.Lock()
	fn(&r.rep)
	rep := r.copyLocked()
	r.mu.Unlock()
	r.publish(rep)
	return rep
}

// Check runs every check now and returns the new report. While changes are
// being applied it returns the current report instead.
func (r *Runner) Check(ctx context.Context) Report {
	if r.isApplying() {
		return r.Report()
	}
	r.checkMu.Lock()
	defer r.checkMu.Unlock()
	return r.checkLocked(ctx)
}

func (r *Runner) checkLocked(ctx context.Context) Report {
	r.update(func(rep *Report) { rep.Running = true })
	if st := r.mod.State(); st.Connected && !st.ConnectedAt.Equal(r.seenConn) {
		r.seenConn = st.ConnectedAt
		_, seen, err := r.opt.Store.FirstSeen(r.id, time.Now())
		r.firstTime = !seen && err == nil
	}
	items := Check(ctx, r.mod, r.opt)
	return r.update(func(rep *Report) {
		rep.Items, rep.Running, rep.CheckedAt, rep.FirstTime = items, false, time.Now(), r.firstTime
		r.applyHidden(rep)
	})
}

// applyHidden marks dismissed items and counts the rest.
func (r *Runner) applyHidden(rep *Report) {
	rep.Suggestions, rep.Waiting = 0, false
	for i := range rep.Items {
		it := &rep.Items[i]
		if it.Status == Suggest {
			it.Dismissible = true // any suggestion can be declined for good
		}
		it.Dismissed = it.Dismissible && r.hidden.Has(it.ID)
		if it.Status == Suggest && !it.Dismissed {
			rep.Suggestions++
		}
		if it.Status == Wait {
			rep.Waiting = true
		}
	}
}

// signature is the part of the state that changes check results.
func signature(st device.State) string {
	reg, ims := st.Network.Registered(), ""
	if st.Network.IMS != nil {
		ims = fmt.Sprint(st.Network.IMS.Registered)
	}
	radio := ""
	if st.Radio != nil {
		radio = fmt.Sprint(*st.Radio)
	}
	prof := ""
	if st.Profile != nil {
		prof = st.Profile.ID
	}
	return fmt.Sprint(st.Connected, st.Ready, st.ConnectedAt.UnixNano(), st.SIM, radio, reg, ims, prof)
}

// Watch checks automatically until ctx ends: once the module's first
// status read is done, when something that matters changes, and every
// RecheckEvery while checks wait. It never changes anything.
func (r *Runner) Watch(ctx context.Context, events <-chan device.Event) {
	r.mu.Lock()
	r.base = ctx
	r.mu.Unlock()
	var (
		last    string
		pending <-chan time.Time
		recheck <-chan time.Time
	)
	schedule := func(d time.Duration) { pending = time.After(d) }
	if st := r.mod.State(); st.Connected && st.Ready {
		last = signature(st)
		schedule(0)
	}
	for {
		select {
		case <-ctx.Done():
			return
		case ev, ok := <-events:
			if !ok {
				return
			}
			if ev.Type != "state" || ev.State == nil {
				continue
			}
			st := *ev.State
			if sig := signature(st); sig != last {
				last = sig
				switch {
				case !st.Connected:
					schedule(0) // shows "not connected"
				case st.Ready:
					schedule(time.Second) // let a burst of changes settle
				}
			}
		case <-pending:
			pending = nil
			if r.isApplying() {
				schedule(2 * time.Second) // the apply checks at its end; look again after
				continue
			}
			rep := r.Check(ctx)
			recheck = nil
			st := r.mod.State()
			if rep.Waiting && st.Connected && time.Since(st.ConnectedAt) < r.GiveUp {
				recheck = time.After(r.RecheckEvery)
			}
		case <-recheck:
			recheck = nil
			schedule(0)
		}
	}
}

func (r *Runner) isApplying() bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.applying
}
