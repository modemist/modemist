package profile

import (
	"context"
	"fmt"
	"regexp"
	"strconv"
	"strings"
	"time"

	"github.com/modemist/modemist/internal/at"
)

type compiledRule struct {
	cont    bool
	prefix  string
	re      *regexp.Regexp
	when    map[int][]string
	split   string
	fields  []fieldSpec
	set     map[string]any
	invalid map[string]bool
}

type compiledCommand struct {
	cmd     string
	timeout time.Duration
	rules   []compiledRule
	parser  string
	static  []Record // cmd == "": fixed records, nothing is sent
}

type compiledFeature struct {
	name  string
	f     *Feature
	query []compiledCommand
}

func (p *Profile) compileRule(r LineRule) (compiledRule, error) {
	c := compiledRule{prefix: r.Prefix, split: r.Split, set: r.Set, when: map[int][]string{}, invalid: map[string]bool{}, cont: r.Continue}
	if c.split == "" {
		c.split = ","
	}
	if r.Prefix == "" && r.Regex == "" && len(r.When) == 0 {
		return c, fmt.Errorf("line rule needs prefix, regex, or when (to pick bare data lines)")
	}
	if r.Regex != "" {
		re, err := regexp.Compile(r.Regex)
		if err != nil {
			return c, fmt.Errorf("regex %q: %v", r.Regex, err)
		}
		c.re = re
	}
	for i, v := range r.When {
		for _, alt := range strings.Split(v, "|") {
			c.when[i] = append(c.when[i], strings.ToLower(strings.TrimSpace(alt)))
		}
	}
	for _, s := range r.Fields {
		f, err := parseFieldSpec(s)
		if err != nil {
			return c, err
		}
		if f.enum != "" {
			if _, ok := p.Enums[f.enum]; !ok {
				return c, fmt.Errorf("field %q: no enum %q in this profile", s, f.enum)
			}
		}
		c.fields = append(c.fields, f)
	}
	for _, v := range append(append([]string{"-", ""}, p.Invalid...), r.Invalid...) {
		c.invalid[v] = true
	}
	return c, nil
}

// splitFields splits on sep outside double quotes and trims spaces/quotes.
func splitFields(s, sep string) []string {
	var out []string
	var cur strings.Builder
	inQ := false
	for i := 0; i < len(s); i++ {
		ch := s[i]
		switch {
		case ch == '"':
			inQ = !inQ
		case !inQ && strings.HasPrefix(s[i:], sep):
			out = append(out, strings.TrimSpace(cur.String()))
			cur.Reset()
			i += len(sep) - 1
		default:
			cur.WriteByte(ch)
		}
	}
	out = append(out, strings.TrimSpace(cur.String()))
	return out
}

// apply returns a record if the line matches the rule.
func (r compiledRule) apply(line string, enums map[string]map[string]any) (Record, bool, error) {
	var parts []string
	if r.re != nil {
		m := r.re.FindStringSubmatch(line)
		if m == nil {
			return nil, false, nil
		}
		parts = m[1:]
	} else {
		if len(line) < len(r.prefix) || !strings.EqualFold(line[:len(r.prefix)], r.prefix) {
			return nil, false, nil
		}
		parts = splitFields(strings.TrimSpace(line[len(r.prefix):]), r.split)
	}
	for i, want := range r.when {
		if i >= len(parts) {
			return nil, false, nil
		}
		got := strings.ToLower(parts[i])
		ok := false
		for _, w := range want {
			if got == w {
				ok = true
				break
			}
		}
		if !ok {
			return nil, false, nil
		}
	}
	rec := Record{}
	for k, v := range r.set {
		rec[k] = normalizeNumber(v)
	}
	for i, f := range r.fields {
		if f.skip || i >= len(parts) {
			continue
		}
		raw := strings.TrimSpace(parts[i])
		if r.invalid[raw] {
			continue
		}
		v, err := f.value(raw, enums)
		if err != nil {
			return rec, true, err
		}
		rec[f.name] = v
	}
	return rec, true, nil
}

// Execer runs one AT command. *at.Session satisfies it.
type Execer interface {
	Exec(ctx context.Context, cmd string, timeout time.Duration) (at.Response, error)
}

// ErrNoFeature means the profile does not offer that feature.
type ErrNoFeature struct{ Name string }

func (e ErrNoFeature) Error() string { return "feature not available: " + e.Name }

// ParseAnswer applies a command's rules to answer lines (used by tests and
// by Query).
func (p *Profile) parseAnswer(c compiledCommand, lines []string) ([]Record, []string) {
	var recs []Record
	var errs []string
	if c.parser != "" {
		fn := builtinParsers[c.parser]
		r, err := fn(lines)
		if err != nil {
			errs = append(errs, fmt.Sprintf("%s: %v", c.cmd, err))
		}
		return r, errs
	}
	for _, line := range lines {
		for _, rule := range c.rules {
			rec, matched, err := rule.apply(line, p.Enums)
			if !matched {
				continue
			}
			if err != nil {
				errs = append(errs, fmt.Sprintf("%s: %v (line %q)", c.cmd, err, line))
			}
			recs = append(recs, rec)
			if !rule.cont {
				break
			}
		}
	}
	return recs, errs
}

