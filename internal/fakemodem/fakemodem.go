// Package fakemodem is a scripted stand-in for a cellular module's AT port,
// used by tests and by cmd/fakemodem to develop without hardware.
//
// The default answers imitate a Quectel RM520N-GL. They are synthetic: the
// formats follow the vendor AT manual, the values are made up.
package fakemodem

import (
	"encoding/hex"
	"fmt"
	"io"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/sms"
)

// smsCapacity is the size of the fake "ME" storage.
const smsCapacity = 50

type stored struct {
	index int
	stat  int // 0 unread, 1 read, 2 unsent, 3 sent
	pdu   string
}

// Modem answers AT commands written to it.
type Modem struct {
	mu        sync.Mutex
	w         io.Writer
	echo      bool
	answers   map[string][]string
	inSMSText bool
	smsRef    int

	pduMode bool
	mem1    string
	store   []stored // the "ME" storage; "SM" is always empty
	nextIdx int
	sent    []string // PDUs (or text) received with AT+CMGS

	// IMS: whether the SIM has VoLTE, whether the carrier profile turns
	// IMS on by itself (switch 0), and whether IMS registered at boot.
	simVoLTE, carrierIMS, imsReg bool
	onReboot                     func()
	downUntil                    time.Time // pty mode: silent while "rebooting"
	boots                        int
	log                          []string // every command received, upper-cased
	quiet                        time.Duration

	// Data: the USB network mode in effect since boot (usbnet), and the APN
	// the SIM needs ("" = any APN works, as for normal consumer SIMs).
	bootNet     int
	apnRequired string

	// Radio: AT+CFUN=0 / 4 turn it off until AT+CFUN=1 or a restart; while
	// off the module is not registered and has no signal.
	radioOff bool
	cfunOff  int

	// auth: login per context, as raw "<prot>,"<user>","<pass>"" (AT+CGAUTH
	// and Quectel AT+QICSGP both land here).
	auth map[string]string

	// Calls: the module's call list, how often an incoming call rings, how
	// long the far end takes to answer an outgoing call (0 = never), and a
	// final result for the next ATD instead of OK.
	calls      []fakeCall
	ringEvery  time.Duration
	autoAnswer time.Duration
	dialResult string

	// Call audio: the USB composition (Quectel AT+QCFG="usbcfg", kept
	// across restarts) and AT+QPCMV (forgotten at restart).
	usbcfg string
	pcmv   string
}

type fakeCall struct {
	index    int
	incoming bool
	state    int // +CLCC <stat>
	number   string
}

// RequireAPN makes data come up only with this APN on the data context
// (an IoT SIM); "" accepts any.
func (m *Modem) RequireAPN(apn string) {
	m.mu.Lock()
	m.apnRequired = apn
	m.mu.Unlock()
}

// dataUp: the module dials by itself (ECM / RNDIS since boot, rule 0 of
// AT+QMAP="MPDN_rule" with auto connect on), is registered, and the APN
// fits. Called with mu held.
func (m *Modem) dataUpLocked() bool {
	if m.radioOff || (m.bootNet != 1 && m.bootNet != 3) {
		return false
	}
	reg := false
	for _, l := range m.answers["AT+CEREG?"] {
		if strings.HasSuffix(l, ",1") || strings.HasSuffix(l, ",5") {
			reg = true
		}
	}
	auto := false
	for _, l := range m.answers[`AT+QMAP="MPDN_RULE"`] {
		if p := strings.Split(l, ","); len(p) >= 6 && strings.TrimSpace(p[1]) == "0" && strings.TrimSpace(p[5]) == "1" {
			auto = true
		}
	}
	return reg && auto && (m.apnRequired == "" || strings.EqualFold(m.apnRequired, m.apnLocked(1)))
}

// apnLocked returns the APN of a context from the AT+CGDCONT? answer.
func (m *Modem) apnLocked(cid int) string {
	for _, l := range m.answers["AT+CGDCONT?"] {
		p := strings.Split(strings.TrimPrefix(l, "+CGDCONT: "), ",")
		if len(p) >= 3 && strings.TrimSpace(p[0]) == strconv.Itoa(cid) {
			return strings.Trim(p[2], `"`)
		}
	}
	return ""
}

