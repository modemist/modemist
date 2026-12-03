//go:build darwin || linux

package main

import (
	"encoding/json"
	"net"
	"net/http"
	"strconv"
	"time"

	"github.com/modemist/modemist/internal/fakemodem"
)

// control serves a small JSON API so tests (tests/blackbox in the Rust
// workspace) can play the network side: deliver SMS, ring, hang up, and
// look at what the module was told.
//
//	POST /sms          {"from", "text"}         a message arrives
//	POST /call         {"number"}               an incoming call rings
//	POST /hangup                                the far end hangs up
//	POST /busy                                  the called number is busy
//	POST /auto-answer  {"ms"}                   outgoing calls are answered after ms (0 = never)
//	POST /ring-every   {"ms"}
//	POST /dial-result  {"final"}                next ATD answers this instead of OK
//	POST /set          {"cmd", "lines": [...]}  replace a canned answer
//	POST /inject       {"line"}                 an unsolicited line
//	POST /require-apn  {"apn"}
//	POST /radio-off
//	POST /remove       {"index"}                delete a stored message behind the backend's back
//	GET  /sent                                  PDUs sent with AT+CMGS
//	GET  /stored                                indexes in the module's storage
//	GET  /log                                   every command received (upper-cased)
//	GET  /auth?cid=1                            the login stored for a context
//	GET  /boots                                 how many times it started
func control(m *fakemodem.Modem, addr string) (string, error) {
	ln, err := net.Listen("tcp", addr)
	if err != nil {
		return "", err
	}
	mux := http.NewServeMux()
	ok := func(w http.ResponseWriter, v any) {
		w.Header().Set("Content-Type", "application/json")
		if v == nil {
			v = struct{}{}
		}
		json.NewEncoder(w).Encode(v)
	}
	bad := func(w http.ResponseWriter, err error) { http.Error(w, err.Error(), http.StatusBadRequest) }
	type body struct {
		From   string   `json:"from"`
		Text   string   `json:"text"`
		Number string   `json:"number"`
		MS     int      `json:"ms"`
		Final  string   `json:"final"`
		Cmd    string   `json:"cmd"`
		Lines  []string `json:"lines"`
		Line   string   `json:"line"`
		APN    string   `json:"apn"`
		Index  int      `json:"index"`
	}
	post := func(path string, fn func(b body) error) {
		mux.HandleFunc("POST "+path, func(w http.ResponseWriter, r *http.Request) {
			var b body
			if r.ContentLength != 0 {
				if err := json.NewDecoder(r.Body).Decode(&b); err != nil {
					bad(w, err)
					return
				}
			}
			if err := fn(b); err != nil {
				bad(w, err)
				return
			}
			ok(w, nil)
		})
	}
	ms := func(n int) time.Duration { return time.Duration(n) * time.Millisecond }
	post("/sms", func(b body) error { return m.DeliverSMS(b.From, b.Text) })
	post("/call", func(b body) error { m.IncomingCall(b.Number); return nil })
	post("/hangup", func(body) error { m.RemoteHangup(); return nil })
	post("/busy", func(body) error { m.RemoteBusy(); return nil })
	post("/auto-answer", func(b body) error { m.SetAutoAnswer(ms(b.MS)); return nil })
	post("/ring-every", func(b body) error { m.SetRingEvery(ms(b.MS)); return nil })
	post("/dial-result", func(b body) error { m.SetDialResult(b.Final); return nil })
	post("/set", func(b body) error { m.Set(b.Cmd, b.Lines...); return nil })
	post("/inject", func(b body) error { m.Inject(b.Line); return nil })
	post("/require-apn", func(b body) error { m.RequireAPN(b.APN); return nil })
	post("/radio-off", func(body) error { m.SetRadioOff(); return nil })
	post("/remove", func(b body) error { m.RemoveStored(b.Index); return nil })
	mux.HandleFunc("GET /sent", func(w http.ResponseWriter, r *http.Request) { ok(w, nonNil(m.Sent())) })
	mux.HandleFunc("GET /stored", func(w http.ResponseWriter, r *http.Request) {
		s := m.Stored()
		if s == nil {
			s = []int{}
		}
		ok(w, s)
	})
	mux.HandleFunc("GET /log", func(w http.ResponseWriter, r *http.Request) { ok(w, nonNil(m.Received())) })
	mux.HandleFunc("GET /auth", func(w http.ResponseWriter, r *http.Request) {
		cid, _ := strconv.Atoi(r.URL.Query().Get("cid"))
		ok(w, map[string]string{"auth": m.Auth(cid)})
	})
	mux.HandleFunc("GET /boots", func(w http.ResponseWriter, r *http.Request) { ok(w, map[string]int{"boots": m.Boots()}) })
	go http.Serve(ln, mux)
	return "http://" + ln.Addr().String(), nil
}

func nonNil(s []string) []string {
	if s == nil {
		return []string{}
	}
	return s
}
