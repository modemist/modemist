// Package fakemodem is a scripted stand-in for a cellular module's AT port,
// used by tests and by cmd/fakemodem to develop without hardware.
//
// The default answers imitate a Quectel RM520N-GL. They are synthetic: the
// formats follow the vendor AT manual, the values are made up.
package fakemodem

import (
	"io"
	"strings"
	"sync"
	"time"
)

// Modem answers AT commands written to it.
type Modem struct {
	mu        sync.Mutex
	w         io.Writer
	echo      bool
	answers   map[string][]string
	inSMSText bool
	smsRef    int
}

// New returns a modem with echo on (the default of real modules).
func New() *Modem {
	return &Modem{echo: true, answers: defaultAnswers(), smsRef: 11}
}

func defaultAnswers() map[string][]string {
	return map[string][]string{
		"AT":                       {"OK"},
		"ATI":                      {"Quectel", "RM520N-GL", "Revision: RM520NGLAAR01A08M4G", "OK"},
		"AT+CGMR":                  {"RM520NGLAAR01A08M4G", "OK"},
		"AT+CGMI":                  {"Quectel", "OK"},
		"AT+CGMM":                  {"RM520N-GL", "OK"},
		"AT+CESQ":                  {"+CESQ: 99,99,255,255,20,56,62,72,75", "OK"},
		"AT+CREG?":                 {"+CREG: 0,1", "OK"},
		"AT+CRSM=176,12258,0,0,10": {`+CRSM: 144,0,"98680021436587092143"`, "OK"},
		"AT+CGSN":                  {"860000000000001", "OK"},
		"AT+CPIN?":                 {"+CPIN: READY", "OK"},
		"AT+CSQ":                   {"+CSQ: 24,99", "OK"},
		"AT+COPS?":                 {`+COPS: 0,0,"CHINA MOBILE",12`, "OK"},
		"AT+CEREG?":                {"+CEREG: 0,1", "OK"},
		"AT+C5GREG?":               {"+C5GREG: 0,1", "OK"},
		"AT+CFUN?":                 {"+CFUN: 1", "OK"},
		"AT+CMGF=0":                {"OK"},
		"AT+CMGF=1":                {"OK"},
		`AT+QCFG="USBNET"`:         {`+QCFG: "usbnet",0`, "OK"},
		`AT+QENG="SERVINGCELL"`:    {`+QENG: "servingcell","NOCONN","NR5G-SA","TDD",460,00,2A1B3C4D5,123,6A0B,627264,78,12,-85,-11,15,1,-`, "OK"},
		"AT+QRSRP":                 {"+QRSRP: -85,-88,-91,-95,NR5G", "OK"},
		"AT+QTEMP":                 {`+QTEMP:"modem-lte-sub6-pa1","41"`, `+QTEMP:"cpuss-0-usr","45"`, "OK"},
		"AT+CME":                   {"+CME ERROR: 10"},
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
