package server

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"github.com/modemist/modemist/internal/media"
	"github.com/modemist/modemist/internal/store"
	"github.com/modemist/modemist/internal/voice"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"testing/fstest"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/internal/hub"
	"github.com/modemist/modemist/internal/profile"
	"github.com/modemist/modemist/internal/setup"
)

// stubHub has one module, "m1".
type stubHub struct {
	mod    *stub
	events chan hub.Event
}

func (h *stubHub) List() hub.List {
	return hub.List{Modules: []hub.ModuleInfo{{ID: "m1", Connected: h.mod.connected}}, Devices: []hub.DeviceInfo{}}
}

func (h *stubHub) Module(id string) (Module, bool) {
	if id != "m1" {
		return nil, false
	}
	return h.mod, true
}

func (h *stubHub) Subscribe() (<-chan hub.Event, func()) { return h.events, func() {} }

type stub struct {
	connected bool
}

func (s *stub) State() device.State {
	return device.State{Connected: s.connected, Identity: device.Identity{IMEI: "860000000000001"}}
}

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

const m1 = "/api/v1/modules/m1"

func (s *stub) SetupReport() setup.Report {
	return setup.Report{Module: "m1", Items: []setup.Item{{ID: "sim", Title: "SIM card", Status: setup.OK}}}
}

func (s *stub) CheckSetup(ctx context.Context) setup.Report {
	r := s.SetupReport()
	r.CheckedAt = time.Now()
	return r
}

func (s *stub) ApplySetup(items []string, inputs map[string]string, force bool) error {
	switch {
	case len(items) == 1 && items[0] == "apn" && inputs["apn"] == "":
		return &setup.NeedsInput{Item: "apn", Input: setup.Input{Name: "apn", Label: "APN"}, Why: "is needed"}
	case len(items) == 1 && items[0] == "usb_mode" && !force:
		return &setup.NeedsConfirm{Items: []setup.Confirm{{Item: "usb_mode", Level: "warning", Reason: "new interface"}}}
	case len(items) == 1 && items[0] == "sim":
		return setup.ErrNothingToFix
	}
	return nil
}

func (s *stub) DismissSetup(item string, hide bool) (setup.Report, error) {
	r := s.SetupReport()
	r.Items[0].Dismissed = hide
	return r, nil
}

func (s *stub) SetRadio(ctx context.Context, on bool) (int, error) {
	if !s.connected {
		return 0, device.ErrNotConnected
	}
	if on {
		return 1, nil
	}
	return 4, nil
}

func (s *stub) APN(ctx context.Context) (device.APNSettings, error) {
	if !s.connected {
		return device.APNSettings{}, device.ErrNotConnected
	}
	return device.APNSettings{CID: 1, Type: "IPV4V6", APN: "cmnet", Auth: "none"}, nil
}

func (s *stub) SetAPN(ctx context.Context, ch device.APNChange) (device.APNSettings, error) {
	if ch.APN == "bad apn" {
		return device.APNSettings{}, &device.APNError{Reason: "not accepted"}
	}
	return device.APNSettings{CID: 1, Type: "IPV4V6", APN: ch.APN, RestartNeeded: true}, nil
}

func (s *stub) Calls() (device.Calls, error) {
	return device.Calls{Current: device.CallState{Status: device.CallIdle}, Log: []store.CallRecord{},
		Audio: voice.Status{Template: "none", State: voice.StateUnsupported}}, nil
}

func (s *stub) AudioStatus(ctx context.Context, refresh bool) (voice.Status, error) {
	return voice.Status{Template: "uac_at", State: voice.StateNeedsSetup, Steps: []voice.Step{{ID: "usb_audio", Risky: true}}}, nil
}

func (s *stub) AudioSetup(ctx context.Context, ids []string, confirm bool) (voice.Status, bool, error) {
	st, _ := s.AudioStatus(ctx, false)
	switch {
	case len(ids) == 1 && ids[0] == "nope":
		return st, false, &voice.ErrStep{Reason: "unknown step"}
	case !confirm:
		return st, false, &voice.ErrConfirm{Steps: st.Steps}
	}
	return voice.Status{Template: "uac_at", State: voice.StateModuleReady}, true, nil
}

func (s *stub) Dial(ctx context.Context, number string) (device.CallState, error) {
	if number == "bad" {
		return device.CallState{}, &device.CallError{Reason: "bad number", Kind: "input"}
	}
	return device.CallState{Status: device.CallDialing, Direction: "out", Number: number}, nil
}

func (s *stub) Answer(ctx context.Context) (device.CallState, error) {
	return device.CallState{Status: device.CallIdle}, &device.CallError{Reason: "no incoming call", Kind: "state"}
}

