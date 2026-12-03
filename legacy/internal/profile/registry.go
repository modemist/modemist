package profile

import (
	"bytes"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path"
	"regexp"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"gopkg.in/yaml.v3"

	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/profiles"
)

// Registry holds resolved, validated profiles.
type Registry struct {
	mu   sync.RWMutex
	byID map[string]*Profile
}

var idRE = regexp.MustCompile(`^[a-z0-9][a-z0-9._-]*$`)
var usbRE = regexp.MustCompile(`^[0-9a-f]{4}:[0-9a-f]{4}$`)

// Decode reads one profile file (strict: unknown keys are errors, so typos
// do not go unnoticed).
func Decode(data []byte, file string) (*Profile, error) {
	dec := yaml.NewDecoder(bytes.NewReader(data))
	dec.KnownFields(true)
	var p Profile
	if err := dec.Decode(&p); err != nil {
		return nil, fmt.Errorf("%s: %v", file, err)
	}
	p.File = file
	if p.Kind == "" {
		p.Kind = "module"
	}
	return &p, nil
}

// LoadFS reads every *.yaml under root except *.test.yaml.
func LoadFS(fsys fs.FS, root string) ([]*Profile, error) {
	var out []*Profile
	var errs []error
	err := fs.WalkDir(fsys, root, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() || !strings.HasSuffix(p, ".yaml") || strings.HasSuffix(p, ".test.yaml") {
			return nil
		}
		data, err := fs.ReadFile(fsys, p)
		if err != nil {
			return err
		}
		prof, err := Decode(data, p)
		if err != nil {
			errs = append(errs, err)
			return nil
		}
		out = append(out, prof)
		return nil
	})
	if err != nil {
		return nil, err
	}
	return out, errors.Join(errs...)
}

// LoadDir reads user profiles from a directory; a missing directory is fine.
func LoadDir(dir string) ([]*Profile, error) {
	if _, err := os.Stat(dir); errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	ps, err := LoadFS(os.DirFS(dir), ".")
	for _, p := range ps {
		p.File = path.Join(dir, p.File)
	}
	return ps, err
}

