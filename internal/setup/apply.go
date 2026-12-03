package setup

import (
	"context"
	"errors"
	"fmt"
	"regexp"
	"slices"
	"strings"
	"time"
)

// Progress is what an apply did (or is doing).
type Progress struct {
	Running   bool      `json:"running"`
	Items     []string  `json:"items"`
	Steps     []Step    `json:"steps"`
	Error     string    `json:"error,omitempty"`
	StartedAt time.Time `json:"started_at"`
	DoneAt    time.Time `json:"done_at,omitzero"`
}

// Step is one line of progress.
type Step struct {
	Item   string `json:"item,omitempty"`
	Title  string `json:"title"`
	Status string `json:"status"` // running, done, skipped, failed
	Detail string `json:"detail,omitempty"`
}

// Confirm is a risky fix the user has to confirm (apply again with force).
type Confirm struct {
	Item   string `json:"item"`
	Level  string `json:"level"`
	Reason string `json:"reason"`
}

// NeedsConfirm is returned before anything is sent when some fixes are
// risky and force was not given.
type NeedsConfirm struct{ Items []Confirm }

func (e *NeedsConfirm) Error() string {
	var parts []string
	for _, c := range e.Items {
		parts = append(parts, c.Item+": "+c.Reason)
	}
	return "needs confirmation: " + strings.Join(parts, "; ")
}

// NeedsInput is returned before anything is sent when a chosen fix needs a
// value the user did not give (or gave in a form that is not accepted).
type NeedsInput struct {
	Item  string `json:"item"`
	Input Input  `json:"input"`
	Why   string `json:"why"`
}

func (e *NeedsInput) Error() string {
	return fmt.Sprintf("%s: %s %s", e.Item, e.Input.Label, e.Why)
}

// withInputs returns the fix with {name} replaced by checked user values.
func withInputs(item string, f *Fix, inputs map[string]string) (*Fix, error) {
	if len(f.Inputs) == 0 {
		return f, nil
	}
	out := *f
	out.Commands = append([]string(nil), f.Commands...)
	for _, in := range f.Inputs {
		v := strings.TrimSpace(inputs[in.Name])
		if v == "" {
			return nil, &NeedsInput{Item: item, Input: in, Why: "is needed"}
		}
		if ok, _ := regexp.MatchString(in.Pattern, v); !ok {
			return nil, &NeedsInput{Item: item, Input: in, Why: "is not accepted: " + v}
		}
		for i := range out.Commands {
			out.Commands[i] = strings.ReplaceAll(out.Commands[i], "{"+in.Name+"}", v)
		}
	}
	return &out, nil
}

// Errors from Apply that the caller should show as they are.
var (
	ErrApplying     = errors.New("already applying changes to this module")
	ErrNothingToFix = errors.New("none of these items has a suggested change")
	ErrNotConnected = errors.New("module not connected")
)

// Timing of the restart; tests shorten them.
var (
	dropWait   = 20 * time.Second // the module should leave USB this soon after the restart command
	backWait   = 90 * time.Second // and be back (and read) within this
	settleWait = 3 * time.Second  // serial port: wait this long before asking whether it is back
)

// Apply checks again, then (in the background, under the runner's context)
// applies the fixes of the chosen items that are still needed, restarts the
// module once if any of them needs it, waits for it to come back and checks
// again. Risky fixes need force; fixes with inputs need their values.
// Progress is in Report().Apply.
func (r *Runner) Apply(items []string, inputs map[string]string, force bool) error {
	r.mu.Lock()
	if r.applying {
		r.mu.Unlock()
		return ErrApplying
	}
	r.applying = true
	ctx := r.base
	r.mu.Unlock()
	if ctx == nil {
		ctx = context.Background()
	}
	if !r.mod.State().Connected {
		r.endApplying()
		return ErrNotConnected
	}
	r.checkMu.Lock()
	rep := r.checkLocked(ctx) // fresh values: what is already right is not written
	var chosen []Item
	var confirm []Confirm
	reboot := false
	for _, it := range rep.Items {
		if !slices.Contains(items, it.ID) || it.Status != Suggest || it.Fix == nil {
			continue
		}
		fix, err := withInputs(it.ID, it.Fix, inputs)
		if err != nil {
			r.checkMu.Unlock()
			r.endApplying()
			return err
		}
		it.Fix = fix
		chosen = append(chosen, it)
		if it.Fix.Level != "" {
			confirm = append(confirm, Confirm{Item: it.ID, Level: it.Fix.Level, Reason: it.Fix.Reason})
		}
		reboot = reboot || it.Fix.Reboot
	}
	if reboot && r.opt.Pinned != "" {
		confirm = append(confirm, Confirm{Item: "restart", Level: "warning",
			Reason: "Modemist was started with " + r.opt.Pinned + "; the module may not match it after the restart"})
	}
	switch {
	case len(chosen) == 0:
		r.checkMu.Unlock()
		r.endApplying()
		return ErrNothingToFix
	case len(confirm) > 0 && !force:
		r.checkMu.Unlock()
		r.endApplying()
		return &NeedsConfirm{Items: confirm}
	}
	r.update(func(rep *Report) {
		rep.Apply = &Progress{Running: true, Items: items, StartedAt: time.Now(), Steps: []Step{}}
	})
	go func() {
		defer r.checkMu.Unlock()
		r.run(ctx, chosen)
	}()
	return nil
}

