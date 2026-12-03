// Package server is the HTTP API the web UI talks to. One program serves
// every module plugged into this computer; each has a short id (a hash of
// its IMEI) that stays the same across reboots.
//
//	GET  /api/v1/modules             modules and other plugged-in devices
//	GET  /api/v1/events              Server-Sent Events for all modules: "modules",
//	                                 "state", "urc", "sms", "setup" (each names its module)
//	GET  /api/v1/modules/{id}/state  current module state (JSON)
//	POST /api/v1/modules/{id}/at     run one AT command: {"cmd", "timeout_ms", "force", "text"}
//	GET  /api/v1/modules/{id}/sms                 message list (long messages joined)
//	POST /api/v1/modules/{id}/sms                 send: {"to", "text"}
//	POST /api/v1/modules/{id}/sms/{sid}/read      clear the unread mark
//	DELETE /api/v1/modules/{id}/sms/{sid}         delete from the module (all parts)
//	GET  /api/v1/modules/{id}/features            what the module's profile offers
//	GET  /api/v1/modules/{id}/features/{name}     run a feature's query, parsed records
//	POST /api/v1/modules/{id}/features/{name}     change: {"variant", "params", "force"}
//	GET  /api/v1/modules/{id}/setup               setup wizard: latest checks (they run by themselves
//	                                              when a module connects); ?refresh=1 checks now
//	POST /api/v1/modules/{id}/setup/apply         apply suggestions: {"items": [ids], "inputs": {name: value},
//	                                              "force"}; 202, then progress in "setup" events; 409 lists
//	                                              risky ones to confirm; 422 names a missing / bad input
//	POST /api/v1/modules/{id}/setup/dismiss       {"item", "hide"}: "don't show again" on this computer
//	GET  /               the web UI
//
// The desktop backend listens on loopback only. Any web page the user opens
// can send requests to 127.0.0.1, so every request must carry a loopback
// Host header (defeats DNS rebinding), and requests that change something
// must come from our own origin with a JSON body (defeats CSRF).
package server

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"net"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/internal/hub"
	"github.com/modemist/modemist/internal/media"
	"github.com/modemist/modemist/internal/profile"
	"github.com/modemist/modemist/internal/setup"
	"github.com/modemist/modemist/internal/voice"
)

// Backend is the set of modules (the hub).
type Backend interface {
	List() hub.List
	Module(id string) (Module, bool)
	Subscribe() (<-chan hub.Event, func())
}

// FromHub serves a hub's modules.
func FromHub(h *hub.Hub) Backend { return hubBackend{h} }

type hubBackend struct{ h *hub.Hub }

func (b hubBackend) List() hub.List                        { return b.h.List() }
func (b hubBackend) Subscribe() (<-chan hub.Event, func()) { return b.h.Subscribe() }
func (b hubBackend) Module(id string) (Module, bool) {
	m, ok := b.h.Module(id)
	if !ok {
		return nil, false
	}
	return m, true
}

// Module is what the server needs from one module (its device manager).
type Module interface {
	State() device.State
	Exec(ctx context.Context, cmd string, timeout time.Duration, force bool, text string) (at.Response, error)
	SMS() device.SMSBox
	SendSMS(ctx context.Context, number, text string) (device.SMS, error)
	DeleteSMS(ctx context.Context, id string) error
	MarkSMSRead(id string) error
	Features() device.Features
	QueryFeature(ctx context.Context, name string) (profile.Result, error)
	SetFeature(ctx context.Context, name, variant string, params map[string]any, force bool) (device.SetResult, error)
	SetupReport() setup.Report
	CheckSetup(ctx context.Context) setup.Report
	ApplySetup(items []string, inputs map[string]string, force bool) error
	DismissSetup(item string, hide bool) (setup.Report, error)
	SetRadio(ctx context.Context, on bool) (int, error)
	APN(ctx context.Context) (device.APNSettings, error)
	SetAPN(ctx context.Context, ch device.APNChange) (device.APNSettings, error)
	Calls() (device.Calls, error)
	Dial(ctx context.Context, number string) (device.CallState, error)
	Answer(ctx context.Context) (device.CallState, error)
	Hangup(ctx context.Context) (device.CallState, error)
	SendDTMF(ctx context.Context, keys string) error
	DeleteCallLog(id uint64) error
	MarkCallsSeen() error
	AudioStatus(ctx context.Context, refresh bool) (voice.Status, error)
	AudioSetup(ctx context.Context, ids []string, confirm bool) (voice.Status, bool, error)
	OpenSound(ctx context.Context, offer string) (string, error)
	CloseSound()
}

