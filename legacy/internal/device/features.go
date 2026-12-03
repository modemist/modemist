package device

import (
	"context"
	"errors"
	"fmt"
	"sort"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/internal/profile"
)

// ProfileInfo says which profile the connected module uses.
type ProfileInfo struct {
	ID   string `json:"id"`
	Name string `json:"name"`
	File string `json:"file"`
}

// FeatureInfo describes a feature for the UI.
type FeatureInfo struct {
	Name     string                   `json:"name"`
	Doc      string                   `json:"doc,omitempty"`
	Source   string                   `json:"source,omitempty"`
	Verified bool                     `json:"verified"`
	Query    bool                     `json:"query"`
	Variants []string                 `json:"variants,omitempty"`
	Params   map[string]profile.Param `json:"params,omitempty"`
	Reboot   bool                     `json:"reboot,omitempty"`
	Saved    *bool                    `json:"saved,omitempty"`
	Level    string                   `json:"level,omitempty"`
	Reason   string                   `json:"reason,omitempty"`
}

// Features is the feature list of the connected module.
type Features struct {
	Profile  *ProfileInfo      `json:"profile,omitempty"`
	USBModes []profile.USBMode `json:"usb_modes,omitempty"`
	Prefer   map[string]int    `json:"usb_prefer,omitempty"`
	Features []FeatureInfo     `json:"features"`
}

// ErrNoProfile means no profile matched the connected module.
var ErrNoProfile = errors.New("no profile for this module (only standard commands are available)")

func (m *Manager) current() (*profile.Profile, *at.Session) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.prof, m.sess
}

// Profile returns the connected module's profile (nil = none matched, or
// not connected).
func (m *Manager) Profile() *profile.Profile {
	p, _ := m.current()
	return p
}

// Features lists what the connected module's profile offers.
func (m *Manager) Features() Features {
	p, _ := m.current()
	out := Features{Features: []FeatureInfo{}}
	if p == nil {
		return out
	}
	out.Profile = &ProfileInfo{ID: p.ID, Name: p.Name, File: p.File}
	out.USBModes, out.Prefer = p.USBModes, p.USBPrefer
	for _, name := range p.FeatureNames() {
		f := p.Features[name]
		out.Features = append(out.Features, FeatureInfo{
			Name: name, Doc: f.Doc, Source: f.Source, Verified: f.Verified, Query: len(f.Query) > 0,
			Variants: p.Variants(name), Params: f.Params, Reboot: f.Reboot, Saved: f.Saved,
			Level: f.Level, Reason: f.Reason,
		})
	}
	sort.Slice(out.Features, func(i, j int) bool { return out.Features[i].Name < out.Features[j].Name })
	return out
}

// QueryFeature runs a feature's query commands and returns parsed records.
func (m *Manager) QueryFeature(ctx context.Context, name string) (profile.Result, error) {
	p, s := m.current()
	if s == nil {
		return profile.Result{}, ErrNotConnected
	}
	if p == nil {
		return profile.Result{}, ErrNoProfile
	}
	return p.Query(ctx, s, name)
}

// SetResult is what a feature change did.
type SetResult struct {
	Commands  []string      `json:"commands"`
	Responses []at.Response `json:"responses"`
	Reboot    bool          `json:"reboot,omitempty"` // takes effect after a module reboot
}

// guardFor combines the built-in rules, the profile's rules and the
// feature's own level for one command.
func (m *Manager) guardFor(p *profile.Profile, cmd string) guard.Finding {
	if p == nil {
		return guard.Check(cmd)
	}
	return guard.CheckWith(cmd, p.GuardRules())
}

// SetPlan is what a feature change would send and how risky it is.
type SetPlan struct {
	Commands []string      `json:"commands"`
	Risk     guard.Finding `json:"-"`
	Reboot   bool          `json:"reboot,omitempty"`
}

// PlanSet renders a feature change and judges its risk without sending
// anything.
func (m *Manager) PlanSet(name, variant string, params map[string]any) (SetPlan, error) {
	p, _ := m.current()
	if p == nil {
		return SetPlan{}, ErrNoProfile
	}
	return m.planSet(p, name, variant, params)
}

func (m *Manager) planSet(p *profile.Profile, name, variant string, params map[string]any) (SetPlan, error) {
	f := p.Features[name]
	if f == nil {
		return SetPlan{}, profile.ErrNoFeature{Name: name}
	}
	cmds, err := p.BuildSet(name, variant, params)
	if err != nil {
		return SetPlan{}, fmt.Errorf("%w: %v", ErrBadRequest, err)
	}
	// The feature's own risk, then each command against the guard rules.
	worst := guard.Finding{}
	if lvl, _ := guard.ParseLevel(f.Level); lvl > worst.Level {
		worst = guard.Finding{Level: lvl, Reason: f.Reason}
	}
	if name == "usb_mode" {
		if v, ok := params["value"]; ok {
			for _, mode := range p.USBModes {
				if fmt.Sprint(mode.Value) != fmt.Sprint(v) {
					continue
				}
				if mode.NoAT && worst.Level < guard.Danger {
					worst = guard.Finding{Level: guard.Danger, Reason: fmt.Sprintf("USB mode %s has no AT port; you may not be able to switch back from this computer", mode.Name)}
				}
				if lvl, _ := guard.ParseLevel(mode.Level); lvl > worst.Level {
					worst = guard.Finding{Level: lvl, Reason: mode.Reason}
				}
			}
		}
	}
	for _, c := range cmds {
		if g := m.guardFor(p, c); g.Level > worst.Level {
			worst = g
		}
	}
	return SetPlan{Commands: cmds, Risk: worst, Reboot: f.Reboot}, nil
}

// SetFeature changes a setting through the profile. Risky changes need
// force; blocked commands are never sent.
func (m *Manager) SetFeature(ctx context.Context, name, variant string, params map[string]any, force bool) (SetResult, error) {
	p, s := m.current()
	if s == nil {
		return SetResult{}, ErrNotConnected
	}
	if p == nil {
		return SetResult{}, ErrNoProfile
	}
	plan, err := m.planSet(p, name, variant, params)
	if err != nil {
		return SetResult{}, err
	}
	cmds, worst, f := plan.Commands, plan.Risk, p.Features[name]
	if worst.Level == guard.Block || (worst.Level >= guard.Warn && !force) {
		return SetResult{Commands: cmds}, &GuardError{worst}
	}
	res := SetResult{Commands: cmds, Reboot: f.Reboot}
	timeout := f.Timeout.D(15 * time.Second)
	for _, c := range cmds {
		r, err := s.Exec(ctx, c, timeout)
		res.Responses = append(res.Responses, r)
		if err != nil && f.MayNotAnswer && errors.Is(err, at.ErrTimeout) {
			continue // e.g. AT+CFUN=15 resets before answering
		}
		if err != nil {
			return res, err
		}
		if !r.OK() {
			return res, fmt.Errorf("%s: %s", c, r.Final)
		}
	}
	m.Refresh()
	return res, nil
}

// ErrBadRequest marks invalid variants or parameters.
var ErrBadRequest = errors.New("bad request")