func (r *Runner) endApplying() {
	r.mu.Lock()
	r.applying = false
	r.mu.Unlock()
}

// step adds or updates the last progress line.
func (r *Runner) step(s Step, replaceLast bool) {
	r.update(func(rep *Report) {
		if rep.Apply == nil {
			return
		}
		if replaceLast && len(rep.Apply.Steps) > 0 {
			rep.Apply.Steps[len(rep.Apply.Steps)-1] = s
			return
		}
		rep.Apply.Steps = append(rep.Apply.Steps, s)
	})
}

func (r *Runner) finish(errText string) {
	r.mu.Lock()
	r.applying = false
	r.mu.Unlock()
	r.update(func(rep *Report) {
		if rep.Apply != nil {
			rep.Apply.Running, rep.Apply.Error, rep.Apply.DoneAt = false, errText, time.Now()
		}
	})
}

// run sends the fixes, restarts once and checks again. checkMu is held.
func (r *Runner) run(ctx context.Context, chosen []Item) {
	reboot, failed := false, []string{}
	for _, it := range chosen {
		st := Step{Item: it.ID, Title: it.Title, Status: "running", Detail: strings.Join(it.Fix.Commands, " ; ")}
		r.step(st, false)
		var err error
		if it.Fix.Feature == "" {
			for _, c := range it.Fix.Commands {
				resp, e := r.mod.Exec(ctx, c, 15*time.Second, true, "")
				if e == nil && !resp.OK() {
					e = fmt.Errorf("%s: %s", c, resp.Final)
				}
				if e != nil {
					err = e
					break
				}
			}
		} else {
			_, err = r.mod.SetFeature(ctx, it.Fix.Feature, it.Fix.Variant, it.Fix.Params, true)
		}
		if err != nil {
			st.Status, st.Detail = "failed", err.Error()
			failed = append(failed, it.Title)
		} else {
			st.Status = "done"
			reboot = reboot || it.Fix.Reboot
		}
		r.step(st, true)
	}
	errText := ""
	if len(failed) > 0 {
		errText = "failed: " + strings.Join(failed, ", ")
	}
	if reboot {
		if err := r.restart(ctx); err != nil {
			if errText != "" {
				errText += "; "
			}
			errText += err.Error()
			r.finish(errText)
			return
		}
	}
	r.step(Step{Title: "Check again", Status: "running"}, false)
	r.checkLocked(ctx)
	r.step(Step{Title: "Check again", Status: "done"}, true)
	r.finish(errText)
}

// restart sends the profile's reboot command and waits for the module to
// leave and come back (the hub gives it back to this runner by IMEI).
func (r *Runner) restart(ctx context.Context) error {
	st := Step{Title: "Restart the module", Status: "running"}
	r.step(st, false)
	prof := r.mod.Profile()
	if prof == nil || prof.Features["reboot"] == nil {
		st.Status, st.Detail = "failed", "the module profile has no restart command; unplug the module and plug it in again"
		r.step(st, true)
		return errors.New("restart needed")
	}
	before := r.mod.State().ConnectedAt
	sent := time.Now()
	if _, err := r.mod.SetFeature(ctx, "reboot", "", nil, true); err != nil {
		// The module may reset before its OK gets out.
		st.Detail = "no answer to the restart command (" + err.Error() + "); waiting anyway"
	}
	st.Detail = strings.TrimSpace(st.Detail + " waiting for the module to come back")
	r.step(st, true)

	dropped := false
	deadline := sent.Add(dropWait)
	for time.Now().Before(deadline) && ctx.Err() == nil {
		if s := r.mod.State(); !s.Connected || s.ConnectedAt.After(before) {
			dropped = true
			break
		}
		sleep(ctx, 100*time.Millisecond)
	}
	if !dropped {
		// A serial port may stay open through a restart: wait until the
		// module answers again.
		sleep(ctx, settleWait)
		for time.Since(sent) < backWait && ctx.Err() == nil {
			if resp, err := r.mod.Exec(ctx, "AT", 2*time.Second, false, ""); err == nil && resp.OK() {
				st.Status, st.Detail = "done", "the module answers again"
				r.step(st, true)
				sleep(ctx, 2*time.Second) // let its status settle
				return nil
			}
			sleep(ctx, 500*time.Millisecond)
		}
		st.Status, st.Detail = "failed", "the module did not answer after the restart"
		r.step(st, true)
		return errors.New("module did not come back")
	}
	for time.Since(sent) < backWait && ctx.Err() == nil {
		if s := r.mod.State(); s.Connected && s.Ready && s.ConnectedAt.After(before) {
			st.Status, st.Detail = "done", fmt.Sprintf("back after %d s", int(time.Since(sent).Seconds()))
			r.step(st, true)
			return nil
		}
		sleep(ctx, 200*time.Millisecond)
	}
	st.Status, st.Detail = "failed", fmt.Sprintf("not back after %d s; check the cable, or unplug and plug it in again", int(backWait.Seconds()))
	r.step(st, true)
	return errors.New("module did not come back")
}

func sleep(ctx context.Context, d time.Duration) {
	select {
	case <-ctx.Done():
	case <-time.After(d):
	}
}