// Server serves the API and the UI.
type Server struct {
	b         Backend
	ui        fs.FS
	keepalive time.Duration
}

// New returns an http.Handler. ui holds the web UI files (index.html at
// its root); it may be nil.
func New(b Backend, ui fs.FS) http.Handler { return NewWith(b, ui, Options{}) }

// Options for NewWith.
type Options struct {
	// Hosts besides loopback that requests may name: inside a module, its
	// USB network address, where the iPad or computer reaches it.
	Hosts []string
	// Certs: the module's own certificate, offered at /cert for installing.
	Certs CertSource
}

// CertSource is what /cert offers (package certs).
type CertSource interface {
	RootDER() []byte
	Mobileconfig() []byte
	Guide(httpsURL string) []byte
}

// NewWith is New with options.
func NewWith(b Backend, ui fs.FS, opt Options) http.Handler {
	s := &Server{b: b, ui: ui, keepalive: 15 * time.Second}
	mux := http.NewServeMux()
	mux.HandleFunc("GET /api/v1/modules", s.handleModules)
	mux.HandleFunc("GET /api/v1/events", s.handleEvents)
	const mod = "/api/v1/modules/{id}"
	mux.HandleFunc("GET "+mod+"/state", s.mod(s.handleState))
	mux.HandleFunc("POST "+mod+"/at", s.mod(s.handleAT))
	mux.HandleFunc("GET "+mod+"/sms", s.mod(s.handleSMSList))
	mux.HandleFunc("POST "+mod+"/sms", s.mod(s.handleSMSSend))
	mux.HandleFunc("POST "+mod+"/sms/{sid}/read", s.mod(s.handleSMSRead))
	mux.HandleFunc("DELETE "+mod+"/sms/{sid}", s.mod(s.handleSMSDelete))
	mux.HandleFunc("GET "+mod+"/features", s.mod(s.handleFeatures))
	mux.HandleFunc("GET "+mod+"/features/{name}", s.mod(s.handleFeatureQuery))
	mux.HandleFunc("POST "+mod+"/features/{name}", s.mod(s.handleFeatureSet))
	mux.HandleFunc("GET "+mod+"/setup", s.mod(s.handleSetup))
	mux.HandleFunc("POST "+mod+"/setup/apply", s.mod(s.handleSetupApply))
	mux.HandleFunc("POST "+mod+"/setup/dismiss", s.mod(s.handleSetupDismiss))
	mux.HandleFunc("POST "+mod+"/radio", s.mod(s.handleRadio))
	mux.HandleFunc("GET "+mod+"/apn", s.mod(s.handleAPN))
	mux.HandleFunc("POST "+mod+"/apn", s.mod(s.handleAPNSet))
	mux.HandleFunc("GET "+mod+"/calls", s.mod(s.handleCalls))
	mux.HandleFunc("POST "+mod+"/calls", s.mod(s.handleDial))
	mux.HandleFunc("POST "+mod+"/calls/answer", s.mod(s.handleAnswer))
	mux.HandleFunc("POST "+mod+"/calls/hangup", s.mod(s.handleHangup))
	mux.HandleFunc("POST "+mod+"/calls/dtmf", s.mod(s.handleDTMF))
	mux.HandleFunc("POST "+mod+"/calls/seen", s.mod(s.handleCallsSeen))
	mux.HandleFunc("DELETE "+mod+"/calls/log/{cid}", s.mod(s.handleCallLogDelete))
	mux.HandleFunc("GET "+mod+"/calls/audio", s.mod(s.handleAudio))
	mux.HandleFunc("POST "+mod+"/calls/audio/setup", s.mod(s.handleAudioSetup))
	mux.HandleFunc("POST "+mod+"/calls/sound", s.mod(s.handleSound))
	mux.HandleFunc("DELETE "+mod+"/calls/sound", s.mod(s.handleSoundClose))
	mux.HandleFunc("GET /api/v1/sound-cards", s.handleSoundCards)
	if ui != nil {
		mux.Handle("GET /", http.FileServerFS(ui))
	}
	if opt.Certs != nil {
		c := opt.Certs
		mux.HandleFunc("GET /cert", func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "text/html; charset=utf-8")
			w.Header().Set("Cache-Control", "no-store")
			w.Write(c.Guide("https://" + r.Host + "/"))
		})
		mux.HandleFunc("GET /cert/modemist-root.cer", func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/x-x509-ca-cert")
			w.Header().Set("Content-Disposition", `attachment; filename="modemist-root.cer"`)
			w.Write(c.RootDER())
		})
		mux.HandleFunc("GET /cert/modemist.mobileconfig", func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/x-apple-aspen-config")
			w.Header().Set("Content-Disposition", `attachment; filename="modemist.mobileconfig"`)
			w.Write(c.Mobileconfig())
		})
	}
	return guardLocal(mux, opt.Hosts)
}

