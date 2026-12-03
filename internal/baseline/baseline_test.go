package baseline

import "testing"

func f(v float64) *float64 { return &v }

func eqF(a, b *float64) bool {
	if a == nil || b == nil {
		return a == b
	}
	return *a == *b
}

func TestCSQ(t *testing.T) {
	c, err := ParseCSQ([]string{"+CSQ: 24,99"})
	if err != nil || c.RSSIdBm == nil || *c.RSSIdBm != -65 || c.BER != nil {
		t.Fatalf("%+v %v", c, err)
	}
	c, _ = ParseCSQ([]string{"+CSQ: 99,99"})
	if c.RSSIdBm != nil {
		t.Fatalf("unknown rssi should be nil: %+v", c)
	}
	if _, err := ParseCSQ([]string{"garbage"}); err == nil {
		t.Fatal("want error")
	}
}

func TestCESQ(t *testing.T) {
	c, err := ParseCESQ([]string{"+CESQ: 99,99,255,255,20,56,62,72,75"})
	if err != nil {
		t.Fatal(err)
	}
	if !eqF(c.RSRQdB, f(-10)) || !eqF(c.RSRPdBm, f(-85)) || !eqF(c.SSRSRQdB, f(-12)) ||
		!eqF(c.SSRSRPdBm, f(-85)) || !eqF(c.SSSINRdB, f(14.5)) {
		t.Fatalf("%+v", c)
	}
	// LTE only, old format without NR fields, NR unknown.
	c, _ = ParseCESQ([]string{"+CESQ: 99,99,255,255,255,255"})
	if c.RSRPdBm != nil || c.SSRSRPdBm != nil {
		t.Fatalf("%+v", c)
	}
}

func TestCOPS(t *testing.T) {
	o, err := ParseCOPS([]string{`+COPS: 0,0,"CHINA MOBILE",12`})
	if err != nil || o.Name != "CHINA MOBILE" || o.AcT == nil || *o.AcT != 12 || o.AcTName != "5G SA" {
		t.Fatalf("%+v %v", o, err)
	}
	o, _ = ParseCOPS([]string{"+COPS: 0"}) // not registered
	if o.Name != "" || o.AcT != nil {
		t.Fatalf("%+v", o)
	}
	o, _ = ParseCOPS([]string{`+COPS: 0,2,"46001",7`})
	if o.Name != "46001" || o.Format != 2 || o.AcTName != "LTE" {
		t.Fatalf("%+v", o)
	}
}

func TestReg(t *testing.T) {
	r, err := ParseReg([]string{`+CEREG: 2,1,"6A0B","2A1B3C4",7`}, "+CEREG:")
	if err != nil || r.Stat != 1 || !r.IsRegistered() {
		t.Fatalf("%+v %v", r, err)
	}
	r, _ = ParseReg([]string{"+C5GREG: 0,2"}, "+C5GREG:")
	if r.Stat != 2 || r.IsRegistered() || r.Name != "searching" {
		t.Fatalf("%+v", r)
	}
	if _, err := ParseReg([]string{"+CEREG: 0,1"}, "+C5GREG:"); err == nil {
		t.Fatal("wrong prefix should fail")
	}
}

func TestSIMState(t *testing.T) {
	if s := SIMState([]string{"+CPIN: READY"}, "OK"); s != "READY" {
		t.Fatal(s)
	}
	if s := SIMState(nil, "+CME ERROR: 10"); s != "NOT INSERTED" {
		t.Fatal(s)
	}
	if s := SIMState(nil, "+CME ERROR: SIM not inserted"); s != "NOT INSERTED" {
		t.Fatal(s)
	}
}

func TestIdentity(t *testing.T) {
	if v := ParseIMEI([]string{"860000000000001"}); v != "860000000000001" {
		t.Fatal(v)
	}
	if v := ParseIMEI([]string{`+CGSN: "860000000000001"`}); v != "860000000000001" {
		t.Fatal(v)
	}
	if v := Text([]string{"+CGMR: RM520NGLAAR01A08M4G"}, "+CGMR:"); v != "RM520NGLAAR01A08M4G" {
		t.Fatal(v)
	}
	if v := Text([]string{"Quectel"}, "+CGMI:"); v != "Quectel" {
		t.Fatal(v)
	}
	if n, err := ParseCFUN([]string{"+CFUN: 1,0"}); err != nil || n != 1 {
		t.Fatal(n, err)
	}
}

func TestICCID(t *testing.T) {
	// ICCID 89860012345678901234 is stored nibble-swapped.
	got := ParseICCID([]string{`+CRSM: 144,0,"98680021436587092143"`})
	if got != "89860012345678901234" {
		t.Fatal(got)
	}
	// 19-digit ICCID padded with F.
	got = ParseICCID([]string{`+CRSM: 144,0,"986800214365870921F3"`})
	if got != "8986001234567890123" {
		t.Fatal(got)
	}
	if got := ParseICCID([]string{`+CRSM: 106,130,""`}); got != "" {
		t.Fatal(got)
	}
}

func TestSMSLines(t *testing.T) {
	st, err := ParseCPMS([]string{`+CPMS: "ME",3,180,"ME",3,180,"ME",3,180`})
	if err != nil || st.Name != "ME" || st.Used != 3 || st.Total != 180 {
		t.Fatalf("%+v %v", st, err)
	}
	if mode, mt, err := ParseCNMI([]string{"+CNMI: 2,1,0,0,0"}); err != nil || mode != 2 || mt != 1 {
		t.Fatal(mode, mt, err)
	}
	if mem, idx, ok := ParseCMTI(`+CMTI: "SM",12`); !ok || mem != "SM" || idx != 12 {
		t.Fatal(mem, idx, ok)
	}
	got := ParseCMGL([]string{
		"+CMGL: 0,1,,24", "0891683108200005F0040D91688118325476F80000622021",
		"+CMGL: 3,0,,30", "not hex",
		"+CMGL: 4,3,\"x\",20", "00",
	})
	if len(got) != 2 || got[0].Index != 0 || got[0].Stat != 1 || got[1].Index != 4 || got[1].Stat != 3 {
		t.Fatalf("%+v", got)
	}
}

