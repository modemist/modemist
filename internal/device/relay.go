package device

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/hostnet"
)

// ModuleID turns an IMEI (or another stable key) into the short id used in
// URLs, so the IMEI itself never appears there. The copy on the computer
// and the copy inside the module get the same id for the same module.
func ModuleID(key string) string {
	sum := sha256.Sum256([]byte(key))
	return hex.EncodeToString(sum[:4])
}

// ModulePort is where the copy inside a module listens on the module's USB
// network address.
const ModulePort = 7280

// relay is the copy of Modemist running inside this module, when there is
// one: it captures the call sound itself and answers the page's WebRTC
// offer, so the sound goes straight between page and module and the copy
// on the computer only passes the offer on (voice-call-plan §2.3.1).
type relay struct {
	mu      sync.Mutex
	base    string // http://192.168.225.1:7280
	id      string // the module's id there
	checked time.Time
	client  *http.Client
}

const relayRecheck = 30 * time.Second

// soundRelay finds the module's own copy: the configured address, or the
// first address of this computer's network interface for the module with
// its last number set to 1 (the module's side of an ECM / RNDIS link).
func (m *Manager) soundRelay(ctx context.Context) (base, id string, ok bool) {
	if m.cfg.NoSoundRelay || m.cfg.SoundSource != nil {
		return "", "", false
	}
	st := m.State()
	if st.Identity.IMEI == "" {
		return "", "", false
	}
	want := ModuleID("imei:" + st.Identity.IMEI)
	r := &m.relay
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.client == nil {
		r.client = &http.Client{Timeout: 3 * time.Second}
	}
	if time.Since(r.checked) < relayRecheck && r.id == want {
		return r.base, r.id, r.base != ""
	}
	r.checked, r.base, r.id = time.Now(), "", want
	var cands []string
	if m.cfg.ModuleBackend != "" {
		cands = append(cands, strings.TrimRight(m.cfg.ModuleBackend, "/"))
	} else if st.Device != nil {
		cands = append(cands, guessModuleURLs(*st.Device)...)
	}
	for _, base := range cands {
		if hasModule(ctx, r.client, base, want) {
			r.base = base
			m.cfg.Logf("sound: the module runs its own Modemist at %s; call sound goes there", base)
			return base, want, true
		}
	}
	return "", want, false
}

// guessModuleURLs: x.y.z.1 on each IPv4 network of the module's interface.
func guessModuleURLs(d Info) []string {
	var bus, addr int
	if _, err := fmt.Sscanf(d.Key, "%d.%d", &bus, &addr); err != nil {
		if d.VID == 0 {
			return nil
		}
		bus, addr = -1, -1
	}
	nics, err := hostnet.ForUSB(bus, addr, d.VID, d.PID)
	if err != nil {
		return nil
	}
	var out []string
	for _, n := range nics {
		for _, a := range n.IPv4 {
			ip := net.ParseIP(strings.SplitN(a, "/", 2)[0]).To4()
			if ip == nil {
				continue
			}
			ip[3] = 1
			out = append(out, fmt.Sprintf("http://%s:%d", ip, ModulePort))
		}
	}
	return out
}

// hasModule asks a copy of Modemist whether it serves the module with id.
func hasModule(ctx context.Context, c *http.Client, base, id string) bool {
	ctx, cancel := context.WithTimeout(ctx, 800*time.Millisecond)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, "GET", base+"/api/v1/modules", nil)
	if err != nil {
		return false
	}
	res, err := c.Do(req)
	if err != nil {
		return false
	}
	defer res.Body.Close()
	var l struct {
		Modules []struct {
			ID        string `json:"id"`
			Connected bool   `json:"connected"`
		} `json:"modules"`
	}
	if res.StatusCode != 200 || json.NewDecoder(io.LimitReader(res.Body, 1<<20)).Decode(&l) != nil {
		return false
	}
	for _, mod := range l.Modules {
		if mod.ID == id && mod.Connected {
			return true
		}
	}
	return false
}

// relayCall sends one request to the module's copy and decodes the answer.
func (m *Manager) relayCall(ctx context.Context, method, url string, body, out any) error {
	var rd io.Reader
	if body != nil {
		b, _ := json.Marshal(body)
		rd = bytes.NewReader(b)
	}
	req, err := http.NewRequestWithContext(ctx, method, url, rd)
	if err != nil {
		return err
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	m.relay.mu.Lock()
	c := m.relay.client
	m.relay.mu.Unlock()
	res, err := c.Do(req)
	if err != nil {
		m.forgetRelay()
		return err
	}
	defer res.Body.Close()
	data, _ := io.ReadAll(io.LimitReader(res.Body, 1<<20))
	if res.StatusCode != 200 {
		var e struct {
			Error string `json:"error"`
		}
		json.Unmarshal(data, &e)
		if e.Error == "" {
			e.Error = res.Status
		}
		return errors.New("the module's Modemist: " + e.Error)
	}
	if out != nil {
		return json.Unmarshal(data, out)
	}
	return nil
}

func (m *Manager) forgetRelay() {
	m.relay.mu.Lock()
	m.relay.checked = time.Time{}
	m.relay.mu.Unlock()
}