// ---------------------------------------------------------------- security

func isLoopbackHost(host string) bool {
	h := host
	if hh, _, err := net.SplitHostPort(host); err == nil {
		h = hh
	}
	h = strings.Trim(h, "[]")
	if strings.EqualFold(h, "localhost") {
		return true
	}
	ip := net.ParseIP(h)
	return ip != nil && ip.IsLoopback()
}

func guardLocal(next http.Handler, hosts []string) http.Handler {
	allowed := func(host string) bool {
		if isLoopbackHost(host) {
			return true
		}
		h := host
		if hh, _, err := net.SplitHostPort(host); err == nil {
			h = hh
		}
		for _, a := range hosts {
			if strings.EqualFold(strings.Trim(h, "[]"), a) {
				return true
			}
		}
		return false
	}
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !allowed(r.Host) {
			http.Error(w, "forbidden host", http.StatusForbidden)
			return
		}
		if origin := r.Header.Get("Origin"); origin != "" {
			u, err := url.Parse(origin)
			if err != nil || u.Host != r.Host || (u.Scheme != "http" && u.Scheme != "https") {
				http.Error(w, "forbidden origin", http.StatusForbidden)
				return
			}
		}
		// Only same-origin pages may read our responses; nothing else gets
		// CORS headers, so cross-site scripts cannot read them either.
		w.Header().Set("X-Content-Type-Options", "nosniff")
		w.Header().Set("Referrer-Policy", "no-referrer")
		next.ServeHTTP(w, r)
	})
}

// ---------------------------------------------------------------- handlers

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

// mod looks up the module named in the path.
func (s *Server) mod(fn func(http.ResponseWriter, *http.Request, Module)) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		m, ok := s.b.Module(r.PathValue("id"))
		if !ok {
			writeJSON(w, http.StatusNotFound, errorBody{"no module " + r.PathValue("id") + " (see /api/v1/modules)"})
			return
		}
		fn(w, r, m)
	}
}

func (s *Server) handleModules(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, http.StatusOK, s.b.List())
}

func (s *Server) handleState(w http.ResponseWriter, r *http.Request, m Module) {
	writeJSON(w, http.StatusOK, m.State())
}

type atRequest struct {
	Cmd       string `json:"cmd"`
	TimeoutMS int    `json:"timeout_ms"`
	Force     bool   `json:"force"`
	Text      string `json:"text"` // answer to a "> " prompt (SMS text); empty cancels
}

