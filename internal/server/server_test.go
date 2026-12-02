package server

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"testing/fstest"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/internal/profile"
)

type stub struct {
	connected bool
	events    chan device.Event
}

func (s *stub) State() device.State {
	return device.State{Connected: s.connected, Identity: device.Identity{IMEI: "860000000000001"}}
}

func (s *stub) Subscribe() (<-chan device.Event, func()) { return s.events, func() {} }

func (s *stub) Exec(ctx context.Context, cmd string, timeout time.Duration, force bool, text string) (at.Response, error) {
	if f := guard.Check(cmd); f.Level == guard.Block || (f.Level >= guard.Warn && !force) {
		return at.Response{Command: cmd}, &device.GuardError{Finding: f}
	}
	if !s.connected {
		return at.Response{Command: cmd}, device.ErrNotConnected
	}
	return at.Response{Command: cmd, Lines: []string{"+CSQ: 24,99"}, Final: "OK"}, nil
}

func (s *stub) SMS() device.SMSBox {
	return device.SMSBox{Messages: []device.SMS{{ID: "ME:1", Peer: "10086", Text: "hi", Direction: "in"}}}
}

func (s *stub) SendSMS(ctx context.Context, number, text string) (device.SMS, error) {
	if !s.connected {
		return device.SMS{}, device.ErrNotConnected
	}
	return device.SMS{ID: "sent:1", Peer: number, Text: text, Direction: "out"}, nil
}

func (s *stub) DeleteSMS(ctx context.Context, id string) error {
	if id != "ME:1" {
		return device.ErrSMSNotFound
	}
	return nil
}

func (s *stub) MarkSMSRead(id string) error { return s.DeleteSMS(context.Background(), id) }

func (s *stub) Features() device.Features {
	return device.Features{Features: []device.FeatureInfo{{Name: "serving_cell", Query: true}}}
}

func (s *stub) QueryFeature(ctx context.Context, name string) (profile.Result, error) {
	if name != "serving_cell" {
		return profile.Result{}, profile.ErrNoFeature{Name: name}
	}
	return profile.Result{Feature: name, Records: []profile.Record{{"rat": "NR"}}, Derived: map[string]any{"mode": "SA"}}, nil
}

func (s *stub) SetFeature(ctx context.Context, name, variant string, params map[string]any, force bool) (device.SetResult, error) {
	if name == "sim_slot" && !force {
		return device.SetResult{}, &device.GuardError{Finding: guard.Finding{Level: guard.Warn, Reason: "wear"}}
	}
	if params["slot"] == float64(9) {
		return device.SetResult{}, fmt.Errorf("%w: slot", device.ErrBadRequest)
	}
	return device.SetResult{Commands: []string{"AT+QUIMSLOT=2"}}, nil
}

func newTest(connected bool) (*httptest.Server, *stub) {
	st := &stub{connected: connected, events: make(chan device.Event, 4)}
	ui := fstest.MapFS{"index.html": {Data: []byte("<h1>ui</h1>")}}
	return httptest.NewServer(New(st, ui)), st
}

func do(t *testing.T, req *http.Request) *http.Response {
	t.Helper()
	res, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	return res
}

