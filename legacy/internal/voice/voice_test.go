package voice

import (
	"context"
	"errors"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/profile"
)

// script answers commands from a map and remembers what was sent; a write
// to the composition changes what the next read returns.
type script struct {
	mu      sync.Mutex
	answers map[string][]string // command -> lines, last one the final result
	sent    []string
}

func (s *script) Exec(_ context.Context, cmd string, _ time.Duration) (at.Response, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.sent = append(s.sent, cmd)
	if strings.HasPrefix(cmd, `AT+QCFG="usbcfg",`) {
		s.answers[`AT+QCFG="usbcfg"`] = []string{`+QCFG: "usbcfg",` + strings.TrimPrefix(cmd, `AT+QCFG="usbcfg",`), "OK"}
		return at.Response{Command: cmd, Final: "OK"}, nil
	}
	if cmd == "AT+QPCMV=1,2" {
		s.answers["AT+QPCMV?"] = []string{"+QPCMV: 1,2", "OK"}
		return at.Response{Command: cmd, Final: "OK"}, nil
	}
	a, ok := s.answers[cmd]
	if !ok {
		return at.Response{Command: cmd, Final: "ERROR"}, nil
	}
	return at.Response{Command: cmd, Lines: a[:len(a)-1], Final: a[len(a)-1]}, nil
}

func rm500q(t *testing.T) *profile.Voice {
	reg, err := profile.Builtin()
	if err != nil {
		t.Fatal(err)
	}
	return reg.Get("quectel-rm500q").Voice
}

func TestUACAT(t *testing.T) {
	ctx := context.Background()
	v := rm500q(t)
	m := &script{answers: map[string][]string{
		`AT+QCFG="usbcfg"`: {`+QCFG: "usbcfg",0x2C7C,0x0800,1,1,1,1,1,1,0`, "OK"},
		"AT+QPCMV?":        {"+QPCMV: 0", "OK"},
	}}
	st := StatusOf(ctx, m, v)
	if st.State != StateNeedsSetup || len(st.Steps) != 1 || !st.Steps[0].Risky || !st.Steps[0].Restart ||
		st.Steps[0].Commands[0] != `AT+QCFG="usbcfg",0x2C7C,0x0800,1,1,1,1,1,1,1` {
		t.Fatalf("%+v", st)
	}
	for _, c := range m.sent {
		if strings.Contains(c, "=1,2") || strings.HasPrefix(c, `AT+QCFG="usbcfg",`) {
			t.Fatalf("status changed something: %q", c)
		}
	}
	var ec *ErrConfirm
	if _, err := Setup(ctx, m, v, nil, false); !errors.As(err, &ec) {
		t.Fatalf("risky step without confirm: %v", err)
	}
	var es *ErrStep
	if _, err := Setup(ctx, m, v, []string{"nope"}, true); !errors.As(err, &es) {
		t.Fatalf("unknown step: %v", err)
	}
	restart, err := Setup(ctx, m, v, []string{"usb_audio"}, true)
	if err != nil || !restart {
		t.Fatal(restart, err)
	}
	// after the restart: the switch is on; Status still waits for QPCMV,
	// Prepare sends it.
	if st := StatusOf(ctx, m, v); st.State != StateError || !strings.Contains(st.Reason, "after every connect") {
		t.Fatalf("before prepare: %+v", st)
	}
	if st := Prepare(ctx, m, v); st.State != StateModuleReady || st.Template != "uac_at" {
		t.Fatalf("after prepare: %+v", st)
	}
	if _, err := Setup(ctx, m, v, nil, true); !errors.As(err, &es) {
		t.Fatalf("nothing left to set up: %v", err)
	}
}

func TestUACATOddAnswers(t *testing.T) {
	ctx := context.Background()
	v := rm500q(t)
	for _, ans := range [][]string{
		{"ERROR"},
		{`+QCFG: "usbcfg",0x2C7C,0x0800,1,1`, "OK"}, // fewer switches than field 7
		{`+QCFG: "usbcfg",0x2C7C,0x0800,1,1,1,1,1,1,2`, "OK"},
		{`+QCFG: "usbcfg"`, "OK"},
	} {
		m := &script{answers: map[string][]string{`AT+QCFG="usbcfg"`: ans}}
		if st := StatusOf(ctx, m, v); st.State != StateError {
			t.Errorf("%q: %+v", ans, st)
		}
	}
}

func TestTemplateChoice(t *testing.T) {
	ctx := context.Background()
	m := &script{answers: map[string][]string{}}
	if st := StatusOf(ctx, m, nil); st.State != StateNotDescribed {
		t.Fatal(st)
	}
	if st := StatusOf(ctx, m, &profile.Voice{Audio: "none", Reason: "data only"}); st.State != StateUnsupported || st.Reason != "data only" {
		t.Fatal(st)
	}
	if st := StatusOf(ctx, m, &profile.Voice{Audio: "root_program"}); st.State != StateNotBuilt {
		t.Fatal(st)
	}
	bad := &profile.Voice{Audio: "uac_at", Params: map[string]any{"usb_config": "AT+X", "usb_audio_field": 7, "colour": "red"}}
	if st := StatusOf(ctx, m, bad); st.State != StateError {
		t.Fatal(st)
	}
	if len(m.sent) != 0 {
		t.Fatalf("sent %q", m.sent)
	}
}

func TestBuiltinProfilesCheck(t *testing.T) {
	reg, err := profile.Builtin()
	if err != nil {
		t.Fatal(err)
	}
	for _, p := range reg.All() {
		if err := CheckProfile(p); err != nil {
			t.Error(err)
		}
	}
}