type atResponse struct {
	Command   string         `json:"command"`
	Lines     []string       `json:"lines"`
	Final     string         `json:"final,omitempty"`
	OK        bool           `json:"ok"`
	Prompted  bool           `json:"prompted,omitempty"`
	ElapsedMS int64          `json:"elapsed_ms"`
	Error     string         `json:"error,omitempty"`
	Guard     *guardResponse `json:"guard,omitempty"`
}

type guardResponse struct {
	Level  string `json:"level"`
	Reason string `json:"reason"`
}

// requireJSON rejects POSTs that a cross-site form could send: a JSON
// content type cannot be sent cross-site without a CORS preflight, which we
// never approve.
func requireJSON(w http.ResponseWriter, r *http.Request) bool {
	if ct := r.Header.Get("Content-Type"); !strings.HasPrefix(ct, "application/json") {
		http.Error(w, "content type must be application/json", http.StatusUnsupportedMediaType)
		return false
	}
	return true
}

func (s *Server) handleAT(w http.ResponseWriter, r *http.Request, m Module) {
	if !requireJSON(w, r) {
		return
	}
	var req atRequest
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 16<<10)).Decode(&req); err != nil {
		http.Error(w, "bad JSON: "+err.Error(), http.StatusBadRequest)
		return
	}
	req.Cmd = strings.TrimSpace(req.Cmd)
	if !strings.HasPrefix(strings.ToUpper(req.Cmd), "AT") || strings.ContainsAny(req.Cmd, "\r\n") {
		http.Error(w, "cmd must be a single line starting with AT", http.StatusBadRequest)
		return
	}
	timeout := time.Duration(req.TimeoutMS) * time.Millisecond
	if timeout <= 0 {
		timeout = 10 * time.Second
	}
	if timeout > 10*time.Minute {
		timeout = 10 * time.Minute
	}

	res, err := m.Exec(r.Context(), req.Cmd, timeout, req.Force, req.Text)
	out := atResponse{
		Command:   res.Command,
		Lines:     res.Lines,
		Final:     res.Final,
		OK:        res.OK(),
		Prompted:  res.Prompted,
		ElapsedMS: res.Elapsed.Milliseconds(),
	}
	if out.Lines == nil {
		out.Lines = []string{}
	}
	status := http.StatusOK
	var ge *device.GuardError
	switch {
	case err == nil:
	case errors.As(err, &ge):
		out.Guard = &guardResponse{Level: ge.Level.String(), Reason: ge.Reason}
		out.Error = ge.Error()
		status = http.StatusConflict // confirm and resend with force
		if ge.Level == guard.Block {
			status = http.StatusForbidden
		}
	case errors.Is(err, device.ErrNotConnected):
		out.Error = err.Error()
		status = http.StatusServiceUnavailable
	case errors.Is(err, at.ErrTimeout):
		out.Error = "timeout"
		status = http.StatusGatewayTimeout
	default:
		out.Error = err.Error()
		status = http.StatusBadGateway
	}
	writeJSON(w, status, out)
}

func (s *Server) handleEvents(w http.ResponseWriter, r *http.Request) {
	fl, ok := w.(http.Flusher)
	if !ok {
		http.Error(w, "streaming unsupported", http.StatusInternalServerError)
		return
	}
	h := w.Header()
	h.Set("Content-Type", "text/event-stream")
	h.Set("Cache-Control", "no-store")
	h.Set("X-Accel-Buffering", "no")

	events, cancel := s.b.Subscribe()
	defer cancel()

	send := func(ev hub.Event) bool {
		data, err := json.Marshal(ev)
		if err != nil {
			return true
		}
		if _, err := fmt.Fprintf(w, "event: %s\ndata: %s\n\n", ev.Type, data); err != nil {
			return false
		}
		fl.Flush()
		return true
	}
	// Start with the module list and each module's state.
	l := s.b.List()
	if !send(hub.Event{Type: "modules", Modules: &l, Time: time.Now()}) {
		return
	}
	for _, mi := range l.Modules {
		if m, ok := s.b.Module(mi.ID); ok {
			st := m.State()
			if !send(hub.Event{Type: "state", Module: mi.ID, State: &st, Time: time.Now()}) {
				return
			}
		}
	}
	ka := time.NewTicker(s.keepalive)
	defer ka.Stop()
	for {
		select {
		case <-r.Context().Done():
			return
		case ev, ok := <-events:
			if !ok || !send(ev) {
				return
			}
		case <-ka.C:
			if _, err := fmt.Fprint(w, ": keepalive\n\n"); err != nil {
				return
			}
			fl.Flush()
		}
	}
}