// dataCommand answers the PDP context commands from the modem's state.
func (m *Modem) dataCommand(w io.Writer, u, raw string) bool {
	switch {
	case u == "AT+CGACT?":
		m.mu.Lock()
		d, ims := m.dataUpLocked(), m.imsReg
		m.mu.Unlock()
		b := func(v bool) string {
			if v {
				return "1"
			}
			return "0"
		}
		m.reply(w, "+CGACT: 1,"+b(d), "+CGACT: 2,"+b(ims), "OK")
	case u == "AT+CGCONTRDP":
		m.mu.Lock()
		d, ims, apn := m.dataUpLocked(), m.imsReg, m.apnLocked(1)
		m.mu.Unlock()
		var lines []string
		if d {
			lines = append(lines, `+CGCONTRDP: 1,5,"`+apn+`","10.12.34.56.255.255.255.0","10.12.34.1","211.136.17.107","211.136.20.203"`)
		}
		if ims {
			lines = append(lines, `+CGCONTRDP: 2,6,"ims","2409:8000::1 ffff::","","",""`)
		}
		m.reply(w, append(lines, "OK")...)
	case strings.HasPrefix(u, "AT+CGDCONT=") && !strings.HasSuffix(u, "?"):
		// AT+CGDCONT=<cid>,"<type>","<apn>": keep the original case of the APN
		v := raw[len("AT+CGDCONT="):]
		p := strings.SplitN(v, ",", 3)
		if len(p) < 3 {
			m.reply(w, "ERROR")
			return true
		}
		cid := strings.TrimSpace(p[0])
		m.mu.Lock()
		lines := m.answers["AT+CGDCONT?"]
		var out []string
		done := false
		for _, l := range lines {
			if strings.HasPrefix(l, "+CGDCONT: "+cid+",") {
				l, done = "+CGDCONT: "+cid+","+p[1]+","+p[2]+`,"0.0.0.0",0,0`, true
			}
			if l != "OK" {
				out = append(out, l)
			}
		}
		if !done {
			out = append(out, "+CGDCONT: "+cid+","+p[1]+","+p[2]+`,"0.0.0.0",0,0`)
		}
		m.answers["AT+CGDCONT?"] = append(out, "OK")
		m.mu.Unlock()
		m.reply(w, "OK")
	case strings.HasPrefix(u, "AT+CGAUTH=") && u != "AT+CGAUTH=?":
		// AT+CGAUTH=<cid>,<prot>[,"<user>","<pass>"]
		p := strings.SplitN(raw[len("AT+CGAUTH="):], ",", 2)
		if len(p) < 2 {
			m.reply(w, "ERROR")
			return true
		}
		m.setAuth(strings.TrimSpace(p[0]), p[1])
		m.reply(w, "OK")
	case u == "AT+CGAUTH?":
		m.mu.Lock()
		var lines []string
		for cid, a := range m.auth {
			f := strings.Split(a, ",")
			lines = append(lines, "+CGAUTH: "+cid+","+strings.Join(f[:min(2, len(f))], ","))
		}
		m.mu.Unlock()
		m.reply(w, append(lines, "OK")...)
	case strings.HasPrefix(u, "AT+QICSGP=") && strings.Count(u, ",") >= 5:
		// AT+QICSGP=<cid>,<pdp>,"<apn>","<user>","<pass>",<auth>
		p := strings.Split(raw[len("AT+QICSGP="):], ",")
		if len(p) != 6 {
			m.reply(w, "ERROR")
			return true
		}
		m.setAuth(strings.TrimSpace(p[0]), p[5]+","+p[3]+","+p[4])
		m.reply(w, "OK")
	default:
		return false
	}
	return true
}

func (m *Modem) setAuth(cid, rest string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.auth == nil {
		m.auth = map[string]string{}
	}
	m.auth[cid] = rest
}

// Auth returns the login last set for a context: "<prot>,"<user>","<pass>"".
func (m *Modem) Auth(cid int) string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.auth[strconv.Itoa(cid)]
}

// SetRebootQuiet sets how long the modem stays silent after a restart
// command when nothing handles OnReboot (default 5 s).
func (m *Modem) SetRebootQuiet(d time.Duration) {
	m.mu.Lock()
	m.quiet = d
	m.mu.Unlock()
}

// Received returns every command received so far (upper-cased).
func (m *Modem) Received() []string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return append([]string(nil), m.log...)
}

// New returns a modem with echo on (the default of real modules), IMS on
// and registered.
func New() *Modem {
	m := &Modem{echo: true, answers: defaultAnswers(), smsRef: 11, mem1: "ME", simVoLTE: true, carrierIMS: true}
	m.Boot()
	return m
}

// NewFresh returns an RM520N as it comes from the shop: QMI, IMS switch on
// "follow the carrier profile" (which leaves it off for this SIM), auto
// dial off. The SIM has VoLTE, so IMS registers once it is forced on.
func NewFresh() *Modem {
	m := New()
	m.carrierIMS = false
	m.Set(`AT+QCFG="ims"`, `+QCFG: "ims",0,0`, "OK")
	m.Set(`AT+QCFG="usbnet"`, `+QCFG: "usbnet",0`, "OK")
	m.Set(`AT+QMAP="auto_connect"`, `+QMAP: "auto_connect",0,0`, "OK")
	m.Boot()
	m.mu.Lock()
	m.boots = 1 // one start-up, as from New
	m.mu.Unlock()
	return m
}

