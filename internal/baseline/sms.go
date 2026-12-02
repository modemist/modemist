package baseline

import "strings"

// Storage is one +CPMS memory: name, messages used, capacity.
type Storage struct {
	Name  string `json:"name"`
	Used  int    `json:"used"`
	Total int    `json:"total"`
}

// ParseCPMS parses AT+CPMS? (27.005):
// +CPMS: "ME",3,180,"ME",3,180,"ME",3,180  — the first triple is <mem1>,
// the storage that AT+CMGL / AT+CMGR / AT+CMGD act on.
func ParseCPMS(lines []string) (Storage, error) {
	v, ok := field(lines, "+CPMS:")
	if !ok {
		return Storage{}, ErrNoAnswer
	}
	p := splitCSV(v)
	if len(p) < 3 {
		return Storage{}, ErrNoAnswer
	}
	used, ok1 := atoi(p[1])
	total, ok2 := atoi(p[2])
	if !ok1 || !ok2 {
		return Storage{}, ErrNoAnswer
	}
	return Storage{Name: p[0], Used: used, Total: total}, nil
}

// ParseCNMI returns the <mt> field of AT+CNMI? ("+CNMI: 2,1,0,0,0"):
// 1 means new messages are stored and announced with +CMTI.
func ParseCNMI(lines []string) (mode, mt int, err error) {
	v, ok := field(lines, "+CNMI:")
	if !ok {
		return 0, 0, ErrNoAnswer
	}
	p := splitCSV(v)
	if len(p) < 2 {
		return 0, 0, ErrNoAnswer
	}
	mode, ok1 := atoi(p[0])
	mt, ok2 := atoi(p[1])
	if !ok1 || !ok2 {
		return 0, 0, ErrNoAnswer
	}
	return mode, mt, nil
}

// ParseCMTI parses the new-message URC: +CMTI: "ME",4
func ParseCMTI(line string) (mem string, index int, ok bool) {
	if !strings.HasPrefix(strings.ToUpper(line), "+CMTI:") {
		return "", 0, false
	}
	p := splitCSV(strings.TrimSpace(line[len("+CMTI:"):]))
	if len(p) < 2 {
		return "", 0, false
	}
	index, ok = atoi(p[1])
	return p[0], index, ok
}

// ListedPDU is one message from AT+CMGL=4 in PDU mode.
type ListedPDU struct {
	Index int
	Stat  int // 0 received unread, 1 received read, 2 stored unsent, 3 stored sent
	PDU   string
}

// ParseCMGL parses the PDU-mode listing:
//
//	+CMGL: <index>,<stat>,[<alpha>],<length>
//	<pdu>
func ParseCMGL(lines []string) []ListedPDU {
	var out []ListedPDU
	for i := 0; i < len(lines); i++ {
		l := lines[i]
		if !strings.HasPrefix(strings.ToUpper(l), "+CMGL:") {
			continue
		}
		p := splitCSV(strings.TrimSpace(l[len("+CMGL:"):]))
		if len(p) < 2 || i+1 >= len(lines) {
			continue
		}
		idx, ok1 := atoi(p[0])
		stat, ok2 := atoi(p[1])
		next := strings.TrimSpace(lines[i+1])
		if !ok1 || !ok2 || strings.HasPrefix(next, "+CMGL:") || !isHex(next) {
			continue
		}
		out = append(out, ListedPDU{Index: idx, Stat: stat, PDU: next})
		i++
	}
	return out
}

func isHex(s string) bool {
	if s == "" || len(s)%2 != 0 {
		return false
	}
	for _, r := range s {
		if !(r >= '0' && r <= '9' || r >= 'a' && r <= 'f' || r >= 'A' && r <= 'F') {
			return false
		}
	}
	return true
}

// ParseCMGR parses a PDU-mode read: "+CMGR: <stat>,[<alpha>],<length>" then
// the PDU line.
func ParseCMGR(lines []string) (stat int, pdu string, ok bool) {
	for i, l := range lines {
		if !strings.HasPrefix(strings.ToUpper(l), "+CMGR:") || i+1 >= len(lines) {
			continue
		}
		p := splitCSV(strings.TrimSpace(l[len("+CMGR:"):]))
		st, ok1 := atoi(p[0])
		next := strings.TrimSpace(lines[i+1])
		if ok1 && isHex(next) {
			return st, next, true
		}
	}
	return 0, "", false
}
