package profile

import (
	"fmt"
	"reflect"
	"sort"
)

// WizardFeatures lists the features that carry a wizard block, sorted.
func (p *Profile) WizardFeatures() []string {
	var out []string
	for name, f := range p.Features {
		if f.Wizard != nil {
			out = append(out, name)
		}
	}
	sort.Strings(out)
	return out
}

// WizardVerdict is what a wizard block makes of a query result.
type WizardVerdict string

const (
	WizardOK      WizardVerdict = "ok"      // already right; nothing to write
	WizardFix     WizardVerdict = "fix"     // the fix would change something
	WizardUnknown WizardVerdict = "unknown" // no ok rule, or the answer lacks the fields
)

// WizardCheck compares a feature's query result with its wizard "ok" rule.
func (p *Profile) WizardCheck(name string, res Result) WizardVerdict {
	f := p.Features[name]
	if f == nil || f.Wizard == nil || len(f.Wizard.OK) == 0 {
		return WizardUnknown
	}
	seen := false
	for _, r := range res.Records {
		all, has := true, true
		for k, want := range f.Wizard.OK {
			got, ok := r[k]
			if !ok {
				has = false
				all = false
				break
			}
			if !wizardMatch(want, got) {
				all = false
			}
		}
		if has {
			seen = true
		}
		if all {
			return WizardOK
		}
	}
	if !seen {
		return WizardUnknown
	}
	return WizardFix
}

// wizardMatch: a list in the rule is "any of", unless the record's value is
// itself a list (then the lists must be equal).
func wizardMatch(want, got any) bool {
	if alts, ok := want.([]any); ok {
		if v := reflect.ValueOf(got); v.Kind() == reflect.Slice {
			return fmt.Sprint(toSlice(v)) == fmt.Sprint(alts)
		}
		for _, a := range alts {
			if fmt.Sprint(a) == fmt.Sprint(got) {
				return true
			}
		}
		return false
	}
	return fmt.Sprint(want) == fmt.Sprint(got)
}

func toSlice(v reflect.Value) []any {
	out := make([]any, v.Len())
	for i := range out {
		out[i] = v.Index(i).Interface()
	}
	return out
}

// WizardFixCommands renders the commands the wizard's fix would send.
func (p *Profile) WizardFixCommands(name string) ([]string, error) {
	f := p.Features[name]
	if f == nil || f.Wizard == nil || f.Wizard.Fix == "" {
		return nil, fmt.Errorf("%s: no wizard fix", name)
	}
	return p.BuildSet(name, f.Wizard.Fix, f.Wizard.Params)
}

// checkWizard validates a feature's wizard block once the feature compiled.
func (p *Profile) checkWizard(name string, f *Feature) []error {
	w := f.Wizard
	if w == nil {
		return nil
	}
	var errs []error
	bad := func(format string, a ...any) {
		errs = append(errs, fmt.Errorf("%s.wizard: "+format, append([]any{name}, a...)...))
	}
	if w.Fix == "" {
		bad("fix is required (the set variant that makes it right)")
	} else if _, ok := f.Set[w.Fix]; !ok {
		bad("fix %q is not a set variant", w.Fix)
	} else if !p.Abstract {
		if _, err := p.BuildSet(name, w.Fix, w.Params); err != nil {
			bad("%v", err)
		}
	}
	if len(w.OK) > 0 {
		if len(f.Query) == 0 {
			bad("ok needs a query")
		}
		known := p.fieldNames(name)
		if known != nil {
			for k := range w.OK {
				if !known[k] {
					bad("ok: the query gives no field %q", k)
				}
			}
		}
	}
	return errs
}

// fieldNames lists the record fields a feature's query can produce; nil
// when a builtin parser is involved (its fields are not declared).
func (p *Profile) fieldNames(name string) map[string]bool {
	cf := p.compiled[name]
	if cf == nil {
		return nil
	}
	out := map[string]bool{}
	for _, c := range cf.query {
		if c.parser != "" {
			return nil
		}
		for _, rec := range c.static {
			for k := range rec {
				out[k] = true
			}
		}
		for _, r := range c.rules {
			for _, f := range r.fields {
				if !f.skip {
					out[f.name] = true
				}
			}
			for k := range r.set {
				out[k] = true
			}
		}
	}
	return out
}

// USBModeByValue finds a usb_modes entry by its value (any number type).
func (p *Profile) USBModeByValue(v any) *USBMode {
	for i := range p.USBModes {
		if fmt.Sprint(p.USBModes[i].Value) == fmt.Sprint(v) {
			return &p.USBModes[i]
		}
	}
	return nil
}