// SetSIM says whether the SIM has VoLTE (IMS can register at all).
func (m *Modem) SetSIM(volte bool) {
	m.mu.Lock()
	m.simVoLTE = volte
	m.mu.Unlock()
	m.Boot()
	m.mu.Lock()
	m.boots-- // the same start-up, with another SIM
	m.mu.Unlock()
}

// OnReboot is called after the modem answered a restart command; without
// it the modem goes silent for a few seconds and then says RDY.
func (m *Modem) OnReboot(fn func()) {
	m.mu.Lock()
	m.onReboot = fn
	m.mu.Unlock()
}

// Boot applies settings that take effect at start-up (IMS).
func (m *Modem) Boot() {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.boots++
	m.radioOff = false
	m.pcmv = ""
	setting := 0
	if l := m.answers[`AT+QCFG="IMS"`]; len(l) > 0 {
		if _, v, ok := strings.Cut(l[0], `"ims",`); ok {
			setting, _ = strconv.Atoi(strings.SplitN(v, ",", 2)[0])
		}
	}
	switch setting {
	case 1:
		m.imsReg = m.simVoLTE
	case 0:
		m.imsReg = m.simVoLTE && m.carrierIMS
	default:
		m.imsReg = false
	}
	reg := 0
	if m.imsReg {
		reg = 1
	}
	m.answers["AT+CIREG?"] = []string{"+CIREG: 0," + strconv.Itoa(reg), "OK"}
	m.bootNet = 0
	if l := m.answers[`AT+QCFG="USBNET"`]; len(l) > 0 {
		if _, v, ok := strings.Cut(l[0], `"usbnet",`); ok {
			m.bootNet, _ = strconv.Atoi(strings.TrimSpace(v))
		}
	}
	m.answers[`AT+QCFG="IMS"`] = []string{fmt.Sprintf(`+QCFG: "ims",%d,%d`, setting, reg), "OK"}
}

// Boots counts start-ups (1 after New).
func (m *Modem) Boots() int {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.boots
}

// DeliverSMS stores an incoming message (split into parts if long) and
// announces each part with +CMTI, like a module receiving it from the network.
func (m *Modem) DeliverSMS(sender, text string) error {
	m.mu.Lock()
	ref := uint16(m.nextIdx % 256)
	m.mu.Unlock()
	pdus, err := sms.EncodeDeliver(sms.DeliverOptions{
		ServiceCenter: "+8613800100500", Sender: sender, Text: text,
		Time: time.Now().Truncate(time.Second), ConcatReference: ref,
	})
	if err != nil {
		return err
	}
	for _, p := range pdus {
		m.mu.Lock()
		idx := m.nextIdx
		m.nextIdx++
		m.store = append(m.store, stored{index: idx, stat: 0, pdu: p})
		m.mu.Unlock()
		m.Inject(fmt.Sprintf(`+CMTI: "ME",%d`, idx))
	}
	return nil
}

// RemoveStored deletes a stored message behind Modemist's back, as another
// program or the module itself might.
func (m *Modem) RemoveStored(index int) {
	m.mu.Lock()
	defer m.mu.Unlock()
	for i, e := range m.store {
		if e.index == index {
			m.store = append(m.store[:i], m.store[i+1:]...)
			return
		}
	}
}

// Stored returns the indices currently in the "ME" storage.
func (m *Modem) Stored() []int {
	m.mu.Lock()
	defer m.mu.Unlock()
	var out []int
	for _, e := range m.store {
		out = append(out, e.index)
	}
	return out
}

// SetICCID changes the ICCID the SIM reports (a SIM swap). The storage is
// left as is.
func (m *Modem) SetICCID(iccid string) {
	var b strings.Builder
	for i := 0; i+1 < len(iccid); i += 2 {
		b.WriteByte(iccid[i+1])
		b.WriteByte(iccid[i])
	}
	if len(iccid)%2 == 1 {
		b.WriteString("F" + iccid[len(iccid)-1:])
	}
	m.Set("AT+CRSM=176,12258,0,0,10", `+CRSM: 144,0,"`+b.String()+`"`, "OK")
}

// Sent returns what was submitted with AT+CMGS (hex PDUs in PDU mode).
func (m *Modem) Sent() []string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return append([]string(nil), m.sent...)
}

// tpduLen is the <length> of +CMGL / +CMGR: octets after the SMSC part.
func tpduLen(pdu string) int {
	b, err := hex.DecodeString(pdu)
	if err != nil || len(b) == 0 {
		return 0
	}
	return len(b) - 1 - int(b[0])
}

