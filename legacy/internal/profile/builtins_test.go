package profile

import (
	"context"
	"fmt"
	"testing"
)

func TestFibocomBands(t *testing.T) {
	for code, want := range map[int]string{103: "B3", 141: "B41", 501: "n1", 5041: "n41", 5078: "n78", 50258: "n258"} {
		if got, ok := FibocomBandName(code); !ok || got != want {
			t.Errorf("%d: got %s", code, got)
		}
		if back, ok := FibocomBandCode(want); !ok || back != code {
			t.Errorf("%s: got %d", want, back)
		}
	}
	if v, err := builtinConv["fibocom_band"]("5078"); err != nil || v != int64(78) {
		t.Fatal(v, err)
	}
	if _, ok := FibocomBandCode("x9"); ok {
		t.Fatal("accepted x9")
	}
}

func TestBareDataLineRule(t *testing.T) {
	p, err := Decode([]byte(`schema: 1
id: t
features:
  cell:
    query:
      - cmd: AT+GTCCINFO?
        lines:
          - {when: {0: "1", 1: "4"}, fields: [_, _, mcc:str, mnc:str, tac:hex, cell_id:hex, arfcn:hex, pci:hex, band:fibocom_band], set: {rat: LTE}}
`), "t.yaml")
	if err != nil {
		t.Fatal(err)
	}
	reg, err := NewRegistry([]*Profile{p})
	if err != nil {
		t.Fatal(err)
	}
	res, _ := reg.Get("t").Query(context.Background(), Canned{"AT+GTCCINFO?": "+GTCCINFO:\nLTE service cell:\n1,4,460,01,4F50,52BF337,672,1E4,103,100,44,63,63,24\nOK"}, "cell")
	if len(res.Records) != 1 || res.Records[0]["band"] != int64(3) || res.Records[0]["arfcn"] != int64(1650) || res.Records[0]["pci"] != int64(484) {
		t.Fatalf("%+v", res)
	}
}

func TestLTEBitmask(t *testing.T) {
	if got := LTEBitmask([]int{1, 3, 5}); got != "0x15" {
		t.Fatal(got)
	}
	if got := LTEBitmask([]int{66}); got != "0x20000000000000000" {
		t.Fatal(got)
	}
	v, err := builtinConv["lte_bitmask"]("0x80800C5")
	if err != nil || fmt.Sprint(v) != "[1 3 7 8 20 28]" {
		t.Fatal(v, err)
	}
}

func TestParseBandList(t *testing.T) {
	for in, want := range map[string]string{
		"1:3:5":      "[1 3 5]",
		"(1,3,5)":    "[1 3 5]",
		"(38-41,78)": "[38 39 40 41 78]",
		"()":         "[]",
		" 1 : 3 ":    "[1 3]",
	} {
		got, ok := parseBandList(in)
		if !ok || fmt.Sprint(got) != want && !(want == "[]" && got == nil) {
			t.Errorf("%q: %v %v, want %s", in, got, ok, want)
		}
	}
	for _, in := range []string{"1;AT", "5-3", "1-9999", "B3"} {
		if _, ok := parseBandList(in); ok {
			t.Errorf("%q accepted", in)
		}
	}
}

func TestFixedRecords(t *testing.T) {
	p, err := Decode([]byte(`schema: 1
id: t
features:
  bands:
    query:
      - records:
          - {kind: supported, rat: lte, bands: [1, 3]}
`), "t.yaml")
	if err != nil {
		t.Fatal(err)
	}
	reg, err := NewRegistry([]*Profile{p})
	if err != nil {
		t.Fatal(err)
	}
	res, _ := reg.Get("t").Query(context.Background(), Canned{}, "bands")
	if len(res.Records) != 1 || fmt.Sprint(res.Records[0]["bands"]) != "[1 3]" || len(res.Errors) != 0 {
		t.Fatalf("%+v", res)
	}
	if _, ok := res.Records[0]["bands"].([]int64); !ok {
		t.Fatalf("bands is %T", res.Records[0]["bands"])
	}
	res.Records[0]["kind"] = "changed" // callers get a copy
	if again, _ := reg.Get("t").Query(context.Background(), Canned{}, "bands"); again.Records[0]["kind"] != "supported" {
		t.Fatal("fixed records were changed by a caller")
	}
	for _, bad := range []string{
		"      - records: [{a: 1}]\n        cmd: \"\"\n        parser: fibocom_gtact\n",
		"      - cmd: AT+X\n        records: [{a: 1}]\n",
		"      - cmd: \"\"\n",
	} {
		p, err := Decode([]byte("schema: 1\nid: t\nfeatures:\n  f:\n    query:\n"+bad), "t.yaml")
		if err == nil {
			_, err = NewRegistry([]*Profile{p})
		}
		if err == nil {
			t.Errorf("accepted:\n%s", bad)
		}
	}
}

func TestVoiceSection(t *testing.T) {
	reg, err := Builtin()
	if err != nil {
		t.Fatal(err)
	}
	for id, audio := range map[string]string{"quectel-rm520n": "none", "quectel-rm500q": "uac_at", "dji-qdc507": "root_uac_route", "fibocom-fm150": "root_program"} {
		p := reg.Get(id)
		if p == nil || p.Voice == nil || p.Voice.Audio != audio {
			t.Errorf("%s: %+v", id, p)
		}
	}
	if v := reg.Get("dji-qdc507").Voice; v.Hangup != "ATH" || v.DTMF != `AT+VTS="{digit}"` {
		t.Errorf("qdc507 %+v", v)
	}
	for _, bad := range []string{
		"voice: {audio: speaker}",
		"voice: {audio: none, dtmf: AT+VTS=1}",
		"voice: {audio: none, hangup: CHUP}",
	} {
		p, err := Decode([]byte("schema: 1\nid: t\n"+bad+"\n"), "t.yaml")
		if err == nil {
			_, err = NewRegistry([]*Profile{p})
		}
		if err == nil {
			t.Errorf("accepted %q", bad)
		}
	}
}