// NewRegistry resolves "extends", compiles and validates. Later sources
// override earlier ones with the same id (user files over built-in ones).
func NewRegistry(sources ...[]*Profile) (*Registry, error) {
	raw := map[string]*Profile{}
	for _, src := range sources {
		for _, p := range src {
			raw[p.ID] = p
		}
	}
	r := &Registry{byID: map[string]*Profile{}}
	var errs []error
	resolving := map[string]bool{}
	var resolve func(id string) (*Profile, error)
	resolve = func(id string) (*Profile, error) {
		if p, ok := r.byID[id]; ok {
			return p, nil
		}
		p, ok := raw[id]
		if !ok {
			return nil, fmt.Errorf("unknown profile %q", id)
		}
		if resolving[id] {
			return nil, fmt.Errorf("%s: extends loop", p.File)
		}
		resolving[id] = true
		defer delete(resolving, id)
		merged := p
		if p.Extends != "" {
			parent, err := resolve(p.Extends)
			if err != nil {
				return nil, fmt.Errorf("%s: extends: %v", p.File, err)
			}
			merged = merge(parent, p)
		}
		if err := merged.compile(); err != nil {
			return nil, fmt.Errorf("%s: %v", p.File, err)
		}
		r.byID[id] = merged
		return merged, nil
	}
	ids := make([]string, 0, len(raw))
	for id := range raw {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	for _, id := range ids {
		if _, err := resolve(id); err != nil {
			errs = append(errs, err)
		}
	}
	return r, errors.Join(errs...)
}

var (
	builtinOnce sync.Once
	builtinReg  *Registry
	builtinErr  error
	builtinRaw  []*Profile
)

// Builtin returns the profiles compiled into the program.
func Builtin() (*Registry, error) {
	builtinOnce.Do(func() {
		builtinRaw, builtinErr = LoadFS(profiles.FS, ".")
		if builtinErr == nil {
			builtinReg, builtinErr = NewRegistry(builtinRaw)
		}
	})
	return builtinReg, builtinErr
}

// WithUserDir returns the built-in profiles plus those in dir (same id
// replaces the built-in one).
func WithUserDir(dir string) (*Registry, error) {
	if _, err := Builtin(); err != nil {
		return nil, err
	}
	user, err := LoadDir(dir)
	if err != nil {
		return nil, err
	}
	return NewRegistry(builtinRaw, user)
}

// merge overlays child on a copy of parent.
func merge(parent, child *Profile) *Profile {
	m := *child
	m.Sources = append(append([]string{}, parent.Sources...), child.Sources...)
	m.Invalid = append(append([]string{}, parent.Invalid...), child.Invalid...)
	m.Guards = append(append([]GuardRule{}, parent.Guards...), child.Guards...)
	m.Enums = map[string]map[string]any{}
	for k, v := range parent.Enums {
		m.Enums[k] = v
	}
	for k, v := range child.Enums {
		m.Enums[k] = v
	}
	m.Features = map[string]*Feature{}
	for k, v := range parent.Features {
		m.Features[k] = v
	}
	for k, v := range child.Features {
		if v == nil { // "feature: null" removes an inherited feature
			delete(m.Features, k)
			continue
		}
		m.Features[k] = v
	}
	m.USBPrefer = map[string]int{}
	for k, v := range parent.USBPrefer {
		m.USBPrefer[k] = v
	}
	for k, v := range child.USBPrefer {
		m.USBPrefer[k] = v
	}
	if len(child.USBModes) == 0 {
		m.USBModes = parent.USBModes
	}
	if child.WindowsDriver == nil {
		m.WindowsDriver = parent.WindowsDriver
	}
	if child.Voice == nil {
		m.Voice = parent.Voice
	}
	if child.Notes == "" {
		m.Notes = parent.Notes
	}
	if child.Schema == 0 {
		m.Schema = parent.Schema
	}
	m.Abstract = child.Abstract
	return &m
}

var placeholderNames = func(t string) []string {
	var out []string
	for _, m := range placeholderRE.FindAllStringSubmatch(t, -1) {
		out = append(out, m[1])
	}
	return out
}

func validLevel(l string) bool { return l == "" || l == "warn" || l == "danger" || l == "block" }

// compile checks the profile and prepares its rules.
func (p *Profile) compile() error {
	var errs []error
	bad := func(format string, a ...any) { errs = append(errs, fmt.Errorf(format, a...)) }
	if p.Schema != SchemaVersion {
		bad("schema must be %d", SchemaVersion)
	}
	if !idRE.MatchString(p.ID) {
		bad("bad id %q", p.ID)
	}
	if p.Kind != "module" && p.Kind != "board" {
		bad("kind must be module or board")
	}
	for _, u := range p.Match.USB {
		if !usbRE.MatchString(strings.ToLower(u)) {
			bad("match.usb %q: want vvvv:pppp in hex", u)
		}
	}
	if p.Match.Model != "" {
		re, err := regexp.Compile(p.Match.Model)
		if err != nil {
			bad("match.model: %v", err)
		}
		p.modelRE = re
	}
	seen := map[int]bool{}
	for _, m := range p.USBModes {
		if seen[m.Value] {
			bad("usb_modes: value %d twice", m.Value)
		}
		seen[m.Value] = true
		if m.PID != "" {
			if _, err := strconv.ParseUint(m.PID, 16, 16); err != nil {
				bad("usb_modes %d: bad pid %q", m.Value, m.PID)
			}
		}
		if !validLevel(m.Level) {
			bad("usb_modes %d: bad level %q", m.Value, m.Level)
		}
	}
	for host, v := range p.USBPrefer {
		if !seen[v] {
			bad("usb_prefer.%s: %d is not in usb_modes", host, v)
		}
	}
	p.guards = nil
	for _, g := range p.Guards {
		re, err := regexp.Compile(g.Match)
		if err != nil {
			bad("guard %q: %v", g.Match, err)
			continue
		}
		lvl, ok := guard.ParseLevel(g.Level)
		if !ok || lvl == guard.None {
			bad("guard %q: level must be warn, danger or block", g.Match)
			continue
		}
		p.guards = append(p.guards, guard.Rule{Pattern: re, Level: lvl, Reason: g.Reason})
	}
	if v := p.Voice; v != nil {
		if !slices.Contains(AudioTemplates, v.Audio) {
			bad("voice.audio %q: must be one of %v", v.Audio, AudioTemplates)
		}
		if v.Hangup != "" && !strings.HasPrefix(strings.ToUpper(v.Hangup), "AT") {
			bad("voice.hangup must start with AT")
		}
		if v.DTMF != "" && (!strings.HasPrefix(strings.ToUpper(v.DTMF), "AT") || !strings.Contains(v.DTMF, "{digit}")) {
			bad("voice.dtmf must start with AT and contain {digit}")
		}
	}
	p.compiled = map[string]*compiledFeature{}
	compileFeature := func(name string, f *Feature) {
		cf := &compiledFeature{name: name, f: f}
		for _, c := range f.Query {
			cc := compiledCommand{cmd: c.Cmd, timeout: c.Timeout.D(5 * time.Second), parser: c.Parser}
			if c.Cmd == "" {
				if len(c.Records) == 0 || len(c.Lines) > 0 || c.Parser != "" {
					bad("%s: a query without cmd takes records only", name)
				}
				for _, r := range c.Records {
					cc.static = append(cc.static, staticRecord(r))
				}
				cf.query = append(cf.query, cc)
				continue
			}
			if len(c.Records) > 0 {
				bad("%s: records go in a query without cmd", name)
			}
			if !strings.HasPrefix(strings.ToUpper(c.Cmd), "AT") {
				bad("%s: query %q must start with AT", name, c.Cmd)
			}
			if c.Parser != "" {
				if _, ok := builtinParsers[c.Parser]; !ok {
					bad("%s: unknown parser %q", name, c.Parser)
				}
			}
			for _, r := range c.Lines {
				cr, err := p.compileRule(r)
				if err != nil {
					bad("%s: %v", name, err)
					continue
				}
				cc.rules = append(cc.rules, cr)
			}
			cf.query = append(cf.query, cc)
		}
		for variant, cmds := range f.Set {
			for _, t := range cmds {
				if !strings.HasPrefix(strings.ToUpper(t), "AT") {
					bad("%s.set.%s: %q must start with AT", name, variant, t)
				}
				for _, ph := range placeholderNames(t) {
					if _, ok := f.Params[ph]; !ok {
						bad("%s.set.%s: {%s} has no params entry", name, variant, ph)
					}
				}
			}
		}
		for k, prm := range f.Params {
			switch prm.Type {
			case "int", "enum", "string", "text", "list":
			default:
				bad("%s.params.%s: type must be int, enum, string, text or list", name, k)
			}
			if prm.From == "usb_modes" && len(p.USBModes) == 0 && !p.Abstract {
				bad("%s.params.%s: from usb_modes but the profile has none", name, k)
			}
		}
		if !validLevel(f.Level) {
			bad("%s: bad level %q", name, f.Level)
		}
		switch f.Source {
		case "", "manual", "community", "inferred":
		default:
			bad("%s: source must be manual, community or inferred", name)
		}
		p.compiled[name] = cf
	}
	for name, f := range p.Features {
		compileFeature(name, f)
	}
	for name, f := range p.Setup {
		compileFeature("setup."+name, f)
	}
	for name, f := range p.Features {
		errs = append(errs, p.checkWizard(name, f)...)
	}
	return errors.Join(errs...)
}

// Get returns a profile by id.
func (r *Registry) Get(id string) *Profile {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return r.byID[id]
}

// All returns every profile, sorted by id.
func (r *Registry) All() []*Profile {
	r.mu.RLock()
	defer r.mu.RUnlock()
	var out []*Profile
	for _, p := range r.byID {
		out = append(out, p)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].ID < out[j].ID })
	return out
}