// ---------------------------------------------------------------- SMS

type errorBody struct {
	Error string `json:"error"`
}

func smsStatus(err error) int {
	switch {
	case errors.Is(err, device.ErrNotConnected):
		return http.StatusServiceUnavailable
	case errors.Is(err, device.ErrSMSNotFound):
		return http.StatusNotFound
	case errors.Is(err, at.ErrTimeout):
		return http.StatusGatewayTimeout
	}
	return http.StatusBadGateway
}

func (s *Server) handleSMSList(w http.ResponseWriter, r *http.Request, m Module) {
	writeJSON(w, http.StatusOK, m.SMS())
}

type sendRequest struct {
	To   string `json:"to"`
	Text string `json:"text"`
}

func (s *Server) handleSMSSend(w http.ResponseWriter, r *http.Request, m Module) {
	if !requireJSON(w, r) {
		return
	}
	var req sendRequest
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 64<<10)).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, errorBody{"bad JSON: " + err.Error()})
		return
	}
	if strings.TrimSpace(req.To) == "" || req.Text == "" {
		writeJSON(w, http.StatusBadRequest, errorBody{"to and text are required"})
		return
	}
	msg, err := m.SendSMS(r.Context(), req.To, req.Text)
	if err != nil {
		status := smsStatus(err)
		if errors.Is(err, device.ErrBadSMS) {
			status = http.StatusBadRequest
		}
		writeJSON(w, status, errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, msg)
}