func (s *stub) Hangup(ctx context.Context) (device.CallState, error) {
	return device.CallState{Status: device.CallIdle}, nil
}

func (s *stub) SendDTMF(ctx context.Context, keys string) error { return nil }

func (s *stub) DeleteCallLog(id uint64) error {
	if id != 1 {
		return device.ErrNotFound
	}
	return nil
}

func (s *stub) MarkCallsSeen() error { return nil }

func (s *stub) OpenSound(ctx context.Context, offer string) (string, error) {
	if !strings.Contains(offer, "m=audio") {
		return "", media.ErrBadOffer
	}
	return "v=0 answer", nil
}

func (s *stub) CloseSound() {}

func newTest(connected bool) (*httptest.Server, *stubHub) {
	h := &stubHub{mod: &stub{connected: connected}, events: make(chan hub.Event, 4)}
	ui := fstest.MapFS{"index.html": {Data: []byte("<h1>ui</h1>")}}
	return httptest.NewServer(New(h, ui)), h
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
	req, _ := http.NewRequest("POST", base+m1+"/at", strings.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	for k, v := range hdr {
		req.Header.Set(k, v)
	}
	return do(t, req)
}

func TestStateAndUI(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	res := do(t, mustReq("GET", ts.URL+m1+"/state"))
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

	req := mustReq("GET", ts.URL+m1+"/state")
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
	req, _ = http.NewRequest("POST", ts.URL+m1+"/at", strings.NewReader(`{"cmd":"AT+CSQ"}`))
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
	st.events <- hub.Event{Type: "urc", Module: "m1", Line: "RING", Time: time.Now()}
	sc := bufio.NewScanner(res.Body)
	var got []string
	for sc.Scan() && len(got) < 3 {
		if l := sc.Text(); strings.HasPrefix(l, "event: ") {
			got = append(got, strings.TrimPrefix(l, "event: "))
		}
	}
	if len(got) != 3 || got[0] != "modules" || got[1] != "state" || got[2] != "urc" {
		t.Fatalf("events %v", got)
	}
}

func TestSMSRoutes(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	res := do(t, mustReq("GET", ts.URL+m1+"/sms"))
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
	if c := post(m1+"/sms", `{"to":"10086","text":"CXLL"}`); c != 200 {
		t.Fatalf("send %d", c)
	}
	if c := post(m1+"/sms", `{"to":"","text":"x"}`); c != 400 {
		t.Fatalf("empty to %d", c)
	}
	if c := post(m1+"/sms/ME:1/read", `{}`); c != 200 {
		t.Fatalf("read %d", c)
	}
	if c := do(t, mustReq("DELETE", ts.URL+m1+"/sms/ME:1")).StatusCode; c != 200 {
		t.Fatalf("delete %d", c)
	}
	if c := do(t, mustReq("DELETE", ts.URL+m1+"/sms/ME:99")).StatusCode; c != 404 {
		t.Fatalf("delete unknown %d", c)
	}
	req, _ := http.NewRequest("POST", ts.URL+m1+"/sms", strings.NewReader(`{"to":"10086","text":"x"}`))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	if c := do(t, req).StatusCode; c != http.StatusUnsupportedMediaType {
		t.Fatalf("form post %d", c)
	}
	req, _ = http.NewRequest("DELETE", ts.URL+m1+"/sms/ME:1", nil)
	req.Header.Set("Origin", "https://evil.example")
	if c := do(t, req).StatusCode; c != http.StatusForbidden {
		t.Fatalf("cross-site delete %d", c)
	}
}

func TestFeatureRoutes(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	if c := do(t, mustReq("GET", ts.URL+m1+"/features")).StatusCode; c != 200 {
		t.Fatalf("list %d", c)
	}
	res := do(t, mustReq("GET", ts.URL+m1+"/features/serving_cell"))
	var r profile.Result
	json.NewDecoder(res.Body).Decode(&r)
	if res.StatusCode != 200 || r.Derived["mode"] != "SA" {
		t.Fatalf("%d %+v", res.StatusCode, r)
	}
	if c := do(t, mustReq("GET", ts.URL+m1+"/features/nope")).StatusCode; c != 404 {
		t.Fatalf("unknown feature %d", c)
	}
	post := func(body string) int {
		req, _ := http.NewRequest("POST", ts.URL+m1+"/features/sim_slot", strings.NewReader(body))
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

func TestModuleRoutes(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	res := do(t, mustReq("GET", ts.URL+"/api/v1/modules"))
	var l hub.List
	json.NewDecoder(res.Body).Decode(&l)
	if res.StatusCode != 200 || len(l.Modules) != 1 || l.Modules[0].ID != "m1" {
		t.Fatalf("%d %+v", res.StatusCode, l)
	}
	if c := do(t, mustReq("GET", ts.URL+"/api/v1/modules/nope/state")).StatusCode; c != 404 {
		t.Fatalf("unknown module %d", c)
	}
	if c := do(t, mustReq("GET", ts.URL+"/api/v1/state")).StatusCode; c == 200 {
		t.Fatal("the old single-module route still answers")
	}
}

func TestSetupRoute(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	var rep setup.Report
	res := do(t, mustReq("GET", ts.URL+m1+"/setup"))
	json.NewDecoder(res.Body).Decode(&rep)
	if res.StatusCode != 200 || len(rep.Items) != 1 || !rep.CheckedAt.IsZero() {
		t.Fatalf("%d %+v", res.StatusCode, rep)
	}
	res = do(t, mustReq("GET", ts.URL+m1+"/setup?refresh=1"))
	json.NewDecoder(res.Body).Decode(&rep)
	if rep.CheckedAt.IsZero() {
		t.Fatal("refresh did not check")
	}
}

func TestSetupApplyRoute(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	post := func(body string) (int, map[string]any) {
		req, _ := http.NewRequest("POST", ts.URL+m1+"/setup/apply", strings.NewReader(body))
		req.Header.Set("Content-Type", "application/json")
		res := do(t, req)
		var out map[string]any
		json.NewDecoder(res.Body).Decode(&out)
		return res.StatusCode, out
	}
	if c, out := post(`{"items":["usb_mode"]}`); c != 409 || out["confirm"] == nil {
		t.Fatalf("risky without force: %d %v", c, out)
	}
	if c, _ := post(`{"items":["usb_mode"],"force":true}`); c != 202 {
		t.Fatalf("with force: %d", c)
	}
	if c, _ := post(`{"items":["sim"]}`); c != 400 {
		t.Fatalf("nothing to fix: %d", c)
	}
	if c, _ := post(`{"items":[]}`); c != 400 {
		t.Fatalf("empty: %d", c)
	}
	if c, out := post(`{"items":["apn"]}`); c != 422 || out["input"] == nil {
		t.Fatalf("missing input: %d %v", c, out)
	}
	if c, _ := post(`{"items":["apn"],"inputs":{"apn":"cmiot"}}`); c != 202 {
		t.Fatalf("with input: %d", c)
	}
}

func TestSetupDismissRoute(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	post := func(body string) (int, setup.Report) {
		req, _ := http.NewRequest("POST", ts.URL+m1+"/setup/dismiss", strings.NewReader(body))
		req.Header.Set("Content-Type", "application/json")
		res := do(t, req)
		var rep setup.Report
		json.NewDecoder(res.Body).Decode(&rep)
		return res.StatusCode, rep
	}
	if c, rep := post(`{"item":"sim"}`); c != 200 || !rep.Items[0].Dismissed {
		t.Fatalf("hide: %d %+v", c, rep)
	}
	if c, rep := post(`{"item":"sim","hide":false}`); c != 200 || rep.Items[0].Dismissed {
		t.Fatalf("show: %d %+v", c, rep)
	}
	if c, _ := post(`{}`); c != 400 {
		t.Fatalf("no item: %d", c)
	}
}

func TestRadioRoute(t *testing.T) {
	for _, connected := range []bool{true, false} {
		ts, _ := newTest(connected)
		post := func(body string) (int, int) {
			req, _ := http.NewRequest("POST", ts.URL+m1+"/radio", strings.NewReader(body))
			req.Header.Set("Content-Type", "application/json")
			res := do(t, req)
			var out struct{ Radio int }
			json.NewDecoder(res.Body).Decode(&out)
			return res.StatusCode, out.Radio
		}
		if !connected {
			if c, _ := post(`{"on":false}`); c != 503 {
				t.Fatalf("not connected: %d", c)
			}
			ts.Close()
			continue
		}
		if c, n := post(`{"on":false}`); c != 200 || n != 4 {
			t.Fatalf("off: %d %d", c, n)
		}
		if c, n := post(`{"on":true}`); c != 200 || n != 1 {
			t.Fatalf("on: %d %d", c, n)
		}
		if c, _ := post(`{}`); c != 400 {
			t.Fatalf("no on: %d", c)
		}
		ts.Close()
	}
}

func TestAPNRoutes(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	res := do(t, jsonReq(t, "GET", ts.URL+m1+"/apn", ""))
	var a device.APNSettings
	json.NewDecoder(res.Body).Decode(&a)
	if res.StatusCode != 200 || a.APN != "cmnet" {
		t.Fatalf("get: %d %+v", res.StatusCode, a)
	}
	res = do(t, jsonReq(t, "POST", ts.URL+m1+"/apn", `{"apn":"cmiot"}`))
	json.NewDecoder(res.Body).Decode(&a)
	if res.StatusCode != 200 || a.APN != "cmiot" || !a.RestartNeeded {
		t.Fatalf("set: %d %+v", res.StatusCode, a)
	}
	if res := do(t, jsonReq(t, "POST", ts.URL+m1+"/apn", `{"apn":"bad apn"}`)); res.StatusCode != 400 {
		t.Fatalf("bad: %d", res.StatusCode)
	}
	if res := do(t, jsonReq(t, "POST", ts.URL+m1+"/apn", `not json`)); res.StatusCode != 400 {
		t.Fatalf("not json: %d", res.StatusCode)
	}
}

func jsonReq(t *testing.T, method, url, body string) *http.Request {
	req, err := http.NewRequest(method, url, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	if body != "" {
		req.Header.Set("Content-Type", "application/json")
	}
	return req
}

func TestCallRoutes(t *testing.T) {
	ts, _ := newTest(true)
	defer ts.Close()
	code := func(method, path, body string) (int, map[string]any) {
		res := do(t, jsonReq(t, method, ts.URL+m1+path, body))
		var out map[string]any
		json.NewDecoder(res.Body).Decode(&out)
		return res.StatusCode, out
	}
	if c, out := code("GET", "/calls", ""); c != 200 || out["audio"].(map[string]any)["template"] != "none" {
		t.Fatalf("list: %d %v", c, out)
	}
	if c, out := code("POST", "/calls", `{"number":"10086"}`); c != 200 || out["call"].(map[string]any)["status"] != "dialing" {
		t.Fatalf("dial: %d %v", c, out)
	}
	for _, tc := range []struct {
		method, path, body string
		want               int
	}{
		{"POST", "/calls", `{"number":"bad"}`, 400},
		{"POST", "/calls", `nope`, 400},
		{"POST", "/calls/answer", "", 409},
		{"POST", "/calls/hangup", "", 200},
		{"POST", "/calls/dtmf", `{"keys":"1"}`, 200},
		{"POST", "/calls/seen", "", 200},
		{"DELETE", "/calls/log/1", "", 200},
		{"DELETE", "/calls/log/2", "", 404},
		{"DELETE", "/calls/log/x", "", 400},
		{"GET", "/calls/audio", "", 200},
		{"POST", "/calls/audio/setup", `{"steps":["usb_audio"]}`, 409},
		{"POST", "/calls/audio/setup", `{"steps":["nope"],"confirm":true}`, 400},
		{"POST", "/calls/audio/setup", `{"steps":["usb_audio"],"confirm":true}`, 200},
		{"POST", "/calls/audio/setup", `nope`, 400},
		{"POST", "/calls/sound", `{"type":"offer","sdp":"v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 0\r\n"}`, 200},
		{"POST", "/calls/sound", `{"type":"offer","sdp":"v=0"}`, 400},
		{"POST", "/calls/sound", `{"type":"answer","sdp":"v=0"}`, 400},
		{"DELETE", "/calls/sound", "", 200},
	} {
		if c, out := code(tc.method, tc.path, tc.body); c != tc.want {
			t.Errorf("%s %s: %d %v", tc.method, tc.path, c, out)
		}
	}
}

func TestModuleAddressAllowedOnlyWhenGiven(t *testing.T) {
	h := &stubHub{mod: &stub{connected: true}, events: make(chan hub.Event, 4)}
	for _, tc := range []struct {
		hosts []string
		want  int
	}{{nil, http.StatusForbidden}, {[]string{"192.168.225.1"}, http.StatusOK}} {
		ts := httptest.NewServer(NewWith(h, nil, Options{Hosts: tc.hosts}))
		req, _ := http.NewRequest("GET", ts.URL+"/api/v1/modules", nil)
		req.Host = "192.168.225.1:7280"
		if res := do(t, req); res.StatusCode != tc.want {
			t.Errorf("hosts %v: %d", tc.hosts, res.StatusCode)
		}
		req, _ = http.NewRequest("GET", ts.URL+"/api/v1/modules", nil)
		req.Host = "192.168.1.9:7280" // another address on the network
		if res := do(t, req); res.StatusCode != http.StatusForbidden {
			t.Errorf("hosts %v let another host in: %d", tc.hosts, res.StatusCode)
		}
		ts.Close()
	}
}
