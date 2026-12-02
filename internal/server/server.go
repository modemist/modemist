// Package server is the HTTP API the web UI talks to.
//
//	GET  /api/v1/state   current module state (JSON)
//	POST /api/v1/at      run one AT command: {"cmd", "timeout_ms", "force", "text"}
//	GET  /api/v1/events  Server-Sent Events: "state" and "urc"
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
	"strings"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/guard"
)

// Backend is what the server needs from the device manager.
type Backend interface {
	State() device.State
	Subscribe() (<-chan device.Event, func())
	Exec(ctx context.Context, cmd string, timeout time.Duration, force bool, text string) (at.Response, error)
}

// Server serves the API and the UI.
type Server struct {
	b         Backend
	ui        fs.FS
	keepalive time.Duration
}

// New returns an http.Handler. ui holds the web UI files (index.html at
// its root); it may be nil.
func New(b Backend, ui fs.FS) http.Handler {
	s := &Server{b: b, ui: ui, keepalive: 15 * time.Second}
	mux := http.NewServeMux()
	mux.HandleFunc("GET /api/v1/state", s.handleState)
	mux.HandleFunc("POST /api/v1/at", s.handleAT)
	mux.HandleFunc("GET /api/v1/events", s.handleEvents)
	if ui != nil {
		mux.Handle("GET /", http.FileServerFS(ui))
	}
	return guardLocal(mux)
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

func guardLocal(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !isLoopbackHost(r.Host) {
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

func (s *Server) handleState(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, http.StatusOK, s.b.State())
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

func (s *Server) handleAT(w http.ResponseWriter, r *http.Request) {
	if ct := r.Header.Get("Content-Type"); !strings.HasPrefix(ct, "application/json") {
		// A JSON content type cannot be sent cross-site without a CORS
		// preflight, which we never approve.
		http.Error(w, "content type must be application/json", http.StatusUnsupportedMediaType)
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

	res, err := s.b.Exec(r.Context(), req.Cmd, timeout, req.Force, req.Text)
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

	send := func(ev device.Event) bool {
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
	st := s.b.State()
	if !send(device.Event{Type: "state", State: &st, Time: time.Now()}) {
		return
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