// smsCommand handles the 27.005 commands; ok=false means "not an SMS command".
func (m *Modem) smsCommand(w io.Writer, u string) bool {
	m.mu.Lock()
	switch {
	case u == "AT+CMGF=0" || u == "AT+CMGF=1":
		m.pduMode = u == "AT+CMGF=0"
		m.mu.Unlock()
		m.reply(w, "OK")
	case u == "AT+CMGF?":
		mode := 1
		if m.pduMode {
			mode = 0
		}
		m.mu.Unlock()
		m.reply(w, "+CMGF: "+strconv.Itoa(mode), "OK")
	case u == "AT+CNMI?":
		m.mu.Unlock()
		m.reply(w, "+CNMI: 2,1,0,0,0", "OK")
	case strings.HasPrefix(u, "AT+CNMI="):
		m.mu.Unlock()
		m.reply(w, "OK")
	case u == "AT+CPMS?":
		n := 0
		if m.mem1 == "ME" {
			n = len(m.store)
		}
		mem := m.mem1
		m.mu.Unlock()
		t := fmt.Sprintf(`"%s",%d,%d`, mem, n, smsCapacity)
		m.reply(w, "+CPMS: "+t+","+t+","+t, "OK")
	case strings.HasPrefix(u, "AT+CPMS="):
		mem := strings.Trim(strings.SplitN(strings.TrimPrefix(u, "AT+CPMS="), ",", 2)[0], `"`)
		if mem != "ME" && mem != "SM" {
			m.mu.Unlock()
			m.reply(w, "+CMS ERROR: 302")
			return true
		}
		m.mem1 = mem
		n := 0
		if mem == "ME" {
			n = len(m.store)
		}
		m.mu.Unlock()
		t := fmt.Sprintf("%d,%d", n, smsCapacity)
		m.reply(w, "+CPMS: "+t+","+t+","+t, "OK")
	case u == "AT+CMGL=4":
		if !m.pduMode {
			m.mu.Unlock()
			m.reply(w, "+CMS ERROR: 302")
			return true
		}
		var lines []string
		if m.mem1 == "ME" {
			for i := range m.store {
				e := &m.store[i]
				lines = append(lines, fmt.Sprintf("+CMGL: %d,%d,,%d", e.index, e.stat, tpduLen(e.pdu)), e.pdu)
				if e.stat == 0 {
					e.stat = 1 // listing marks received messages read
				}
			}
		}
		m.mu.Unlock()
		m.reply(w, append(lines, "OK")...)
	case strings.HasPrefix(u, "AT+CMGR="):
		idx, _ := strconv.Atoi(strings.TrimPrefix(u, "AT+CMGR="))
		var line, pdu string
		if m.pduMode && m.mem1 == "ME" {
			for i := range m.store {
				e := &m.store[i]
				if e.index == idx {
					line, pdu = fmt.Sprintf("+CMGR: %d,,%d", e.stat, tpduLen(e.pdu)), e.pdu
					if e.stat == 0 {
						e.stat = 1
					}
				}
			}
		}
		m.mu.Unlock()
		if line == "" {
			m.reply(w, "+CMS ERROR: 321")
			return true
		}
		m.reply(w, line, pdu, "OK")
	case strings.HasPrefix(u, "AT+CMGD="):
		idx, _ := strconv.Atoi(strings.SplitN(strings.TrimPrefix(u, "AT+CMGD="), ",", 2)[0])
		found := false
		if m.mem1 == "ME" {
			for i, e := range m.store {
				if e.index == idx {
					m.store = append(m.store[:i], m.store[i+1:]...)
					found = true
					break
				}
			}
		}
		m.mu.Unlock()
		if !found {
			m.reply(w, "+CMS ERROR: 321")
			return true
		}
		m.reply(w, "OK")
	default:
		m.mu.Unlock()
		return false
	}
	return true
}

