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
