package at

import (
	"reflect"
	"testing"
)

func frame(chunks ...string) []Event {
	var f Framer
	var out []Event
	for _, c := range chunks {
		f.Feed([]byte(c), func(e Event) { out = append(out, e) })
	}
	return out
}

func lines(ls ...string) []Event {
	var out []Event
	for _, l := range ls {
		out = append(out, Event{Line: l})
	}
	return out
}

func TestFramerEchoAndCRLF(t *testing.T) {
	got := frame("AT+CSQ\r", "\r\n+CSQ: 2", "4,99\r\n\r\nOK\r\n")
	if want := lines("AT+CSQ", "+CSQ: 24,99", "OK"); !reflect.DeepEqual(got, want) {
		t.Fatalf("%+v", got)
	}
}

func TestFramerBareLFAndCR(t *testing.T) {
	got := frame("a\nb\rc\r\n")
	if want := lines("a", "b", "c"); !reflect.DeepEqual(got, want) {
		t.Fatalf("%+v", got)
	}
}

func TestFramerPrompt(t *testing.T) {
	got := frame("AT+CMGS=\"1\"\r\r\n> ")
	want := []Event{{Line: `AT+CMGS="1"`}, {Prompt: true}}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("%+v", got)
	}
}

func TestFramerUTF8(t *testing.T) {
	got := frame("+CMGR: \"REC READ\",\"10086\"\r\n你好\r\nOK\r\n")
	if want := lines(`+CMGR: "REC READ","10086"`, "你好", "OK"); !reflect.DeepEqual(got, want) {
		t.Fatalf("%+v", got)
	}
}

func TestResponsePrefix(t *testing.T) {
	cases := map[string]string{
		"AT+CREG?":              "+CREG:",
		`AT+QENG="servingcell"`: "+QENG:",
		"at+csq":                "+CSQ:",
		"ATI":                   "",
		"AT^SYSCFGEX?":          "^SYSCFGEX:",
		"AT":                    "",
	}
	for in, want := range cases {
		if got := responsePrefix(in); got != want {
			t.Errorf("responsePrefix(%q) = %q, want %q", in, got, want)
		}
	}
}