func defaultAnswers() map[string][]string {
	return map[string][]string{
		"AT":                                 {"OK"},
		"ATI":                                {"Quectel", "RM520N-GL", "Revision: RM520NGLAAR01A08M4G", "OK"},
		"AT+CGMR":                            {"RM520NGLAAR01A08M4G", "OK"},
		"AT+CGMI":                            {"Quectel", "OK"},
		"AT+CGMM":                            {"RM520N-GL", "OK"},
		"AT+CESQ":                            {"+CESQ: 99,99,255,255,20,56,62,72,75", "OK"},
		"AT+CREG?":                           {"+CREG: 0,1", "OK"},
		"AT+CRSM=176,12258,0,0,10":           {`+CRSM: 144,0,"98680021436587092143"`, "OK"},
		"AT+CGSN":                            {"860000000000001", "OK"},
		"AT+CPIN?":                           {"+CPIN: READY", "OK"},
		"AT+CSQ":                             {"+CSQ: 24,99", "OK"},
		"AT+COPS?":                           {`+COPS: 0,0,"CHINA MOBILE",12`, "OK"},
		"AT+CEREG?":                          {"+CEREG: 0,1", "OK"},
		"AT+C5GREG?":                         {"+C5GREG: 0,1", "OK"},
		"AT+CFUN?":                           {"+CFUN: 1", "OK"},
		"AT+CIREG?":                          {"+CIREG: 0,1", "OK"},
		"AT+QSIMDET?":                        {"+QSIMDET: 0,0", "OK"},
		`AT+QURCCFG="URCPORT"`:               {`+QURCCFG: "urcport","usbat"`, "OK"},
		`AT+QCFG="USBNET"`:                   {`+QCFG: "usbnet",0`, "OK"},
		`AT+QENG="SERVINGCELL"`:              {`+QENG: "servingcell","NOCONN","NR5G-SA","TDD",460,00,2A1B3C4D5,123,6A0B,627264,78,12,-85,-11,15,1,-`, "OK"},
		"AT+QRSRP":                           {"+QRSRP: -85,-88,-91,-95,NR5G", "OK"},
		"AT+QRSRQ":                           {"+QRSRQ: -11,-12,-13,-14,NR5G", "OK"},
		"AT+QSINR":                           {"+QSINR: 15,14,12,9,NR5G", "OK"},
		`AT+QNWPREFCFG="LTE_BAND"`:           {`+QNWPREFCFG: "lte_band",1:3:5:8:34:38:39:40:41`, "OK"},
		`AT+QNWPREFCFG="NSA_NR5G_BAND"`:      {`+QNWPREFCFG: "nsa_nr5g_band",1:28:41:78:79`, "OK"},
		`AT+QNWPREFCFG="NR5G_BAND"`:          {`+QNWPREFCFG: "nr5g_band",1:28:41:78:79`, "OK"},
		`AT+QNWPREFCFG="UE_CAPABILITY_BAND"`: {`+QNWPREFCFG: "gw_band",1:8`, `+QNWPREFCFG: "lte_band",1:3:5:8:34:38:39:40:41`, `+QNWPREFCFG: "nsa_nr5g_band",1:28:41:78:79`, `+QNWPREFCFG: "nr5g_band",1:28:41:78:79`, "OK"},
		`AT+QNWPREFCFG="MODE_PREF"`:          {`+QNWPREFCFG: "mode_pref",AUTO`, "OK"},
		`AT+QNWPREFCFG="NR5G_DISABLE_MODE"`:  {`+QNWPREFCFG: "nr5g_disable_mode",0`, "OK"},
		"AT+QUIMSLOT?":                       {"+QUIMSLOT: 1", "OK"},
		`AT+QCFG="IMS"`:                      {`+QCFG: "ims",1,1`, "OK"},
		`AT+QMAP="AUTO_CONNECT"`:             {`+QMAP: "auto_connect",0,0`, "OK"},
		`AT+QMAP="MPDN_RULE"`:                {`+QMAP: "MPDN_rule",0,0,0,0,0`, `+QMAP: "MPDN_rule",1,0,0,0,0`, `+QMAP: "MPDN_rule",2,0,0,0,0`, `+QMAP: "MPDN_rule",3,0,0,0,0`, "OK"},
		"AT+CGDCONT?":                        {`+CGDCONT: 1,"IPV4V6","cmnet","0.0.0.0",0,0`, `+CGDCONT: 2,"IPV4V6","ims","0.0.0.0",0,0`, "OK"},
		"AT+QTEMP":                           {`+QTEMP:"modem-lte-sub6-pa1","41"`, `+QTEMP:"cpuss-0-usr","45"`, "OK"},
		"AT+CME":                             {"+CME ERROR: 10"},
	}
}

// Set replaces (or adds) the answer for a command. Keys are upper-cased.
func (m *Modem) Set(cmd string, lines ...string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.answers[strings.ToUpper(cmd)] = lines
}

// Inject sends an unsolicited line, as a real module does for +CMTI, RING...
func (m *Modem) Inject(line string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.w != nil {
		io.WriteString(m.w, "\r\n"+line+"\r\n")
	}
}

// Serve reads commands from rw and answers them until rw fails.
func (m *Modem) Serve(rw io.ReadWriter) error {
	m.mu.Lock()
	m.w = rw
	m.mu.Unlock()
	defer func() {
		m.mu.Lock()
		m.w = nil
		m.mu.Unlock()
	}()

	var line []byte
	buf := make([]byte, 1024)
	for {
		n, err := rw.Read(buf)
		for _, b := range buf[:n] {
			m.mu.Lock()
			sms := m.inSMSText
			echo := m.echo
			m.mu.Unlock()
			if sms {
				switch b {
				case 0x1A: // Ctrl-Z: send
					m.finishSMS(rw, true, string(line))
					line = line[:0]
				case 0x1B: // ESC: cancel
					m.finishSMS(rw, false, "")
					line = line[:0]
				default:
					line = append(line, b)
				}
				if echo && b != 0x1A && b != 0x1B {
					rw.Write([]byte{b})
				}
				continue
			}
			if echo {
				rw.Write([]byte{b})
			}
			switch b {
			case '\r':
				m.handle(rw, strings.TrimSpace(string(line)))
				line = line[:0]
			case '\n':
			default:
				line = append(line, b)
			}
		}
		if err != nil {
			return err
		}
	}
}

