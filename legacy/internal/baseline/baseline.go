// Package baseline parses the standard 3GPP TS 27.007 answers that every
// cellular module is supposed to understand. It is the "works with anything
// that has an AT port" layer; vendor-specific details live in module
// profiles. Anything a module does not support is simply left empty.
package baseline

import (
	"errors"
	"strconv"
	"strings"
)

// ErrNoAnswer means the expected "+XYZ:" line was not in the response.
var ErrNoAnswer = errors.New("baseline: expected line not found")

// field returns the text after "prefix" on the first line that has it.
func field(lines []string, prefix string) (string, bool) {
	for _, l := range lines {
		if strings.HasPrefix(strings.ToUpper(l), strings.ToUpper(prefix)) {
			return strings.TrimSpace(l[len(prefix):]), true
		}
	}
	return "", false
}

// splitCSV splits on commas outside double quotes and unquotes the parts.
func splitCSV(s string) []string {
	var out []string
	var cur strings.Builder
	inQ := false
	for _, r := range s {
		switch {
		case r == '"':
			inQ = !inQ
		case r == ',' && !inQ:
			out = append(out, strings.TrimSpace(cur.String()))
			cur.Reset()
		default:
			cur.WriteRune(r)
		}
	}
	out = append(out, strings.TrimSpace(cur.String()))
	return out
}

func atoi(s string) (int, bool) {
	n, err := strconv.Atoi(strings.TrimSpace(s))
	return n, err == nil
}

func intPtr(v int) *int           { return &v }
func floatPtr(v float64) *float64 { return &v }

// ------------------------------------------------------------------ +CSQ

// CSQ is the legacy signal report (+CSQ: <rssi>,<ber>).
type CSQ struct {
	RSSIdBm *int `json:"rssi_dbm,omitempty"` // nil when unknown (99)
	BER     *int `json:"ber,omitempty"`      // 0..7, nil when unknown
}

// ParseCSQ parses AT+CSQ.
func ParseCSQ(lines []string) (CSQ, error) {
	v, ok := field(lines, "+CSQ:")
	if !ok {
		return CSQ{}, ErrNoAnswer
	}
	p := splitCSV(v)
	var c CSQ
	if n, ok := atoi(p[0]); ok && n >= 0 && n <= 31 {
		c.RSSIdBm = intPtr(-113 + 2*n)
	}
	if len(p) > 1 {
		if n, ok := atoi(p[1]); ok && n >= 0 && n <= 7 {
			c.BER = intPtr(n)
		}
	}
	return c, nil
}

// ------------------------------------------------------------------ +CESQ

// CESQ is the extended signal report. LTE and NR values are in dBm / dB;
// nil means the module reported "not known" (255) or did not send the field.
type CESQ struct {
	RSRPdBm   *float64 `json:"rsrp_dbm,omitempty"`
	RSRQdB    *float64 `json:"rsrq_db,omitempty"`
	SSRSRPdBm *float64 `json:"ss_rsrp_dbm,omitempty"`
	SSRSRQdB  *float64 `json:"ss_rsrq_db,omitempty"`
	SSSINRdB  *float64 `json:"ss_sinr_db,omitempty"`
}

// ParseCESQ parses AT+CESQ:
// +CESQ: <rxlev>,<ber>,<rscp>,<ecno>,<rsrq>,<rsrp>[,<ss_rsrq>,<ss_rsrp>,<ss_sinr>]
// Each value is the lower edge of the 27.007 range it encodes.
func ParseCESQ(lines []string) (CESQ, error) {
	v, ok := field(lines, "+CESQ:")
	if !ok {
		return CESQ{}, ErrNoAnswer
	}
	p := splitCSV(v)
	get := func(i, max int) (int, bool) {
		if i >= len(p) {
			return 0, false
		}
		n, ok := atoi(p[i])
		if !ok || n < 0 || n > max {
			return 0, false
		}
		return n, true
	}
	var c CESQ
	if n, ok := get(4, 34); ok {
		c.RSRQdB = floatPtr(-20 + 0.5*float64(n))
	}
	if n, ok := get(5, 97); ok {
		c.RSRPdBm = floatPtr(-141 + float64(n))
	}
	if n, ok := get(6, 127); ok {
		c.SSRSRQdB = floatPtr(-43 + 0.5*float64(n))
	}
	if n, ok := get(7, 127); ok {
		c.SSRSRPdBm = floatPtr(-157 + float64(n))
	}
	if n, ok := get(8, 127); ok {
		c.SSSINRdB = floatPtr(-23 + 0.5*float64(n))
	}
	return c, nil
}

