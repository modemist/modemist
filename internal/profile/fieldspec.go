package profile

import (
	"fmt"
	"math"
	"regexp"
	"strconv"
	"strings"
)

// A field spec says how to read one comma-separated field:
//
//	_                    skip
//	name                 number if it looks like one, else text
//	name:str             always text (keeps leading zeros, e.g. MNC "01")
//	name:int             integer
//	name:hex             hexadecimal integer
//	name:float           number
//	name:bands           "1:3:8" -> [1, 3, 8]
//	name:<builtin>       a named Go conversion (see builtins.go)
//	name=enum            look the raw value up in the profile's enums
//	name:int*0.5-23.5    arithmetic after the conversion, left to right
//
// Values listed as invalid ("-", "", "255" ...) leave the field out.
type fieldSpec struct {
	skip bool
	name string
	kind string // auto, str, int, hex, float, bands, builtin name
	enum string
	ops  []op
	conv func(string) (any, error) // builtin
}

type op struct {
	sym byte
	val float64
}

var specRE = regexp.MustCompile(`^([a-z][a-z0-9_]*)(?::([a-z][a-z0-9_]*))?(?:=([a-z][a-z0-9_]*))?((?:[*/+-][0-9.]+)*)$`)
var opRE = regexp.MustCompile(`([*/+-])([0-9.]+)`)

func parseFieldSpec(s string) (fieldSpec, error) {
	s = strings.TrimSpace(s)
	if s == "_" || s == "" {
		return fieldSpec{skip: true}, nil
	}
	m := specRE.FindStringSubmatch(s)
	if m == nil {
		return fieldSpec{}, fmt.Errorf("bad field spec %q", s)
	}
	f := fieldSpec{name: m[1], kind: m[2], enum: m[3]}
	if f.kind == "" {
		f.kind = "auto"
	}
	switch f.kind {
	case "auto", "str", "int", "hex", "float", "bands":
	default:
		conv, ok := builtinConv[f.kind]
		if !ok {
			return fieldSpec{}, fmt.Errorf("field %q: unknown type %q", s, f.kind)
		}
		f.conv = conv
	}
	for _, o := range opRE.FindAllStringSubmatch(m[4], -1) {
		v, err := strconv.ParseFloat(o[2], 64)
		if err != nil {
			return fieldSpec{}, fmt.Errorf("field %q: bad number %q", s, o[2])
		}
		f.ops = append(f.ops, op{o[1][0], v})
	}
	if len(f.ops) > 0 && (f.kind == "str" || f.kind == "bands" || f.enum != "") {
		return fieldSpec{}, fmt.Errorf("field %q: arithmetic needs a number type", s)
	}
	return f, nil
}

// numberish reports whether s is a plain decimal number.
var numberish = regexp.MustCompile(`^[+-]?[0-9]+(\.[0-9]+)?$`)

func (f fieldSpec) value(raw string, enums map[string]map[string]any) (any, error) {
	if f.enum != "" {
		table := enums[f.enum]
		v, ok := table[raw]
		if !ok {
			return nil, fmt.Errorf("%s: %q not in enum %s", f.name, raw, f.enum)
		}
		return normalizeNumber(v), nil
	}
	var v any
	switch f.kind {
	case "str":
		return raw, nil
	case "auto":
		if numberish.MatchString(raw) {
			if n, err := strconv.ParseInt(raw, 10, 64); err == nil {
				v = n
			} else if x, err := strconv.ParseFloat(raw, 64); err == nil {
				v = x
			}
		} else {
			return raw, nil
		}
	case "int":
		n, err := strconv.ParseInt(raw, 10, 64)
		if err != nil {
			return nil, fmt.Errorf("%s: %q is not an integer", f.name, raw)
		}
		v = n
	case "hex":
		n, err := strconv.ParseInt(strings.TrimPrefix(strings.ToLower(raw), "0x"), 16, 64)
		if err != nil {
			return nil, fmt.Errorf("%s: %q is not hexadecimal", f.name, raw)
		}
		v = n
	case "float":
		x, err := strconv.ParseFloat(raw, 64)
		if err != nil {
			return nil, fmt.Errorf("%s: %q is not a number", f.name, raw)
		}
		v = x
	case "bands":
		// "1:3:5" (Quectel), also "1,3,5" and ranges "38-41", in brackets or not
		out, ok := parseBandList(raw)
		if !ok {
			return nil, fmt.Errorf("%s: %q is not a band list", f.name, raw)
		}
		if out == nil {
			out = []int64{}
		}
		return out, nil
	default:
		x, err := f.conv(raw)
		if err != nil {
			return nil, fmt.Errorf("%s: %v", f.name, err)
		}
		v = x
	}
	if len(f.ops) == 0 {
		return v, nil
	}
	x, ok := toFloat(v)
	if !ok {
		return nil, fmt.Errorf("%s: arithmetic on non-number %v", f.name, v)
	}
	for _, o := range f.ops {
		switch o.sym {
		case '*':
			x *= o.val
		case '/':
			x /= o.val
		case '+':
			x += o.val
		case '-':
			x -= o.val
		}
	}
	return normalizeNumber(math.Round(x*1000) / 1000), nil
}

func toFloat(v any) (float64, bool) {
	switch n := v.(type) {
	case int64:
		return float64(n), true
	case int:
		return float64(n), true
	case float64:
		return n, true
	}
	return 0, false
}

// normalizeNumber turns whole floats into int64 so JSON shows 100, not 100.0,
// and YAML ints (int) into int64.
func normalizeNumber(v any) any {
	switch n := v.(type) {
	case int:
		return int64(n)
	case float64:
		if n == math.Trunc(n) && math.Abs(n) < 1e15 {
			return int64(n)
		}
	}
	return v
}

// parseBandList reads "1:3:5", "1,3,5", "(1-3,7)" and the like.
func parseBandList(raw string) ([]int64, bool) {
	raw = strings.Trim(strings.TrimSpace(raw), "()")
	var out []int64
	for _, p := range strings.FieldsFunc(raw, func(r rune) bool { return r == ':' || r == ',' }) {
		if p = strings.TrimSpace(p); p == "" {
			continue
		}
		lo, hi, isRange := strings.Cut(p, "-")
		a, err := strconv.ParseInt(strings.TrimSpace(lo), 10, 64)
		if err != nil {
			return nil, false
		}
		b := a
		if isRange {
			if b, err = strconv.ParseInt(strings.TrimSpace(hi), 10, 64); err != nil || b < a || b-a > 512 {
				return nil, false
			}
		}
		for n := a; n <= b; n++ {
			out = append(out, n)
		}
	}
	return out, true
}
