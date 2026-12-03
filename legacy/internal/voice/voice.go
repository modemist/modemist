// Package voice carries the call sound: built-in audio templates, one per
// way a module can hand the sound out (TR3600-5G-Box/voice-call-plan
// §2.4.1). A module profile names its template in voice.audio and gives the
// template's settings in the same section.
//
// A template answers three things: how far the module is (Status, read
// only), what to send after every connect (Prepare, volatile settings that
// need nobody's OK) and the one-time changes the user has to approve
// (Setup). Getting the sound from the module's sound card or stream to the
// user is the audio bridge's job, not the template's.
package voice

import (
	"context"
	"fmt"
	"strings"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/profile"
)

// States of a module's call audio.
const (
	StateNotDescribed = "not_described" // the profile says nothing about calls
	StateUnsupported  = "unsupported"   // template none: calls without sound only
	StateNotBuilt     = "not_built"     // the template is named but not written yet
	StateNeedsSetup   = "needs_setup"   // one-time changes wait for the user's OK (Steps)
	StateModuleReady  = "module_ready"  // the module side is done
	StateError        = "error"
)

// Status is how far a module's call audio is.
type Status struct {
	Template string `json:"template,omitempty"`
	State    string `json:"state"`
	Reason   string `json:"reason,omitempty"`
	Steps    []Step `json:"steps,omitempty"` // with needs_setup
}

// Step is a one-time change the user approves.
type Step struct {
	ID       string   `json:"id"`
	Title    string   `json:"title"`
	Commands []string `json:"commands"`
	Restart  bool     `json:"restart,omitempty"` // takes effect after the module restarts
	Risky    bool     `json:"risky,omitempty"`   // the user must confirm it explicitly
	Why      string   `json:"why,omitempty"`
}

// Module is what a template may do on the module: send AT commands. The
// commands a template sends are built in code, not typed by a user.
type Module interface {
	Exec(ctx context.Context, cmd string, timeout time.Duration) (at.Response, error)
}

// Template is one way of carrying the call sound.
type Template interface {
	// CheckParams checks the template's settings in a profile.
	CheckParams(v *profile.Voice) error
	// Status reads how far the module is, without changing anything.
	Status(ctx context.Context, m Module, v *profile.Voice) Status
	// Prepare sends what must be sent after every connect (settings the
	// module forgets), then returns the status.
	Prepare(ctx context.Context, m Module, v *profile.Voice) Status
}

// ErrStep is a setup request that does not match an offered step.
type ErrStep struct{ Reason string }

func (e *ErrStep) Error() string { return e.Reason }

// ErrConfirm: a risky step was asked for without confirm.
type ErrConfirm struct{ Steps []Step }

func (e *ErrConfirm) Error() string {
	var ids []string
	for _, s := range e.Steps {
		ids = append(ids, s.ID)
	}
	return "needs confirmation: " + strings.Join(ids, ", ")
}

var templates = map[string]Template{
	"none":           none{},
	"uac_at":         uacAT{},
	"pcm_serial_at":  notBuilt{"pcm_serial_at"},
	"root_uac_route": notBuilt{"root_uac_route"},
	"root_program":   notBuilt{"root_program"},
}

// For returns the template a profile names; nil when the profile does not
// describe calls.
func For(v *profile.Voice) Template {
	if v == nil {
		return nil
	}
	return templates[v.Audio]
}

// CheckProfile checks a profile's template settings.
func CheckProfile(p *profile.Profile) error {
	if p == nil || p.Voice == nil {
		return nil
	}
	t := For(p.Voice)
	if t == nil {
		return fmt.Errorf("%s: no audio template %q", p.ID, p.Voice.Audio)
	}
	if err := t.CheckParams(p.Voice); err != nil {
		return fmt.Errorf("%s: voice: %w", p.ID, err)
	}
	return nil
}

// StatusOf reads the status of a module's call audio.
func StatusOf(ctx context.Context, m Module, v *profile.Voice) Status {
	return run(v, func(t Template) Status { return t.Status(ctx, m, v) })
}

// Prepare sends the per-connect settings and returns the status.
func Prepare(ctx context.Context, m Module, v *profile.Voice) Status {
	return run(v, func(t Template) Status { return t.Prepare(ctx, m, v) })
}

func run(v *profile.Voice, fn func(Template) Status) Status {
	t := For(v)
	if t == nil {
		return Status{State: StateNotDescribed, Reason: "the module profile does not say how calls work on this module"}
	}
	if err := t.CheckParams(v); err != nil {
		return Status{Template: v.Audio, State: StateError, Reason: "the profile's voice settings: " + err.Error()}
	}
	st := fn(t)
	st.Template = v.Audio
	return st
}

// Setup sends the steps the user picked (all offered steps when ids is
// empty). Risky steps need confirm. It returns whether the module must
// restart for them to take effect.
func Setup(ctx context.Context, m Module, v *profile.Voice, ids []string, confirm bool) (restart bool, err error) {
	st := StatusOf(ctx, m, v)
	if st.State != StateNeedsSetup {
		return false, &ErrStep{"nothing to set up (" + st.State + ")"}
	}
	var pick []Step
	for _, s := range st.Steps {
		if len(ids) == 0 || contains(ids, s.ID) {
			pick = append(pick, s)
		}
	}
	if len(pick) == 0 || (len(ids) > 0 && len(pick) != len(ids)) {
		return false, &ErrStep{"unknown step; offered: " + stepIDs(st.Steps)}
	}
	var risky []Step
	for _, s := range pick {
		if s.Risky {
			risky = append(risky, s)
		}
	}
	if len(risky) > 0 && !confirm {
		return false, &ErrConfirm{risky}
	}
	for _, s := range pick {
		for _, c := range s.Commands {
			r, err := m.Exec(ctx, c, 15*time.Second)
			if err != nil {
				return restart, fmt.Errorf("%s: %w", c, err)
			}
			if !r.OK() {
				return restart, fmt.Errorf("%s: %s", c, r.Final)
			}
		}
		restart = restart || s.Restart
	}
	return restart, nil
}

func contains(list []string, s string) bool {
	for _, x := range list {
		if x == s {
			return true
		}
	}
	return false
}

func stepIDs(steps []Step) string {
	var ids []string
	for _, s := range steps {
		ids = append(ids, s.ID)
	}
	return strings.Join(ids, ", ")
}

// ------------------------------------------------------------------ none

// none: the module cannot hand out the call sound (case ③).
type none struct{}

func (none) CheckParams(v *profile.Voice) error { return noParams(v) }

func (none) Status(_ context.Context, _ Module, v *profile.Voice) Status {
	return Status{State: StateUnsupported, Reason: v.Reason}
}

func (n none) Prepare(ctx context.Context, m Module, v *profile.Voice) Status {
	return n.Status(ctx, m, v)
}

// ------------------------------------------------------------------ not built yet

type notBuilt struct{ name string }

func (notBuilt) CheckParams(*profile.Voice) error { return nil } // checked when the template is written

func (n notBuilt) Status(context.Context, Module, *profile.Voice) Status {
	return Status{State: StateNotBuilt, Reason: "the " + n.name + " audio template is not written yet"}
}

func (n notBuilt) Prepare(ctx context.Context, m Module, v *profile.Voice) Status {
	return n.Status(ctx, m, v)
}

func noParams(v *profile.Voice) error {
	for k := range v.Params {
		return fmt.Errorf("unknown setting %q", k)
	}
	return nil
}
