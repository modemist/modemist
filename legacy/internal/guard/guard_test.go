package guard

import "testing"

func TestCheck(t *testing.T) {
	cases := []struct {
		cmd  string
		want Level
	}{
		{"AT", None},
		{"AT+CSQ", None},
		{`AT+QCFG="usbnet"`, None}, // query only
		{`AT+QCFG="usbnet",1`, Warn},
		{`AT+QCFG="usbnet",3`, Warn},
		{`AT+QCFG="usbcfg"`, None},
		{`at+qcfg="usbcfg",0x2C7C,0x0801,1,1,1,1,1,0,0`, Danger},
		{`AT+QCFG = "USBMODE" , host`, Danger},
		{"AT+GTUSBMODE=18", Warn},
		{"AT+GTUSBMODE=28", Danger},
		{"AT+GTUSBMODE=24", Danger},
		{"AT+GTUSBMODE?", None},
		{`AT+EGMR=1,7,"861234567890123"`, Block},
		{"AT+SPENGMD=0,1,0", Danger},
		{`AT+QNWLOCK="common/5g",702,633984,30,78`, Warn},
		{"AT+QUIMSLOT=2", Warn},
		{"AT+QUIMSLOT?", None},
	}
	for _, c := range cases {
		if got := Check(c.cmd); got.Level != c.want {
			t.Errorf("Check(%q) = %v (%s), want %v", c.cmd, got.Level, got.Reason, c.want)
		}
	}
}