func (s *Server) handleSMSRead(w http.ResponseWriter, r *http.Request, m Module) {
	if !requireJSON(w, r) {
		return
	}
	if err := m.MarkSMSRead(r.PathValue("sid")); err != nil {
		writeJSON(w, smsStatus(err), errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, struct{}{})
}

func (s *Server) handleSMSDelete(w http.ResponseWriter, r *http.Request, m Module) {
	if err := m.DeleteSMS(r.Context(), r.PathValue("sid")); err != nil {
		writeJSON(w, smsStatus(err), errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, struct{}{})
}

// ---------------------------------------------------------------- radio

type radioRequest struct {
	On *bool `json:"on"`
}

type radioResponse struct {
	Radio int `json:"radio"` // +CFUN read back: 1 on, 4 (or 0) off
}

// handleRadio turns the radio on or off (airplane mode), AT+CFUN=1 / 4.
func (s *Server) handleRadio(w http.ResponseWriter, r *http.Request, m Module) {
	var req radioRequest
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 1<<10)).Decode(&req); err != nil || req.On == nil {
		writeJSON(w, http.StatusBadRequest, errorBody{`body must be {"on": true} or {"on": false}`})
		return
	}
	n, err := m.SetRadio(r.Context(), *req.On)
	if err != nil {
		status := http.StatusBadGateway
		if errors.Is(err, device.ErrNotConnected) {
			status = http.StatusServiceUnavailable
		}
		writeJSON(w, status, errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, radioResponse{n})
}

// ---------------------------------------------------------------- APN

func apnStatus(err error) int {
	var bad *device.APNError
	switch {
	case errors.As(err, &bad):
		return http.StatusBadRequest
	case errors.Is(err, device.ErrNotConnected):
		return http.StatusServiceUnavailable
	}
	return http.StatusBadGateway
}

// handleAPN returns the data context's APN and login (no password).
func (s *Server) handleAPN(w http.ResponseWriter, r *http.Request, m Module) {
	a, err := m.APN(r.Context())
	if err != nil {
		writeJSON(w, apnStatus(err), errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, a)
}

// handleAPNSet writes the APN and, when "auth" is given, the login.
func (s *Server) handleAPNSet(w http.ResponseWriter, r *http.Request, m Module) {
	var ch device.APNChange
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 4<<10)).Decode(&ch); err != nil {
		writeJSON(w, http.StatusBadRequest, errorBody{"body must be JSON: {\"apn\": \"...\"}"})
		return
	}
	a, err := m.SetAPN(r.Context(), ch)
	if err != nil {
		writeJSON(w, apnStatus(err), errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, a)
}

// ---------------------------------------------------------------- calls

func callStatus(err error) int {
	var ce *device.CallError
	switch {
	case errors.As(err, &ce) && ce.Kind == "input":
		return http.StatusBadRequest
	case errors.As(err, &ce) && ce.Kind == "state":
		return http.StatusConflict
	case errors.Is(err, device.ErrNotConnected):
		return http.StatusServiceUnavailable
	case errors.Is(err, device.ErrNotFound):
		return http.StatusNotFound
	}
	return http.StatusBadGateway
}

// callResponse is the call after a request; error says what went wrong
// (the call state is still worth showing).
type callResponse struct {
	Call  device.CallState `json:"call"`
	Error string           `json:"error,omitempty"`
}

func writeCall(w http.ResponseWriter, st device.CallState, err error) {
	if err != nil {
		writeJSON(w, callStatus(err), callResponse{st, err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, callResponse{Call: st})
}

// handleCalls returns the current call, the call log and the call audio.
func (s *Server) handleCalls(w http.ResponseWriter, r *http.Request, m Module) {
	c, err := m.Calls()
	if err != nil {
		writeJSON(w, http.StatusInternalServerError, errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, c)
}

func (s *Server) handleDial(w http.ResponseWriter, r *http.Request, m Module) {
	var req struct {
		Number string `json:"number"`
	}
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 1<<10)).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, errorBody{`body must be {"number": "..."}`})
		return
	}
	st, err := m.Dial(r.Context(), req.Number)
	writeCall(w, st, err)
}

func (s *Server) handleAnswer(w http.ResponseWriter, r *http.Request, m Module) {
	st, err := m.Answer(r.Context())
	writeCall(w, st, err)
}

func (s *Server) handleHangup(w http.ResponseWriter, r *http.Request, m Module) {
	st, err := m.Hangup(r.Context())
	writeCall(w, st, err)
}

func (s *Server) handleDTMF(w http.ResponseWriter, r *http.Request, m Module) {
	var req struct {
		Keys string `json:"keys"`
	}
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 1<<10)).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, errorBody{`body must be {"keys": "1#"}`})
		return
	}
	if err := m.SendDTMF(r.Context(), req.Keys); err != nil {
		writeJSON(w, callStatus(err), errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, struct{}{})
}