func postAT(t *testing.T, base, body string, hdr map[string]string) *http.Response {
	req, _ := http.NewRequest("POST", base+"/api/v1/at", strings.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	for k, v := range hdr {
		req.Header.Set(k, v)
	}
	return do(t, req)
}

func TestStateAndUI(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	res := do(t, mustReq("GET", ts.URL+"/api/v1/state"))
	var st device.State
	json.NewDecoder(res.Body).Decode(&st)
	if res.StatusCode != 200 || !st.Connected || st.Identity.IMEI == "" {
		t.Fatalf("%d %+v", res.StatusCode, st)
	}
	res = do(t, mustReq("GET", ts.URL+"/"))
	if res.StatusCode != 200 {
		t.Fatalf("ui %d", res.StatusCode)
	}
}

func mustReq(method, url string) *http.Request {
	r, _ := http.NewRequest(method, url, nil)
	return r
}

func TestRejectsForeignHostAndOrigin(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()

	req := mustReq("GET", ts.URL+"/api/v1/state")
	req.Host = "evil.example:80" // DNS rebinding
	if res := do(t, req); res.StatusCode != http.StatusForbidden {
		t.Fatalf("foreign Host: %d", res.StatusCode)
	}
	res := postAT(t, ts.URL, `{"cmd":"AT+CSQ"}`, map[string]string{"Origin": "https://evil.example"})
	if res.StatusCode != http.StatusForbidden {
		t.Fatalf("foreign Origin: %d", res.StatusCode)
	}
	res = postAT(t, ts.URL, `{"cmd":"AT+CSQ"}`, map[string]string{"Origin": ts.URL})
	if res.StatusCode != http.StatusOK {
		t.Fatalf("own Origin: %d", res.StatusCode)
	}
	req, _ = http.NewRequest("POST", ts.URL+"/api/v1/at", strings.NewReader(`{"cmd":"AT+CSQ"}`))
	req.Header.Set("Content-Type", "text/plain") // a "simple" cross-site form post
	if res := do(t, req); res.StatusCode != http.StatusUnsupportedMediaType {
		t.Fatalf("text/plain: %d", res.StatusCode)
	}
}

func TestATResults(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	cases := []struct {
		body   string
		status int
	}{
		{`{"cmd":"AT+CSQ"}`, 200},
		{`{"cmd":"AT+GTUSBMODE=28"}`, 409},
		{`{"cmd":"AT+GTUSBMODE=28","force":true}`, 200},
		{`{"cmd":"AT+EGMR=1,7,\"1\"","force":true}`, 403},
		{`{"cmd":"rm -rf /"}`, 400},
		{`{"cmd":"AT\r\nAT+CFUN=0"}`, 400},
	}
	for _, c := range cases {
		res := postAT(t, ts.URL, c.body, nil)
		if res.StatusCode != c.status {
			t.Errorf("%s: got %d want %d", c.body, res.StatusCode, c.status)
		}
	}
	ts2, _ := newTest(false)
	defer ts2.Close()
	if res := postAT(t, ts2.URL, `{"cmd":"AT"}`, nil); res.StatusCode != http.StatusServiceUnavailable {
		t.Errorf("not connected: %d", res.StatusCode)
	}
}

func TestEvents(t *testing.T) {
	ts, st := newTest(true)
	defer ts.Close()
	res := do(t, mustReq("GET", ts.URL+"/api/v1/events"))
	defer res.Body.Close()
	if ct := res.Header.Get("Content-Type"); ct != "text/event-stream" {
		t.Fatalf("content type %q", ct)
	}
	st.events <- device.Event{Type: "urc", Line: "RING", Time: time.Now()}
	sc := bufio.NewScanner(res.Body)
	var got []string
	for sc.Scan() && len(got) < 2 {
		if l := sc.Text(); strings.HasPrefix(l, "event: ") {
			got = append(got, strings.TrimPrefix(l, "event: "))
		}
	}
	if len(got) != 2 || got[0] != "state" || got[1] != "urc" {
		t.Fatalf("events %v", got)
	}
}

func TestSMSRoutes(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	res := do(t, mustReq("GET", ts.URL+"/api/v1/sms"))
	var box device.SMSBox
	json.NewDecoder(res.Body).Decode(&box)
	if res.StatusCode != 200 || len(box.Messages) != 1 {
		t.Fatalf("%d %+v", res.StatusCode, box)
	}
	post := func(path, body string) int {
		req, _ := http.NewRequest("POST", ts.URL+path, strings.NewReader(body))
		req.Header.Set("Content-Type", "application/json")
		return do(t, req).StatusCode
	}
	if c := post("/api/v1/sms", `{"to":"10086","text":"CXLL"}`); c != 200 {
		t.Fatalf("send %d", c)
	}
	if c := post("/api/v1/sms", `{"to":"","text":"x"}`); c != 400 {
		t.Fatalf("empty to %d", c)
	}
	if c := post("/api/v1/sms/ME:1/read", `{}`); c != 200 {
		t.Fatalf("read %d", c)
	}
	if c := do(t, mustReq("DELETE", ts.URL+"/api/v1/sms/ME:1")).StatusCode; c != 200 {
		t.Fatalf("delete %d", c)
	}
	if c := do(t, mustReq("DELETE", ts.URL+"/api/v1/sms/ME:99")).StatusCode; c != 404 {
		t.Fatalf("delete unknown %d", c)
	}
	req, _ := http.NewRequest("POST", ts.URL+"/api/v1/sms", strings.NewReader(`{"to":"10086","text":"x"}`))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	if c := do(t, req).StatusCode; c != http.StatusUnsupportedMediaType {
		t.Fatalf("form post %d", c)
	}
	req, _ = http.NewRequest("DELETE", ts.URL+"/api/v1/sms/ME:1", nil)
	req.Header.Set("Origin", "https://evil.example")
	if c := do(t, req).StatusCode; c != http.StatusForbidden {
		t.Fatalf("cross-site delete %d", c)
	}
}

func TestFeatureRoutes(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	if c := do(t, mustReq("GET", ts.URL+"/api/v1/features")).StatusCode; c != 200 {
		t.Fatalf("list %d", c)
	}
	res := do(t, mustReq("GET", ts.URL+"/api/v1/features/serving_cell"))
	var r profile.Result
	json.NewDecoder(res.Body).Decode(&r)
	if res.StatusCode != 200 || r.Derived["mode"] != "SA" {
		t.Fatalf("%d %+v", res.StatusCode, r)
	}
	if c := do(t, mustReq("GET", ts.URL+"/api/v1/features/nope")).StatusCode; c != 404 {
		t.Fatalf("unknown feature %d", c)
	}
	post := func(body string) int {
		req, _ := http.NewRequest("POST", ts.URL+"/api/v1/features/sim_slot", strings.NewReader(body))
		req.Header.Set("Content-Type", "application/json")
		return do(t, req).StatusCode
	}
	if c := post(`{"params":{"slot":2}}`); c != 409 {
		t.Fatalf("without force %d", c)
	}
	if c := post(`{"params":{"slot":2},"force":true}`); c != 200 {
		t.Fatalf("with force %d", c)
	}
	if c := post(`{"params":{"slot":9},"force":true}`); c != 400 {
		t.Fatalf("bad param %d", c)
	}
}