func (m *Modem) reply(w io.Writer, lines ...string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, l := range lines {
		io.WriteString(w, "\r\n"+l+"\r\n")
	}
}

func (m *Modem) finishSMS(w io.Writer, send bool, text string) {
	m.mu.Lock()
	m.inSMSText = false
	m.smsRef++
	ref := m.smsRef
	if send && text != "" {
		m.sent = append(m.sent, text)
	}
	m.mu.Unlock()
	if send && text != "" {
		m.reply(w, "+CMGS: "+itoa(ref), "OK")
		return
	}
	m.reply(w, "OK")
}

func (m *Modem) handle(w io.Writer, cmd string) {
	if cmd == "" {
		return
	}
	u := strings.ToUpper(cmd)
	m.mu.Lock()
	down := time.Now().Before(m.downUntil)
	m.log = append(m.log, u)
	if len(m.log) > 2000 {
		m.log = m.log[1000:]
	}
	m.mu.Unlock()
	if down {
		return // "rebooting": no answer
	}
	if u == "AT+CFUN=1,1" || u == "AT+CFUN=15" {
		m.reply(w, "OK")
		m.mu.Lock()
		fn, quiet := m.onReboot, m.quiet
		if quiet <= 0 {
			quiet = 5 * time.Second
		}
		if fn == nil {
			m.downUntil = time.Now().Add(quiet)
		}
		m.mu.Unlock()
		if fn != nil {
			fn()
			return
		}
		go func() {
			time.Sleep(quiet)
			m.Boot()
			m.Inject("RDY")
		}()
		return
	}
	if m.radioCommand(w, u) {
		return
	}
	if m.callCommand(w, u, cmd) {
		return
	}
	if m.audioCommand(w, u, cmd) {
		return
	}
	if m.smsCommand(w, u) {
		return
	}
	if m.dataCommand(w, u, cmd) {
		return
	}
	if m.settingCommand(w, u) {
		return
	}
	switch {
	case u == "ATE0" || u == "ATE1":
		m.mu.Lock()
		m.echo = u == "ATE1"
		m.mu.Unlock()
		m.reply(w, "OK")
		return
	case strings.HasPrefix(u, "AT+CMGS=") || strings.HasPrefix(u, "AT+CMGW="):
		m.mu.Lock()
		m.inSMSText = true
		m.mu.Unlock()
		m.mu.Lock()
		io.WriteString(w, "\r\n> ")
		m.mu.Unlock()
		return
	case u == "AT+TESTSLOW":
		time.Sleep(1500 * time.Millisecond)
		m.reply(w, "OK")
		return
	case u == "AT+TESTURC":
		m.reply(w, "OK")
		m.Inject(`+CMTI: "ME",3`)
		return
	case u == "AT+TESTURCMID":
		// A URC that arrives in the middle of a response.
		m.reply(w, "+CSQ: 20,99")
		m.Inject("RING")
		m.reply(w, "OK")
		return
	}
	m.mu.Lock()
	lines, ok := m.answers[u]
	m.mu.Unlock()
	if !ok {
		m.reply(w, "ERROR")
		return
	}
	m.reply(w, lines...)
}

func itoa(n int) string {
	if n == 0 {
		return "0"
	}
	var b []byte
	for n > 0 {
		b = append([]byte{byte('0' + n%10)}, b...)
		n /= 10
	}
	return string(b)
}

// settingWrites maps a write command to the query whose answer it changes,
// so the fake remembers settings: AT+QCFG="usbnet",1 changes what
// AT+QCFG="usbnet" answers.
var settingWrite = regexp.MustCompile(`^(AT\+(?:QCFG|QNWPREFCFG|QMAP)="([A-Z0-9_]+)"),(.+)$`)