func (s *Server) handleCallsSeen(w http.ResponseWriter, r *http.Request, m Module) {
	if err := m.MarkCallsSeen(); err != nil {
		writeJSON(w, http.StatusInternalServerError, errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, struct{}{})
}

func (s *Server) handleCallLogDelete(w http.ResponseWriter, r *http.Request, m Module) {
	id, err := strconv.ParseUint(r.PathValue("cid"), 10, 64)
	if err != nil {
		writeJSON(w, http.StatusBadRequest, errorBody{"call id must be a number"})
		return
	}
	if err := m.DeleteCallLog(id); err != nil {
		writeJSON(w, callStatus(err), errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, struct{}{})
}

// handleAudio returns how far the call sound is; ?refresh=1 reads it again.
func (s *Server) handleAudio(w http.ResponseWriter, r *http.Request, m Module) {
	st, err := m.AudioStatus(r.Context(), r.URL.Query().Get("refresh") != "")
	if err != nil {
		writeJSON(w, callStatus(err), errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, st)
}

type audioSetupRequest struct {
	Steps   []string `json:"steps"`   // empty: every offered step
	Confirm bool     `json:"confirm"` // needed for risky steps
}

type audioSetupResponse struct {
	Audio   voice.Status `json:"audio"`
	Restart bool         `json:"restart_needed,omitempty"`
	Error   string       `json:"error,omitempty"`
	Confirm []voice.Step `json:"confirm,omitempty"` // risky steps to confirm (409)
}

// handleAudioSetup sends the one-time call-audio steps the user approved.
func (s *Server) handleAudioSetup(w http.ResponseWriter, r *http.Request, m Module) {
	var req audioSetupRequest
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 4<<10)).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, errorBody{`body must be {"steps": [...], "confirm": true}`})
		return
	}
	st, restart, err := m.AudioSetup(r.Context(), req.Steps, req.Confirm)
	var ec *voice.ErrConfirm
	var es *voice.ErrStep
	switch {
	case errors.As(err, &ec):
		writeJSON(w, http.StatusConflict, audioSetupResponse{Audio: st, Error: err.Error(), Confirm: ec.Steps})
	case errors.As(err, &es):
		writeJSON(w, http.StatusBadRequest, audioSetupResponse{Audio: st, Error: err.Error()})
	case err != nil:
		writeJSON(w, callStatus(err), audioSetupResponse{Audio: st, Restart: restart, Error: err.Error()})
	default:
		writeJSON(w, http.StatusOK, audioSetupResponse{Audio: st, Restart: restart})
	}
}

type sdpMessage struct {
	Type string `json:"type"`
	SDP  string `json:"sdp"`
}

// handleSound answers the page's WebRTC offer for the call sound.
func (s *Server) handleSound(w http.ResponseWriter, r *http.Request, m Module) {
	var req sdpMessage
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 64<<10)).Decode(&req); err != nil || req.Type != "offer" {
		writeJSON(w, http.StatusBadRequest, errorBody{`body must be {"type": "offer", "sdp": "..."}`})
		return
	}
	answer, err := m.OpenSound(r.Context(), req.SDP)
	if err != nil {
		status := http.StatusBadGateway
		if errors.Is(err, media.ErrBadOffer) {
			status = http.StatusBadRequest
		}
		writeJSON(w, status, errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, sdpMessage{Type: "answer", SDP: answer})
}

func (s *Server) handleSoundClose(w http.ResponseWriter, r *http.Request, m Module) {
	m.CloseSound()
	writeJSON(w, http.StatusOK, struct{}{})
}

// handleSoundCards lists this computer's sound cards.
func (s *Server) handleSoundCards(w http.ResponseWriter, r *http.Request) {
	cards, err := media.Cards()
	if err != nil {
		writeJSON(w, http.StatusInternalServerError, errorBody{err.Error()})
		return
	}
	if cards == nil {
		cards = []media.Card{}
	}
	writeJSON(w, http.StatusOK, cards)
}

// ---------------------------------------------------------------- features

func featureStatus(err error) int {
	var nf profile.ErrNoFeature
	switch {
	case errors.As(err, &nf), errors.Is(err, device.ErrNoProfile):
		return http.StatusNotFound
	case errors.Is(err, device.ErrBadRequest):
		return http.StatusBadRequest
	}
	return smsStatus(err)
}

func (s *Server) handleFeatures(w http.ResponseWriter, r *http.Request, m Module) {
	writeJSON(w, http.StatusOK, m.Features())
}