// ------------------------------------------------------------------ +COPS

// Operator is what AT+COPS? reports.
type Operator struct {
	Name    string `json:"name,omitempty"`
	Format  int    `json:"format,omitempty"` // 0 long alphanumeric, 1 short, 2 numeric
	AcT     *int   `json:"act,omitempty"`
	AcTName string `json:"act_name,omitempty"`
}

// AcTName names a 27.007 access technology value.
func AcTName(act int) string {
	switch act {
	case 0, 1, 3, 8:
		return "2G"
	case 2, 4, 5, 6:
		return "3G"
	case 7:
		return "LTE"
	case 9:
		return "NB-IoT"
	case 10:
		return "LTE (5G core)"
	case 11, 12:
		return "5G SA"
	case 13:
		return "5G NSA"
	}
	return ""
}

// ParseCOPS parses AT+COPS?: +COPS: <mode>[,<format>,<oper>[,<AcT>]]
func ParseCOPS(lines []string) (Operator, error) {
	v, ok := field(lines, "+COPS:")
	if !ok {
		return Operator{}, ErrNoAnswer
	}
	p := splitCSV(v)
	var o Operator
	if len(p) >= 3 {
		o.Format, _ = atoi(p[1])
		o.Name = p[2]
	}
	if len(p) >= 4 {
		if n, ok := atoi(p[3]); ok {
			o.AcT = intPtr(n)
			o.AcTName = AcTName(n)
		}
	}
	return o, nil
}

// ------------------------------------------------------------------ +CREG / +CEREG / +C5GREG

// Registration is the <stat> of a +CxREG answer.
type Registration struct {
	Stat int    `json:"stat"`
	Name string `json:"name"`
}

// RegName names a 27.007 registration status.
func RegName(stat int) string {
	switch stat {
	case 0:
		return "not registered"
	case 1:
		return "home"
	case 2:
		return "searching"
	case 3:
		return "denied"
	case 4:
		return "unknown"
	case 5:
		return "roaming"
	case 6, 7:
		return "SMS only"
	case 8:
		return "emergency only"
	case 10:
		return "home (CSFB not preferred)"
	case 11:
		return "roaming (CSFB not preferred)"
	}
	return "stat " + strconv.Itoa(stat)
}

// IsRegistered reports home or roaming (including SMS-only variants).
func (r Registration) IsRegistered() bool {
	switch r.Stat {
	case 1, 5, 6, 7, 10, 11:
		return true
	}
	return false
}

// ParseReg parses the read form "+CEREG: <n>,<stat>[,...]" for the given
// prefix ("+CREG:", "+CGREG:", "+CEREG:", "+C5GREG:").
func ParseReg(lines []string, prefix string) (Registration, error) {
	v, ok := field(lines, prefix)
	if !ok {
		return Registration{}, ErrNoAnswer
	}
	p := splitCSV(v)
	if len(p) < 2 {
		return Registration{}, ErrNoAnswer
	}
	stat, ok := atoi(p[1])
	if !ok {
		return Registration{}, ErrNoAnswer
	}
	return Registration{Stat: stat, Name: RegName(stat)}, nil
}

// ------------------------------------------------------------------ SIM, radio, identity

// SIMState reads AT+CPIN? from its info lines and final result code.
func SIMState(lines []string, final string) string {
	if v, ok := field(lines, "+CPIN:"); ok {
		return v // READY, SIM PIN, SIM PUK, ...
	}
	if strings.HasPrefix(final, "+CME ERROR:") {
		switch strings.TrimSpace(strings.TrimPrefix(final, "+CME ERROR:")) {
		case "10", "SIM not inserted":
			return "NOT INSERTED"
		case "13", "SIM failure":
			return "FAILURE"
		case "14", "SIM busy":
			return "BUSY"
		}
		return final
	}
	return ""
}