func (m *Modem) settingCommand(w io.Writer, u string) bool {
	if strings.HasPrefix(u, "AT+QUIMSLOT=") && u != "AT+QUIMSLOT=?" {
		slot := strings.TrimPrefix(u, "AT+QUIMSLOT=")
		if slot != "1" && slot != "2" {
			m.reply(w, "ERROR")
			return true
		}
		m.Set("AT+QUIMSLOT?", "+QUIMSLOT: "+slot, "OK")
		m.reply(w, "OK")
		return true
	}
	if v, ok := strings.CutPrefix(u, "AT+QSIMDET="); ok && v != "?" {
		m.Set("AT+QSIMDET?", "+QSIMDET: "+v, "OK")
		m.reply(w, "OK")
		return true
	}
	g := settingWrite.FindStringSubmatch(u)
	if g == nil {
		return false
	}
	query, key, value := g[1], strings.ToLower(g[2]), g[3]
	prefix := query[2:strings.Index(query, "=")] // "+QCFG"
	if key == "ims" {
		// The second number is the registration state, which changes only
		// at the next boot.
		m.mu.Lock()
		reg := 0
		if m.imsReg {
			reg = 1
		}
		m.mu.Unlock()
		value += "," + strconv.Itoa(reg)
	}
	if key == "mpdn_rule" {
		// one line per rule: replace the line of this rule only
		rule := strings.SplitN(value, ",", 2)[0]
		m.mu.Lock()
		lines := append([]string(nil), m.answers[query]...)
		found := false
		for i, l := range lines {
			if strings.HasPrefix(strings.ToLower(l), `+qmap: "mpdn_rule",`+rule+",") {
				lines[i], found = `+QMAP: "MPDN_rule",`+value, true
			}
		}
		if !found {
			lines = append([]string{`+QMAP: "MPDN_rule",` + value}, lines...)
		}
		m.answers[query] = lines
		m.mu.Unlock()
		m.reply(w, "OK")
		return true
	}
	if key == "auto_connect" {
		// AT+QMAP="auto_connect",<rule>,<on>
		value = strings.SplitN(value, ",", 2)[len(strings.SplitN(value, ",", 2))-1]
		value = "0," + value
	}
	m.Set(query, fmt.Sprintf(`%s: "%s",%s`, prefix, key, value), "OK")
	m.reply(w, "OK")
	return true
}

// SetRadioOff turns the radio off as if something other than Modemist did
// it (AT+CFUN=4 from another program).
func (m *Modem) SetRadioOff() {
	m.mu.Lock()
	m.radioOff, m.cfunOff = true, 4
	m.mu.Unlock()
}

// radioCommand handles AT+CFUN=0/1/4 and, while the radio is off, the
// registration and signal queries.
func (m *Modem) radioCommand(w io.Writer, u string) bool {
	m.mu.Lock()
	off, mode := m.radioOff, m.cfunOff
	m.mu.Unlock()
	switch u {
	case "AT+CFUN=0", "AT+CFUN=4":
		m.mu.Lock()
		m.radioOff, m.cfunOff = true, int(u[len(u)-1]-'0')
		m.mu.Unlock()
		m.reply(w, "OK")
		return true
	case "AT+CFUN=1":
		m.mu.Lock()
		m.radioOff = false
		m.mu.Unlock()
		m.reply(w, "OK")
		return true
	}
	if !off {
		return false
	}
	switch u {
	case "AT+CFUN?":
		m.reply(w, fmt.Sprintf("+CFUN: %d", mode), "OK")
	case "AT+CEREG?", "AT+C5GREG?", "AT+CREG?":
		m.reply(w, "+"+strings.TrimSuffix(strings.TrimPrefix(u, "AT+"), "?")+": 0,0", "OK")
	case "AT+COPS?":
		m.reply(w, "+COPS: 0", "OK")
	case "AT+CSQ":
		m.reply(w, "+CSQ: 99,99", "OK")
	default:
		return false
	}
	return true
}

// ------------------------------------------------------------------ calls

// IncomingCall makes a call ring: RING and +CLIP now and every ring
// interval (SetRingEvery, default 3 s) until it is answered or ended.
func (m *Modem) IncomingCall(number string) {
	m.mu.Lock()
	idx := m.nextCallIndexLocked()
	m.calls = append(m.calls, fakeCall{index: idx, incoming: true, state: 4, number: number})
	every := m.ringEvery
	if every <= 0 {
		every = 3 * time.Second
	}
	m.mu.Unlock()
	go func() {
		for {
			m.mu.Lock()
			ringing := false
			for _, c := range m.calls {
				ringing = ringing || (c.index == idx && c.state == 4)
			}
			m.mu.Unlock()
			if !ringing {
				return
			}
			m.Inject("RING")
			m.Inject(`+CLIP: "` + number + `",129,"",0,"",0`)
			time.Sleep(every)
		}
	}()
}

// SetRingEvery sets how often an incoming call rings.
func (m *Modem) SetRingEvery(d time.Duration) {
	m.mu.Lock()
	m.ringEvery = d
	m.mu.Unlock()
}

// SetAutoAnswer makes the far end answer outgoing calls after d (0 = it
// never does; the call stays alerting).
func (m *Modem) SetAutoAnswer(d time.Duration) {
	m.mu.Lock()
	m.autoAnswer = d
	m.mu.Unlock()
}

// SetDialResult makes the next ATD answer this final result (BUSY, ERROR, …)
// instead of OK.
func (m *Modem) SetDialResult(final string) {
	m.mu.Lock()
	m.dialResult = final
	m.mu.Unlock()
}

// RemoteHangup: the far end hangs up (or an incoming caller gives up).
func (m *Modem) RemoteHangup() { m.endCalls("NO CARRIER") }

// RemoteBusy: the called number is busy.
func (m *Modem) RemoteBusy() { m.endCalls("BUSY") }

