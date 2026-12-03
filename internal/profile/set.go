package profile

import (
	"fmt"
	"regexp"
	"sort"
	"strconv"
	"strings"
)

var placeholderRE = regexp.MustCompile(`\{([a-z][a-z0-9_]*)\}`)

// safeText is what a string parameter may contain: no quotes, no line
// breaks, nothing that could end the command and start another.
var safeText = regexp.MustCompile(`^[A-Za-z0-9:+._\-]*$`)

// looseText is what a "text" parameter (APN login names and passwords) may
// contain: printable ASCII without '"', '\\' and ';', so it stays inside
// the quotes of one command.
var looseText = regexp.MustCompile(`^[\x20\x21\x23-\x3A\x3C-\x5B\x5D-\x7E]*$`)

// Variants lists the set variants of a feature, sorted.
func (p *Profile) Variants(name string) []string {
	cf, ok := p.compiled[name]
	if !ok {
		return nil
	}
	var out []string
	for v := range cf.f.Set {
		out = append(out, v)
	}
	sort.Strings(out)
	return out
}

// BuildSet renders the commands of a set variant with checked parameters.
// An empty variant picks the only one there is.
func (p *Profile) BuildSet(name, variant string, params map[string]any) ([]string, error) {
	cf, ok := p.compiled[name]
	if !ok || len(cf.f.Set) == 0 {
		return nil, ErrNoFeature{name}
	}
	if variant == "" {
		if len(cf.f.Set) != 1 {
			return nil, fmt.Errorf("%s: choose a variant: %s", name, strings.Join(p.Variants(name), ", "))
		}
		for v := range cf.f.Set {
			variant = v
		}
	}
	tmpl, ok := cf.f.Set[variant]
	if !ok {
		return nil, fmt.Errorf("%s: no variant %q (have %s)", name, variant, strings.Join(p.Variants(name), ", "))
	}
	values := map[string]string{}
	for k, spec := range cf.f.Params {
		raw, given := params[k]
		if !given {
			continue
		}
		s, err := p.renderParam(k, spec, raw)
		if err != nil {
			return nil, fmt.Errorf("%s: %w", name, err)
		}
		values[k] = s
	}
	var out []string
	for _, t := range tmpl {
		var missing []string
		cmd := placeholderRE.ReplaceAllStringFunc(t, func(m string) string {
			k := m[1 : len(m)-1]
			v, ok := values[k]
			if !ok {
				missing = append(missing, k)
			}
			return v
		})
		if len(missing) > 0 {
			return nil, fmt.Errorf("%s: missing parameter %s", name, strings.Join(missing, ", "))
		}
		out = append(out, cmd)
	}
	return out, nil
}

// AsInt reads a record value as an int (records hold int64).
func AsInt(v any) (int, bool) { return asInt(v) }

func asInt(v any) (int, bool) {
	switch n := v.(type) {
	case int:
		return n, true
	case int64:
		return int(n), true
	case float64:
		if n == float64(int(n)) {
			return int(n), true
		}
	case string:
		i, err := strconv.Atoi(n)
		return i, err == nil
	}
	return 0, false
}

func (p *Profile) allowed(spec Param) []any {
	if spec.From == "usb_modes" {
		var out []any
		for _, m := range p.USBModes {
			out = append(out, m.Value)
		}
		return out
	}
	return spec.Values
}

func inList(v any, list []any) bool {
	for _, a := range list {
		if fmt.Sprint(a) == fmt.Sprint(v) {
			return true
		}
	}
	return false
}

func (p *Profile) renderParam(name string, spec Param, raw any) (string, error) {
	switch spec.Type {
	case "int":
		n, ok := asInt(raw)
		if !ok {
			return "", fmt.Errorf("%s must be an integer", name)
		}
		if spec.Min != nil && n < *spec.Min || spec.Max != nil && n > *spec.Max {
			return "", fmt.Errorf("%s out of range", name)
		}
		if vals := p.allowed(spec); len(vals) > 0 && !inList(n, vals) {
			return "", fmt.Errorf("%s must be one of %v", name, vals)
		}
		return strconv.Itoa(n + spec.Offset), nil
	case "text":
		s := fmt.Sprint(raw)
		if !looseText.MatchString(s) {
			return "", fmt.Errorf("%s may only hold printable ASCII without \" \\ ;", name)
		}
		if spec.Max != nil && len(s) > *spec.Max {
			return "", fmt.Errorf("%s is longer than %d characters", name, *spec.Max)
		}
		return s, nil
	case "enum", "string":
		s := fmt.Sprint(raw)
		if !safeText.MatchString(s) {
			return "", fmt.Errorf("%s contains characters that are not allowed", name)
		}
		if vals := p.allowed(spec); spec.Type == "enum" && !inList(s, vals) {
			return "", fmt.Errorf("%s must be one of %v", name, vals)
		}
		return s, nil
	case "list":
		items, ok := raw.([]any)
		if !ok {
			return "", fmt.Errorf("%s must be a list", name)
		}
		join := spec.Join
		if join == "" {
			join = ":"
		}
		// min / max limit each item of a list.
		inRange := func(n int) error {
			if spec.Min != nil && n < *spec.Min {
				return fmt.Errorf("%s: %d is below %d", name, n, *spec.Min)
			}
			if spec.Max != nil && n > *spec.Max {
				return fmt.Errorf("%s: %d is above %d, which this module cannot take", name, n, *spec.Max)
			}
			return nil
		}
		if spec.Encode == "lte_bitmask" {
			var bands []int
			for _, it := range items {
				n, ok := asInt(it)
				if !ok || n < 1 || n > 256 {
					return "", fmt.Errorf("%s: %v is not an LTE band number", name, it)
				}
				if err := inRange(n); err != nil {
					return "", err
				}
				bands = append(bands, n)
			}
			if len(bands) == 0 {
				return "", fmt.Errorf("%s is empty", name)
			}
			return LTEBitmask(bands), nil
		}
		var parts []string
		for _, it := range items {
			if spec.Encode == "fibocom_bands" {
				code, ok := FibocomBandCode(fmt.Sprint(it))
				if !ok {
					return "", fmt.Errorf("%s: %v is not a band like B3 or n78", name, it)
				}
				parts = append(parts, strconv.Itoa(code))
				continue
			}
			if spec.Item == "int" {
				n, ok := asInt(it)
				if !ok || n < 0 {
					return "", fmt.Errorf("%s: %v is not a positive integer", name, it)
				}
				if err := inRange(n); err != nil {
					return "", err
				}
				parts = append(parts, strconv.Itoa(n))
				continue
			}
			s := fmt.Sprint(it)
			if !safeText.MatchString(s) || s == "" {
				return "", fmt.Errorf("%s: %q is not allowed", name, s)
			}
			parts = append(parts, s)
		}
		if len(parts) == 0 {
			return "", fmt.Errorf("%s is empty", name)
		}
		return strings.Join(parts, join), nil
	}
	return "", fmt.Errorf("%s: unknown parameter type %q", name, spec.Type)
}