func (s *Server) handleFeatureQuery(w http.ResponseWriter, r *http.Request, m Module) {
	res, err := m.QueryFeature(r.Context(), r.PathValue("name"))
	if err != nil {
		writeJSON(w, featureStatus(err), errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, res)
}

type featureSetRequest struct {
	Variant string         `json:"variant"`
	Params  map[string]any `json:"params"`
	Force   bool           `json:"force"`
}

type featureSetResponse struct {
	device.SetResult
	Error string         `json:"error,omitempty"`
	Guard *guardResponse `json:"guard,omitempty"`
}

func (s *Server) handleFeatureSet(w http.ResponseWriter, r *http.Request, m Module) {
	if !requireJSON(w, r) {
		return
	}
	var req featureSetRequest
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 16<<10)).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, errorBody{"bad JSON: " + err.Error()})
		return
	}
	res, err := m.SetFeature(r.Context(), r.PathValue("name"), req.Variant, req.Params, req.Force)
	out := featureSetResponse{SetResult: res}
	if out.Responses == nil {
		out.Responses = []at.Response{}
	}
	status := http.StatusOK
	var ge *device.GuardError
	switch {
	case err == nil:
	case errors.As(err, &ge):
		out.Guard = &guardResponse{Level: ge.Level.String(), Reason: ge.Reason}
		out.Error = ge.Error()
		status = http.StatusConflict
		if ge.Level == guard.Block {
			status = http.StatusForbidden
		}
	default:
		out.Error = err.Error()
		status = featureStatus(err)
	}
	writeJSON(w, status, out)
}

// ---------------------------------------------------------------- setup

func (s *Server) handleSetup(w http.ResponseWriter, r *http.Request, m Module) {
	if r.URL.Query().Get("refresh") != "" {
		writeJSON(w, http.StatusOK, m.CheckSetup(r.Context()))
		return
	}
	writeJSON(w, http.StatusOK, m.SetupReport())
}

type applyRequest struct {
	Items  []string          `json:"items"`
	Inputs map[string]string `json:"inputs"`
	Force  bool              `json:"force"`
}

type applyResponse struct {
	Error   string            `json:"error,omitempty"`
	Confirm []setup.Confirm   `json:"confirm,omitempty"`
	Input   *setup.NeedsInput `json:"input,omitempty"`
	Report  *setup.Report     `json:"report,omitempty"`
}

func (s *Server) handleSetupApply(w http.ResponseWriter, r *http.Request, m Module) {
	if !requireJSON(w, r) {
		return
	}
	var req applyRequest
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 16<<10)).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, applyResponse{Error: "bad JSON: " + err.Error()})
		return
	}
	if len(req.Items) == 0 {
		writeJSON(w, http.StatusBadRequest, applyResponse{Error: "items is empty"})
		return
	}
	err := m.ApplySetup(req.Items, req.Inputs, req.Force)
	var nc *setup.NeedsConfirm
	var ni *setup.NeedsInput
	switch {
	case errors.As(err, &ni):
		writeJSON(w, http.StatusUnprocessableEntity, applyResponse{Error: err.Error(), Input: ni})
	case err == nil:
		rep := m.SetupReport()
		writeJSON(w, http.StatusAccepted, applyResponse{Report: &rep})
	case errors.As(err, &nc):
		writeJSON(w, http.StatusConflict, applyResponse{Error: err.Error(), Confirm: nc.Items})
	case errors.Is(err, setup.ErrApplying):
		writeJSON(w, http.StatusConflict, applyResponse{Error: err.Error()})
	case errors.Is(err, setup.ErrNotConnected):
		writeJSON(w, http.StatusServiceUnavailable, applyResponse{Error: err.Error()})
	default:
		writeJSON(w, http.StatusBadRequest, applyResponse{Error: err.Error()})
	}
}

type dismissRequest struct {
	Item string `json:"item"`
	Hide *bool  `json:"hide"` // default true
}

func (s *Server) handleSetupDismiss(w http.ResponseWriter, r *http.Request, m Module) {
	if !requireJSON(w, r) {
		return
	}
	var req dismissRequest
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 4<<10)).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, errorBody{"bad JSON: " + err.Error()})
		return
	}
	if req.Item == "" || len(req.Item) > 64 {
		writeJSON(w, http.StatusBadRequest, errorBody{"item is required"})
		return
	}
	hide := req.Hide == nil || *req.Hide
	rep, err := m.DismissSetup(req.Item, hide)
	if err != nil {
		writeJSON(w, http.StatusInternalServerError, errorBody{err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, rep)
}