func usbKey(vid, pid uint16) string { return fmt.Sprintf("%04x:%04x", vid, pid) }

// matchesUSB reports whether vid:pid is one of the profile's devices: listed
// in match.usb, or a usb_modes PID of a vendor listed there.
func (p *Profile) matchesUSB(vid, pid uint16) bool {
	key := usbKey(vid, pid)
	vendor := fmt.Sprintf("%04x:", vid)
	vendorOK := false
	for _, u := range p.Match.USB {
		u = strings.ToLower(u)
		if u == key {
			return true
		}
		if strings.HasPrefix(u, vendor) {
			vendorOK = true
		}
	}
	if vendorOK {
		for _, m := range p.USBModes {
			if strings.EqualFold(m.PID, fmt.Sprintf("%04x", pid)) {
				return true
			}
		}
	}
	return false
}

// Match picks the module profile for a device. vid/pid are 0 when the port
// is not USB (a tty); model is the AT+CGMM answer ("" if unknown).
func (r *Registry) Match(vid, pid uint16, model string) *Profile {
	var best *Profile
	bestScore := 0
	for _, p := range r.All() {
		if p.Abstract || p.Kind != "module" {
			continue
		}
		score := 0
		if vid != 0 && len(p.Match.USB) > 0 {
			if !p.matchesUSB(vid, pid) {
				continue
			}
			score++
		}
		if p.Match.Model != "" {
			if model == "" {
				continue
			}
			if p.modelRE == nil || !p.modelRE.MatchString(model) {
				continue
			}
			score += 2
		}
		if score > bestScore {
			best, bestScore = p, score
		}
	}
	return best
}

