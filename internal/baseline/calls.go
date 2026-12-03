package baseline

import (
	"fmt"
	"strings"
)

// CLCCCall is one call from AT+CLCC (27.007 7.18):
// +CLCC: <idx>,<dir>,<stat>,<mode>,<mpty>[,<number>,<type>[,<alpha>]]
type CLCCCall struct {
	Index      int    `json:"index"`
	Incoming   bool   `json:"incoming"` // <dir> 1 = mobile terminated
	State      int    `json:"state"`    // 0 active, 1 held, 2 dialing, 3 alerting, 4 incoming, 5 waiting
	Mode       int    `json:"mode"`     // 0 voice, 1 data, 2 fax, 9 unknown
	Multiparty bool   `json:"multiparty,omitempty"`
	Number     string `json:"number,omitempty"`
}

// Voice reports a voice call (mode 0, or 9 that some modules give VoLTE).
func (c CLCCCall) Voice() bool { return c.Mode == 0 || c.Mode == 9 }

// ParseCLCC parses the +CLCC lines of a successful AT+CLCC. Malformed
// lines are an error: a call list read wrongly would end or invent calls.
func ParseCLCC(lines []string) ([]CLCCCall, error) {
	var out []CLCCCall
	seen := map[int]bool{}
	for _, l := range lines {
		v, ok := field([]string{l}, "+CLCC:")
		if !ok {
			continue
		}
		p := splitCSV(v)
		if len(p) < 5 || len(p) > 8 {
			return nil, fmt.Errorf("+CLCC: %d fields in %q", len(p), l)
		}
		var n [5]int
		for i := range n {
			x, ok := atoi(p[i])
			if !ok {
				return nil, fmt.Errorf("+CLCC: field %d of %q is not a number", i+1, l)
			}
			n[i] = x
		}
		if n[0] < 1 || n[0] > 255 || n[1] > 1 || n[1] < 0 || n[2] < 0 || n[2] > 5 || n[4] < 0 || n[4] > 1 {
			return nil, fmt.Errorf("+CLCC: out of range in %q", l)
		}
		if seen[n[0]] {
			return nil, fmt.Errorf("+CLCC: index %d twice", n[0])
		}
		seen[n[0]] = true
		c := CLCCCall{Index: n[0], Incoming: n[1] == 1, State: n[2], Mode: n[3], Multiparty: n[4] == 1}
		if len(p) > 5 {
			c.Number = cleanNumber(p[5])
		}
		out = append(out, c)
	}
	return out, nil
}

// ParseCLIP reads the number from "+CLIP: "<number>",<type>,...". ok is
// false for other lines; an empty number means it was withheld.
func ParseCLIP(line string) (number string, ok bool) {
	v, ok := field([]string{line}, "+CLIP:")
	if !ok {
		return "", false
	}
	return cleanNumber(splitCSV(v)[0]), true
}

// cleanNumber keeps what a phone number may hold.
func cleanNumber(s string) string {
	s = strings.TrimSpace(s)
	if len(s) > 40 {
		return ""
	}
	for _, r := range s {
		if !strings.ContainsRune("+0123456789*#", r) {
			return ""
		}
	}
	return s
}