// Query runs a feature's query commands and parses the answers. A command
// that fails is reported in Result.Errors; the others still count.
func (p *Profile) Query(ctx context.Context, ex Execer, name string) (Result, error) {
	cf, ok := p.compiled[name]
	if !ok || len(cf.query) == 0 {
		return Result{}, ErrNoFeature{name}
	}
	res := Result{Feature: name, Records: []Record{}}
	for _, c := range cf.query {
		if c.cmd == "" {
			for _, rec := range c.static {
				cp := make(Record, len(rec))
				for k, v := range rec {
					cp[k] = v
				}
				res.Records = append(res.Records, cp)
			}
			continue
		}
		r, err := ex.Exec(ctx, c.cmd, c.timeout)
		if err != nil {
			res.Errors = append(res.Errors, fmt.Sprintf("%s: %v", c.cmd, err))
			if ctx.Err() != nil {
				return res, ctx.Err()
			}
			continue
		}
		if !r.OK() {
			res.Errors = append(res.Errors, fmt.Sprintf("%s: %s", c.cmd, r.Final))
			continue
		}
		recs, errs := p.parseAnswer(c, r.Lines)
		res.Records = append(res.Records, recs...)
		res.Errors = append(res.Errors, errs...)
	}
	if d, ok := derivers[name]; ok {
		res.Derived = d(res.Records)
	}
	return res, nil
}

// builtinParsers parse whole answers that rules cannot describe.
var builtinParsers = map[string]func(lines []string) ([]Record, error){
	// Fibocom AT+GTACT?: "+GTACT: <rat>,<pref1>,<pref2>,<band>,<band>,..."
	// with UMTS (<100), LTE (100+n) and NR (500+n / 5000+n / 50000+n) codes
	// in one flat list. One record per network type with its band numbers.
	"fibocom_gtact": func(lines []string) ([]Record, error) {
		for _, l := range lines {
			if !strings.HasPrefix(strings.ToUpper(l), "+GTACT:") {
				continue
			}
			parts := splitFields(strings.TrimSpace(l[len("+GTACT:"):]), ",")
			groups := map[string][]int64{"umts": {}, "lte": {}, "nr": {}}
			for _, p := range parts[min(3, len(parts)):] {
				code, err := strconv.Atoi(p)
				if err != nil || p == "" {
					continue
				}
				switch {
				case code > 0 && code < 100:
					groups["umts"] = append(groups["umts"], int64(code))
				default:
					name, ok := FibocomBandName(code)
					if !ok {
						return nil, fmt.Errorf("unknown band code %d", code)
					}
					n, _ := strconv.Atoi(name[1:])
					rat := "lte"
					if name[0] == 'n' {
						rat = "nr"
					}
					groups[rat] = append(groups[rat], int64(n))
				}
			}
			var out []Record
			for _, rat := range []string{"umts", "lte", "nr"} {
				if len(groups[rat]) > 0 {
					out = append(out, Record{"kind": "locked", "rat": rat, "bands": groups[rat]})
				}
			}
			return out, nil
		}
		return nil, nil
	},
}

// fibocomGroups matches the bracketed lists of AT+GTACT=?.
var fibocomGroups = regexp.MustCompile(`\(([^)]*)\)`)

func init() {
	// Fibocom AT+GTACT=?: "(rats),(pref1),(pref2),(gsm),(umts),(lte),
	// (cdma),(evdo),(nr)" with LTE / NR as GTACT band codes. One
	// "supported" record per network type. The lists are told apart by
	// position only (GSM 850 would read as an NR code), so fewer than nine
	// lists is an error.
	builtinParsers["fibocom_gtact_supported"] = func(lines []string) ([]Record, error) {
		for _, l := range lines {
			if !strings.HasPrefix(strings.ToUpper(l), "+GTACT:") {
				continue
			}
			groups := fibocomGroups.FindAllStringSubmatch(l, -1)
			if len(groups) < 9 {
				return nil, fmt.Errorf("expected 9 bracketed lists, got %d", len(groups))
			}
			var out []Record
			for _, g := range []struct {
				rat   string
				index int
				coded bool
			}{{"umts", 4, false}, {"lte", 5, true}, {"nr", 8, true}} {
				codes, ok := parseBandList(groups[g.index][1])
				if !ok {
					return nil, fmt.Errorf("%s list %q is not a band list", g.rat, groups[g.index][1])
				}
				bands := []int64{}
				for _, c := range codes {
					if !g.coded {
						bands = append(bands, c)
						continue
					}
					name, ok := FibocomBandName(int(c))
					if !ok || (g.rat == "lte") != (name[0] == 'B') {
						return nil, fmt.Errorf("band code %d does not belong in the %s list", c, g.rat)
					}
					n, _ := strconv.Atoi(name[1:])
					bands = append(bands, int64(n))
				}
				if len(bands) > 0 {
					out = append(out, Record{"kind": "supported", "rat": g.rat, "bands": bands})
				}
			}
			return out, nil
		}
		return nil, nil
	}
}

// derivers add values computed from the records of well-known features.
var derivers = map[string]func([]Record) map[string]any{
	"serving_cell": func(recs []Record) map[string]any {
		var lte, nr bool
		state := ""
		for _, r := range recs {
			if s, ok := r["state"].(string); ok && state == "" {
				state = s
			}
			if r["role"] != "serving" {
				continue
			}
			switch r["rat"] {
			case "LTE":
				lte = true
			case "NR":
				nr = true
			}
		}
		mode := "none"
		switch {
		case lte && nr:
			mode = "NSA"
		case nr:
			mode = "SA"
		case lte:
			mode = "LTE"
		}
		d := map[string]any{"mode": mode}
		if state != "" {
			d["state"] = state
		}
		return d
	},
}
