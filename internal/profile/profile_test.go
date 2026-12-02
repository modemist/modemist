package profile

import (
	"io/fs"
	"path"
	"strings"
	"testing"

	"github.com/modemist/modemist/profiles"
)

// TestBuiltinProfiles loads every profile and runs every *.test.yaml case.
func TestBuiltinProfiles(t *testing.T) {
	reg, err := Builtin()
	if err != nil {
		t.Fatalf("built-in profiles do not load:\n%v", err)
	}
	tested := map[string]bool{}
	err = fs.WalkDir(profiles.FS, ".", func(p string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() || !strings.HasSuffix(p, ".test.yaml") {
			return err
		}
		data, _ := fs.ReadFile(profiles.FS, p)
		id, results, err := reg.RunTestFile(data)
		if err != nil {
			t.Errorf("%s: %v", p, err)
			return nil
		}
		tested[id] = true
		for _, r := range results {
			t.Run(path.Base(p)+"/"+r.Name, func(t *testing.T) {
				for _, pr := range r.Problems {
					t.Error(pr)
				}
			})
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	for _, p := range reg.All() {
		if !p.Abstract && p.Kind == "module" && !tested[p.ID] {
			t.Errorf("profile %s (%s) has no .test.yaml", p.ID, p.File)
		}
	}
}

func TestMatch(t *testing.T) {
	reg, err := Builtin()
	if err != nil {
		t.Fatal(err)
	}
	if p := reg.Match(0x2c7c, 0x0801, "RM520N-GL"); p == nil || p.ID != "quectel-rm520n" {
		t.Fatalf("got %v", p)
	}
	if p := reg.Match(0, 0, "RM520N-GL"); p == nil || p.ID != "quectel-rm520n" {
		t.Fatalf("tty: got %v", p)
	}
	if p := reg.Match(0x2c7c, 0x0801, "EC25"); p != nil {
		t.Fatalf("wrong model matched %s", p.ID)
	}
	if p := reg.Match(0x1234, 0x5678, ""); p != nil {
		t.Fatalf("unknown device matched %s", p.ID)
	}
	if p, m := reg.LookupUSB(0x2c7c, 0x0801); p == nil || m == nil || *m.ATInterface != 2 {
		t.Fatalf("LookupUSB: %v %v", p, m)
	}
	if reg.Get("quectel-qualcomm") == nil || !reg.Get("quectel-qualcomm").Abstract {
		t.Fatal("abstract base missing")
	}
	// DJI QDC507: its own ID and, after AT+QCFG="usbcfg", Quectel's EC25 ID.
	// A real EC25 on that ID must not get the DJI profile.
	for _, id := range [][2]uint16{{0x2ca3, 0x4006}, {0x2c7c, 0x0125}} {
		if p := reg.Match(id[0], id[1], "QDC507"); p == nil || p.ID != "dji-qdc507" {
			t.Fatalf("QDC507 on %04x:%04x: got %v", id[0], id[1], p)
		}
	}
	if p := reg.Match(0x2c7c, 0x0125, "EC25"); p != nil {
		t.Fatalf("EC25 on the shared ID matched %s", p.ID)
	}
	if _, m := reg.LookupUSB(0x2c7c, 0x0125); m == nil || m.Shared == "" || *m.ATInterface != 2 {
		t.Fatalf("2c7c:0125 should be a shared ID with AT on 2: %+v", m)
	}
}

func TestValidationCatchesMistakes(t *testing.T) {
	bad := []string{
		"schema: 1\nid: x\nfeatures: {a: {query: [{cmd: AT, lines: [{prefix: '+A:', fields: [v=nope]}]}]}}",
		"schema: 1\nid: x\nfeatures: {a: {set: {default: 'AT+X={v}'}}}",
		"schema: 1\nid: x\nfeaturez: {}",
		"schema: 2\nid: x",
		"schema: 1\nid: x\nmatch: {usb: [2c7c-0801]}",
		"schema: 1\nid: x\nfeatures: {a: {set: {default: 'rm -rf /'}}}",
		"schema: 1\nid: x\nfeatures: {a: {query: [{cmd: AT, lines: [{prefix: '+A:', fields: ['v:int*x']}]}]}}",
		// wizard: fix must be a set variant, ok fields must exist, params must fit
		"schema: 1\nid: x\nfeatures: {a: {set: {on: 'AT+A=1'}, wizard: {fix: off}}}",
		"schema: 1\nid: x\nfeatures: {a: {query: [{cmd: AT+A?, lines: [{prefix: '+A:', fields: [v:int]}]}], set: {on: 'AT+A=1'}, wizard: {ok: {w: 1}, fix: on}}}",
		"schema: 1\nid: x\nfeatures: {a: {set: {on: 'AT+A={v}'}, params: {v: {type: int, values: [1]}}, wizard: {fix: on, params: {v: 2}}}}",
		"schema: 1\nid: x\nfeatures: {a: {set: {on: 'AT+A=1'}, wizard: {ok: {v: 1}, fix: on}}}",
	}
	for _, src := range bad {
		p, err := Decode([]byte(src), "t.yaml")
		if err == nil {
			_, err = NewRegistry([]*Profile{p})
		}
		if err == nil {
			t.Errorf("accepted:\n%s", src)
		}
	}
}

func TestUserOverride(t *testing.T) {
	if _, err := Builtin(); err != nil {
		t.Fatal(err)
	}
	user, err := Decode([]byte(`schema: 1
id: quectel-rm520n
name: patched by user
extends: quectel-qualcomm
match: {usb: ["2c7c:0801"], model: "RM520N"}
usb_modes: [{value: 1, name: ECM, net: ecm, pid: "0801", at_interface: 2}]
`), "user.yaml")
	if err != nil {
		t.Fatal(err)
	}
	reg, err := NewRegistry(builtinRaw, []*Profile{user})
	if err != nil {
		t.Fatal(err)
	}
	p := reg.Get("quectel-rm520n")
	if p.Name != "patched by user" || p.Features["serving_cell"] == nil || p.Features["auto_dial"] != nil {
		t.Fatalf("%s %v", p.Name, p.FeatureNames())
	}
}