func (m *Modem) endCalls(urc string) {
	m.mu.Lock()
	had := len(m.calls) > 0
	m.calls = nil
	m.mu.Unlock()
	if had {
		m.Inject(urc)
	}
}

func (m *Modem) nextCallIndexLocked() int {
	idx := 1
	for _, c := range m.calls {
		if c.index >= idx {
			idx = c.index + 1
		}
	}
	return idx
}

func (m *Modem) setCallState(idx, from, to int) {
	m.mu.Lock()
	defer m.mu.Unlock()
	for i := range m.calls {
		if m.calls[i].index == idx && m.calls[i].state == from {
			m.calls[i].state = to
		}
	}
}

// callCommand answers ATD / ATA / ATH / AT+CHUP / AT+CLCC / AT+CLIP / AT+VTS.
func (m *Modem) callCommand(w io.Writer, u, raw string) bool {
	switch {
	case strings.HasPrefix(u, "ATD") && strings.HasSuffix(u, ";"):
		number := strings.TrimSuffix(strings.TrimSpace(raw[3:]), ";")
		m.mu.Lock()
		if final := m.dialResult; final != "" {
			m.dialResult = ""
			m.mu.Unlock()
			m.reply(w, final)
			return true
		}
		idx := m.nextCallIndexLocked()
		m.calls = append(m.calls, fakeCall{index: idx, state: 2, number: number})
		answer := m.autoAnswer
		m.mu.Unlock()
		m.reply(w, "OK")
		time.AfterFunc(100*time.Millisecond, func() { m.setCallState(idx, 2, 3) })
		if answer > 0 {
			time.AfterFunc(answer, func() { m.setCallState(idx, 3, 0) })
		}
	case u == "ATA":
		m.mu.Lock()
		found := false
		for i := range m.calls {
			if m.calls[i].incoming && m.calls[i].state == 4 {
				m.calls[i].state, found = 0, true
				break
			}
		}
		m.mu.Unlock()
		if found {
			m.reply(w, "OK")
		} else {
			m.reply(w, "NO CARRIER")
		}
	case u == "ATH" || u == "AT+CHUP":
		m.mu.Lock()
		m.calls = nil
		m.mu.Unlock()
		m.reply(w, "OK")
	case u == "AT+CLCC":
		m.mu.Lock()
		var lines []string
		for _, c := range m.calls {
			dir := 0
			if c.incoming {
				dir = 1
			}
			lines = append(lines, fmt.Sprintf(`+CLCC: %d,%d,%d,0,0,"%s",129`, c.index, dir, c.state, c.number))
		}
		m.mu.Unlock()
		m.reply(w, append(lines, "OK")...)
	case u == "AT+CLIP=1" || u == "AT+CLIP=0":
		m.reply(w, "OK")
	case strings.HasPrefix(u, `AT+FAKERING="`) && strings.HasSuffix(u, `"`):
		// fake modules only: let an incoming call ring (development)
		m.reply(w, "OK")
		go m.IncomingCall(strings.Trim(u[len("AT+FAKERING="):], `"`))
	case strings.HasPrefix(u, "AT+VTS="):
		m.mu.Lock()
		active := false
		for _, c := range m.calls {
			active = active || c.state == 0
		}
		m.mu.Unlock()
		if active {
			m.reply(w, "OK")
		} else {
			m.reply(w, "ERROR")
		}
	default:
		return false
	}
	return true
}

// audioCommand answers Quectel's USB composition and AT+QPCMV.
func (m *Modem) audioCommand(w io.Writer, u, raw string) bool {
	switch {
	case u == `AT+QCFG="USBCFG"`:
		m.mu.Lock()
		v := m.usbcfg
		if v == "" {
			v = "0x2C7C,0x0800,1,1,1,1,1,1,0" // RM5xxQ: DIAG NMEA AT modem NET ADB, no UAC
		}
		m.mu.Unlock()
		m.reply(w, `+QCFG: "usbcfg",`+v, "OK")
	case strings.HasPrefix(u, `AT+QCFG="USBCFG",`):
		v := raw[len(`AT+QCFG="usbcfg",`):]
		if strings.Count(v, ",") != 8 {
			m.reply(w, "ERROR")
			return true
		}
		m.mu.Lock()
		m.usbcfg = v
		m.mu.Unlock()
		m.reply(w, "OK")
	case u == "AT+QPCMV=1,2" || u == "AT+QPCMV=0":
		m.mu.Lock()
		m.pcmv = strings.TrimPrefix(u, "AT+QPCMV=")
		m.mu.Unlock()
		m.reply(w, "OK")
	case u == "AT+QPCMV?":
		m.mu.Lock()
		v := m.pcmv
		m.mu.Unlock()
		if v == "" {
			v = "0"
		}
		m.reply(w, "+QPCMV: "+v, "OK")
	default:
		return false
	}
	return true
}

// USBConfig returns the USB composition as last written ("" = factory).
func (m *Modem) USBConfig() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.usbcfg
}