// LookupUSB finds the USB mode a vid:pid stands for (its AT interface etc.).
func (r *Registry) LookupUSB(vid, pid uint16) (*Profile, *USBMode) {
	for _, p := range r.All() {
		if p.Abstract || p.Kind != "module" || !p.matchesUSB(vid, pid) {
			continue
		}
		for i := range p.USBModes {
			if strings.EqualFold(p.USBModes[i].PID, fmt.Sprintf("%04x", pid)) {
				return p, &p.USBModes[i]
			}
		}
		return p, nil
	}
	return nil, nil
}

// Boards returns the board profiles.
func (r *Registry) Boards() []*Profile {
	var out []*Profile
	for _, p := range r.All() {
		if p.Kind == "board" {
			out = append(out, p)
		}
	}
	return out
}

// Features lists the feature names of a profile, sorted.
func (p *Profile) FeatureNames() []string {
	var out []string
	for k := range p.Features {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

// SetupFor returns the board's setup steps that apply to a module profile.
func (b *Profile) SetupFor(moduleID string) map[string]*Feature {
	out := map[string]*Feature{}
	for name, f := range b.Setup {
		if len(f.AppliesTo) == 0 {
			out[name] = f
			continue
		}
		for _, a := range f.AppliesTo {
			if a == moduleID || (strings.HasSuffix(a, "*") && strings.HasPrefix(moduleID, strings.TrimSuffix(a, "*"))) {
				out[name] = f
				break
			}
		}
	}
	return out
}

// GuardRules are the profile's extra risk rules, ready for guard.CheckWith.
func (p *Profile) GuardRules() []guard.Rule { return p.guards }

// DefaultDir is where users put their own profiles:
// <user config dir>/Modemist/profiles (macOS: ~/Library/Application Support/Modemist/profiles).
func DefaultDir() (string, error) {
	dir, err := os.UserConfigDir()
	if err != nil {
		return "", err
	}
	return path.Join(dir, "Modemist", "profiles"), nil
}

// staticRecord turns a records entry into what parsing would give: whole
// numbers as int64, lists of whole numbers as []int64.
func staticRecord(in map[string]any) Record {
	out := Record{}
	for k, v := range in {
		if l, ok := v.([]any); ok {
			nums := make([]int64, 0, len(l))
			for _, x := range l {
				n, ok := normalizeNumber(x).(int64)
				if !ok {
					nums = nil
					break
				}
				nums = append(nums, n)
			}
			if nums != nil {
				out[k] = nums
				continue
			}
		}
		out[k] = normalizeNumber(v)
	}
	return out
}
