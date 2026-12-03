package profile

import (
	"fmt"
	"math/big"
	"strconv"
	"strings"
)

// builtinConv holds field conversions that are too odd for field specs.
// Each one should say which module needs it and why.
var builtinConv = map[string]func(string) (any, error){
	// Quectel LTE modules (EC25 family) give LTE bands as a hex bitmask:
	// bit n-1 = band n, e.g. 0x15 -> [1, 3, 5]. Can be wider than 64 bits.
	"lte_bitmask": func(raw string) (any, error) {
		v, ok := new(big.Int).SetString(strings.TrimPrefix(strings.ToLower(strings.TrimSpace(raw)), "0x"), 16)
		if !ok {
			return nil, fmt.Errorf("%q is not a hex band mask", raw)
		}
		out := []int64{}
		for i := 0; i < v.BitLen(); i++ {
			if v.Bit(i) == 1 {
				out = append(out, int64(i+1))
			}
		}
		return out, nil
	},
	// One Fibocom band code -> band number: 103 -> 3, 5078 -> 78 (see below).
	"fibocom_band": func(raw string) (any, error) {
		code, err := strconv.Atoi(strings.TrimSpace(raw))
		if err != nil {
			return nil, fmt.Errorf("%q is not a band code", raw)
		}
		b, ok := FibocomBandName(code)
		if !ok {
			return nil, fmt.Errorf("unknown band code %d", code)
		}
		n, _ := strconv.Atoi(b[1:])
		return int64(n), nil
	},
	// Fibocom encodes bands as numbers: LTE B<n> = 100+n; NR n<n> = 500+n
	// (n<10), 5000+n (n<100), 50000+n (n>=100). "103:5078" -> ["B3","n78"].
	"fibocom_bands": func(raw string) (any, error) {
		var out []string
		for _, p := range strings.Split(raw, ":") {
			if p = strings.TrimSpace(p); p == "" {
				continue
			}
			code, err := strconv.Atoi(p)
			if err != nil {
				return nil, fmt.Errorf("%q is not a band code", p)
			}
			b, ok := FibocomBandName(code)
			if !ok {
				return nil, fmt.Errorf("unknown band code %d", code)
			}
			out = append(out, b)
		}
		if out == nil {
			out = []string{}
		}
		return out, nil
	},
}

// FibocomBandName decodes one Fibocom band code.
func FibocomBandName(code int) (string, bool) {
	switch {
	case code >= 50000:
		return "n" + strconv.Itoa(code-50000), true
	case code >= 5000:
		return "n" + strconv.Itoa(code-5000), true
	case code >= 500:
		return "n" + strconv.Itoa(code-500), true
	case code > 100 && code < 200:
		return "B" + strconv.Itoa(code-100), true
	}
	return "", false
}

// FibocomBandCode encodes "B3" / "n78" for AT+GTACT.
func FibocomBandCode(band string) (int, bool) {
	if len(band) < 2 {
		return 0, false
	}
	n, err := strconv.Atoi(band[1:])
	if err != nil || n <= 0 {
		return 0, false
	}
	switch band[0] {
	case 'B', 'b':
		return 100 + n, true
	case 'n', 'N':
		switch {
		case n < 10:
			return 500 + n, true
		case n < 100:
			return 5000 + n, true
		}
		return 50000 + n, true
	}
	return 0, false
}

// LTEBitmask encodes band numbers as the hex mask EC25-class modules use.
func LTEBitmask(bands []int) string {
	v := new(big.Int)
	for _, b := range bands {
		v.SetBit(v, b-1, 1)
	}
	return "0x" + strings.ToUpper(v.Text(16))
}
