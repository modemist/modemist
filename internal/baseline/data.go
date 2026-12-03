package baseline

import (
	"net/netip"
	"strconv"
	"strings"
)

// ------------------------------------------------------------------ PDP contexts

// PDPContext is one data context (27.007 +CGDCONT / +CGACT / +CGCONTRDP).
type PDPContext struct {
	CID    int      `json:"cid"`
	Type   string   `json:"type,omitempty"` // IP, IPV6, IPV4V6
	APN    string   `json:"apn"`
	Active bool     `json:"active"`
	Addrs  []string `json:"addrs,omitempty"` // the module's addresses (+CGCONTRDP)
	DNS    []string `json:"dns,omitempty"`
	IMS    bool     `json:"ims,omitempty"` // an IMS / emergency context, not for data
}

// IsIMSAPN reports APNs that carry IMS or emergency calls rather than data.
func IsIMSAPN(apn string) bool {
	switch strings.ToLower(strings.TrimSpace(apn)) {
	case "ims", "sos", "emergency", "ims.mnc", "xcap":
		return true
	}
	return strings.HasPrefix(strings.ToLower(apn), "ims.")
}

// ParseCGDCONT parses "+CGDCONT: <cid>,"<type>","<apn>",..." lines.
func ParseCGDCONT(lines []string) []PDPContext {
	var out []PDPContext
	for _, l := range lines {
		v, ok := field([]string{l}, "+CGDCONT:")
		if !ok {
			continue
		}
		p := splitCSV(v)
		cid, ok := atoi(p[0])
		if !ok || len(p) < 3 {
			continue
		}
		out = append(out, PDPContext{CID: cid, Type: strings.ToUpper(p[1]), APN: p[2], IMS: IsIMSAPN(p[2])})
	}
	return out
}

// Auth is a context's login: AT+CGAUTH? or a vendor equivalent.
type Auth struct {
	CID      int
	Protocol int // 0 none, 1 PAP, 2 CHAP, 3 PAP or CHAP (vendors)
	Username string
	Password string // most modules do not give it back
}

// AuthNames are the API names of the login protocols, by number.
var AuthNames = map[int]string{0: "none", 1: "pap", 2: "chap", 3: "pap_chap"}

// AuthNumber is the protocol number for an API name.
func AuthNumber(name string) (int, bool) {
	for n, s := range AuthNames {
		if s == name {
			return n, true
		}
	}
	return 0, false
}

// ParseCGAUTH parses "+CGAUTH: <cid>,<auth_prot>[,<userid>[,<password>]]"
// lines (27.007 10.1.31; Fibocom also gives the password back).
func ParseCGAUTH(lines []string) map[int]Auth {
	out := map[int]Auth{}
	for _, l := range lines {
		v, ok := field([]string{l}, "+CGAUTH:")
		if !ok {
			continue
		}
		p := splitCSV(v)
		cid, ok1 := atoi(p[0])
		if !ok1 || len(p) < 2 {
			continue
		}
		prot, ok2 := atoi(p[1])
		if !ok2 {
			continue
		}
		a := Auth{CID: cid, Protocol: prot}
		if len(p) > 2 {
			a.Username = p[2]
		}
		if len(p) > 3 {
			a.Password = p[3]
		}
		out[cid] = a
	}
	return out
}

// ParseCGACT parses "+CGACT: <cid>,<state>" lines: cid -> active.
func ParseCGACT(lines []string) map[int]bool {
	out := map[int]bool{}
	for _, l := range lines {
		v, ok := field([]string{l}, "+CGACT:")
		if !ok {
			continue
		}
		p := splitCSV(v)
		if len(p) < 2 {
			continue
		}
		cid, ok1 := atoi(p[0])
		st, ok2 := atoi(p[1])
		if ok1 && ok2 {
			out[cid] = st == 1
		}
	}
	return out
}

// ContextAddrs is what +CGCONTRDP says about one context.
type ContextAddrs struct {
	APN   string
	Addrs []string
	DNS   []string
}

// ParseCGCONTRDP parses "+CGCONTRDP: <cid>,<bearer>,<apn>,<addr and mask>,
// <gw>,<dns1>,<dns2>,..." lines (one per address family): cid -> addresses.
func ParseCGCONTRDP(lines []string) map[int]ContextAddrs {
	out := map[int]ContextAddrs{}
	for _, l := range lines {
		v, ok := field([]string{l}, "+CGCONTRDP:")
		if !ok {
			continue
		}
		p := splitCSV(v)
		cid, ok := atoi(p[0])
		if !ok {
			continue
		}
		c := out[cid]
		if len(p) > 2 && c.APN == "" {
			c.APN = p[2]
		}
		if len(p) > 3 {
			if a := addrOnly(p[3]); a != "" {
				c.Addrs = append(c.Addrs, a)
			}
		}
		for i := 5; i <= 6 && i < len(p); i++ {
			if a := addrOnly(p[i]); a != "" && a != "0.0.0.0" && a != "::" {
				c.DNS = append(c.DNS, a)
			}
		}
		out[cid] = c
	}
	return out
}

// addrOnly turns the 27.007 forms into an address: "10.1.2.3.255.255.255.0"
// (address and mask, dotted), 16 / 32 dotted bytes for IPv6, or a plain
// address (with +CGPIAF set, "addr mask" separated by a space).
func addrOnly(s string) string {
	s = strings.TrimSpace(s)
	if s == "" {
		return ""
	}
	if a, err := netip.ParseAddr(strings.Fields(s)[0]); err == nil {
		return a.String()
	}
	parts := strings.Split(s, ".")
	bytesOf := func(n int) ([]byte, bool) {
		b := make([]byte, n)
		for i := 0; i < n; i++ {
			v, err := strconv.Atoi(parts[i])
			if err != nil || v < 0 || v > 255 {
				return nil, false
			}
			b[i] = byte(v)
		}
		return b, true
	}
	switch len(parts) {
	case 8: // IPv4 + mask
		if b, ok := bytesOf(4); ok {
			return netip.AddrFrom4([4]byte(b)).String()
		}
	case 16, 32: // IPv6 (+ mask)
		if b, ok := bytesOf(16); ok {
			return netip.AddrFrom16([16]byte(b)).String()
		}
	}
	return ""
}