// ParseCFUN parses AT+CFUN? ("+CFUN: 1" or "+CFUN: 1,0").
func ParseCFUN(lines []string) (int, error) {
	v, ok := field(lines, "+CFUN:")
	if !ok {
		return 0, ErrNoAnswer
	}
	n, ok := atoi(splitCSV(v)[0])
	if !ok {
		return 0, ErrNoAnswer
	}
	return n, nil
}

// Text returns the information text of a simple query such as AT+CGMI,
// accepting both the bare form and the "+CGMI: ..." form.
func Text(lines []string, prefix string) string {
	if v, ok := field(lines, prefix); ok {
		return strings.Trim(v, `"`)
	}
	for _, l := range lines {
		if s := strings.TrimSpace(l); s != "" {
			return strings.Trim(s, `"`)
		}
	}
	return ""
}

// ParseIMEI finds the IMEI in the answer to AT+CGSN.
func ParseIMEI(lines []string) string {
	for _, l := range lines {
		s := strings.Trim(strings.TrimSpace(strings.TrimPrefix(l, "+CGSN:")), `" `)
		if len(s) >= 14 && len(s) <= 17 && allDigits(s) {
			return s
		}
	}
	return ""
}

func allDigits(s string) bool {
	for _, r := range s {
		if r < '0' || r > '9' {
			return false
		}
	}
	return s != ""
}

// ICCIDCommand reads EF_ICCID (file 2FE2) through the standard restricted
// SIM access command; ParseICCID decodes the answer.
const ICCIDCommand = "AT+CRSM=176,12258,0,0,10"

// ParseICCID decodes "+CRSM: 144,0,"98680021436587092143"" (swapped BCD).
func ParseICCID(lines []string) string {
	v, ok := field(lines, "+CRSM:")
	if !ok {
		return ""
	}
	p := splitCSV(v)
	if len(p) < 3 || p[0] != "144" {
		return ""
	}
	hex := p[2]
	var b strings.Builder
	for i := 0; i+1 < len(hex); i += 2 {
		b.WriteByte(hex[i+1])
		b.WriteByte(hex[i])
	}
	s := strings.TrimRight(strings.ToUpper(b.String()), "F")
	if !allDigits(s) {
		return ""
	}
	return s
}

// ------------------------------------------------------------------ +CIREG

// IMS is the IMS registration state (AT+CIREG?, 27.007 §8.71). IMS carries
// VoLTE calls and, on 5G SA and some LTE networks, SMS.
type IMS struct {
	Registered bool `json:"registered"`
	// Services the network accepted, when the module reports them
	// (<ext_info>, only with AT+CIREG=2 on most modules).
	Voice bool `json:"voice,omitempty"`
	SMS   bool `json:"sms,omitempty"`
	Ext   *int `json:"ext,omitempty"`
}

// ParseCIREG parses "+CIREG: <n>,<reg_info>[,<ext_info>]". Some firmware
// (Fibocom FM650) prints "+ CIREG:" with a space.
func ParseCIREG(lines []string) (IMS, error) {
	for _, l := range lines {
		u := strings.ToUpper(strings.Join(strings.Fields(l), ""))
		if !strings.HasPrefix(u, "+CIREG:") {
			continue
		}
		p := splitCSV(u[len("+CIREG:"):])
		if len(p) < 2 {
			return IMS{}, ErrNoAnswer
		}
		reg, ok := atoi(p[1])
		if !ok {
			return IMS{}, ErrNoAnswer
		}
		ims := IMS{Registered: reg == 1}
		if len(p) >= 3 {
			if ext, ok := atoi(p[2]); ok {
				ims.Ext = intPtr(ext)
				ims.Voice = ext&1 != 0
				ims.SMS = ext&4 != 0
			}
		}
		return ims, nil
	}
	return IMS{}, ErrNoAnswer
}