func TestCMGR(t *testing.T) {
	st, pdu, ok := ParseCMGR([]string{"+CMGR: 0,,24", "0891683108200005F0"})
	if !ok || st != 0 || pdu != "0891683108200005F0" {
		t.Fatal(st, pdu, ok)
	}
	if _, _, ok := ParseCMGR([]string{"+CMGR: 0,,24"}); ok {
		t.Fatal("no PDU line")
	}
}

func TestCIREG(t *testing.T) {
	for _, c := range []struct {
		lines           []string
		reg, voice, sms bool
		err             bool
	}{
		{lines: []string{"+CIREG: 0,1"}, reg: true},
		{lines: []string{"+CIREG: 0,0"}},
		{lines: []string{"+ CIREG: 0,1,5"}, reg: true, voice: true, sms: true}, // FM650 manual
		{lines: []string{"+CIREG: 2,1,4"}, reg: true, sms: true},
		{lines: []string{"OK"}, err: true},
	} {
		got, err := ParseCIREG(c.lines)
		if (err != nil) != c.err || got.Registered != c.reg || got.Voice != c.voice || got.SMS != c.sms {
			t.Errorf("%q: got %+v, %v", c.lines, got, err)
		}
	}
}

func TestPDPContexts(t *testing.T) {
	ctx := ParseCGDCONT([]string{
		`+CGDCONT: 1,"IPV4V6","cmnet","0.0.0.0,0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0",0,0,0,0`,
		`+CGDCONT: 2,"IPV4V6","ims","0.0.0.0",0,0`,
		`+CGDCONT: 3,"IPV4V6","SOS","0.0.0.0",0,0,0,0,1`,
	})
	if len(ctx) != 3 || ctx[0].APN != "cmnet" || ctx[0].IMS || !ctx[1].IMS || !ctx[2].IMS || ctx[0].Type != "IPV4V6" {
		t.Fatalf("%+v", ctx)
	}
	act := ParseCGACT([]string{"+CGACT: 1,1", "+CGACT: 2,1", "+CGACT: 3,0"})
	if !act[1] || !act[2] || act[3] {
		t.Fatalf("%v", act)
	}
	rdp := ParseCGCONTRDP([]string{
		`+CGCONTRDP: 1,5,"cmnet","10.12.34.56.255.255.255.0","10.12.34.1","211.136.17.107","211.136.20.203"`,
		`+CGCONTRDP: 1,5,"cmnet","36.4.1.2.0.0.0.0.0.0.0.0.0.0.0.1.255.255.255.255.255.255.255.255.0.0.0.0.0.0.0.0","","36.9.0.0.0.0.0.0.0.0.0.0.0.0.0.1",""`,
		`+CGCONTRDP: 2,6,"ims","2409:8000::1 ffff::","","",""`,
	})
	c1 := rdp[1]
	if c1.APN != "cmnet" || len(c1.Addrs) != 2 || c1.Addrs[0] != "10.12.34.56" || c1.Addrs[1] != "2404:102::1" ||
		len(c1.DNS) != 3 || c1.DNS[0] != "211.136.17.107" {
		t.Fatalf("%+v", c1)
	}
	if rdp[2].Addrs[0] != "2409:8000::1" {
		t.Fatalf("%+v", rdp[2])
	}
}

func TestCGAUTH(t *testing.T) {
	got := ParseCGAUTH([]string{`+CGAUTH: 1,1,"user","pw"`, `+CGAUTH: 3,0,""`, "+CGAUTH: x,1", "OK"})
	if len(got) != 2 || got[1].Protocol != 1 || got[1].Username != "user" || got[1].Password != "pw" || got[3].Protocol != 0 {
		t.Fatalf("%+v", got)
	}
	if n, ok := AuthNumber("pap_chap"); !ok || n != 3 || AuthNames[2] != "chap" {
		t.Fatal("names")
	}
}

func TestCLCC(t *testing.T) {
	calls, err := ParseCLCC([]string{`+CLCC: 1,1,4,0,0,"13800000000",129`, `+CLCC: 2,0,0,1,0`, "OK"})
	if err != nil || len(calls) != 2 || !calls[0].Incoming || calls[0].State != 4 || calls[0].Number != "13800000000" ||
		!calls[0].Voice() || calls[1].Voice() {
		t.Fatalf("%+v %v", calls, err)
	}
	for _, bad := range [][]string{{`+CLCC: 1,1`}, {`+CLCC: 1,1,9,0,0`}, {`+CLCC: 1,0,0,0,0`, `+CLCC: 1,0,2,0,0`}, {`+CLCC: x,0,0,0,0`}} {
		if _, err := ParseCLCC(bad); err == nil {
			t.Errorf("accepted %q", bad)
		}
	}
	if n, ok := ParseCLIP(`+CLIP: "+8613800000000",145,"",0,"",0`); !ok || n != "+8613800000000" {
		t.Fatal(n, ok)
	}
	if n, ok := ParseCLIP(`+CLIP: "evil;AT",129`); !ok || n != "" {
		t.Fatal("unsafe number kept", n)
	}
}
