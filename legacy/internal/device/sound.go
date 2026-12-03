package device

import (
	"context"
	"errors"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/media"
	"github.com/modemist/modemist/internal/voice"
)

// Sound is the page's sound connection for this module.
type Sound struct {
	Connected bool         `json:"connected"` // a page holds a sound connection
	Stats     *media.Stats `json:"stats,omitempty"`
	Error     string       `json:"error,omitempty"` // why the call's sound could not be connected
	// Module: the copy of Modemist inside the module that carries the
	// sound (the page talks to it directly); empty when this copy does.
	Module string `json:"module,omitempty"`
}

type soundState struct {
	mu   sync.Mutex
	sync sync.Mutex // one syncSound at a time
	api  *media.API
	sess *media.Session
	err  string
}

var errNoMedia = errors.New("call sound is off")

// OpenSound answers the page's WebRTC offer; a connection already open for
// this module is replaced. While a call is answered, its sound flows.
func (m *Manager) OpenSound(ctx context.Context, offer string) (string, error) {
	if m.cfg.NoCalls {
		return "", errNoMedia
	}
	if base, id, ok := m.soundRelay(ctx); ok {
		m.CloseSound() // a connection of our own is replaced too
		var ans struct {
			SDP string `json:"sdp"`
		}
		err := m.relayCall(ctx, "POST", base+"/api/v1/modules/"+id+"/calls/sound", map[string]string{"type": "offer", "sdp": offer}, &ans)
		return ans.SDP, err
	}
	m.sound.mu.Lock()
	if m.sound.api == nil {
		api, err := media.NewAPI(media.Options{IPs: m.cfg.SoundIPs})
		if err != nil {
			m.sound.mu.Unlock()
			return "", err
		}
		m.sound.api = api
	}
	api := m.sound.api
	m.sound.mu.Unlock()

	sess, answer, err := api.Answer(ctx, offer)
	if err != nil {
		return "", err
	}
	m.sound.mu.Lock()
	old := m.sound.sess
	m.sound.sess, m.sound.err = sess, ""
	m.sound.mu.Unlock()
	if old != nil {
		old.Close()
	}
	go func() {
		<-sess.Done()
		m.sound.mu.Lock()
		if m.sound.sess == sess {
			m.sound.sess = nil
		}
		m.sound.mu.Unlock()
	}()
	m.syncSound()
	return answer, nil
}

// CloseSound ends the page's sound connection.
func (m *Manager) CloseSound() {
	if base, id, ok := m.soundRelayKnown(); ok {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		m.relayCall(ctx, "DELETE", base+"/api/v1/modules/"+id+"/calls/sound", nil, nil)
		cancel()
	}
	m.sound.mu.Lock()
	sess := m.sound.sess
	m.sound.sess = nil
	m.sound.mu.Unlock()
	if sess != nil {
		sess.Close()
	}
}

// SoundInfo reports the sound connection.
func (m *Manager) SoundInfo() Sound {
	if base, id, ok := m.soundRelayKnown(); ok {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		var c struct {
			Sound Sound `json:"sound"`
		}
		if err := m.relayCall(ctx, "GET", base+"/api/v1/modules/"+id+"/calls", nil, &c); err != nil {
			return Sound{Error: err.Error(), Module: base}
		}
		c.Sound.Module = base
		return c.Sound
	}
	m.sound.mu.Lock()
	defer m.sound.mu.Unlock()
	out := Sound{Error: m.sound.err}
	if m.sound.sess != nil {
		st := m.sound.sess.Stats()
		out.Connected, out.Stats = true, &st
	}
	return out
}

// soundSource is what carries this module's call sound on this computer.
func (m *Manager) soundSource() (media.Source, error) {
	if m.cfg.SoundSource != nil {
		return m.cfg.SoundSource, nil
	}
	m.callMu.Lock()
	audio := m.audio
	m.callMu.Unlock()
	if audio.State != voice.StateModuleReady {
		why := audio.Reason
		if why == "" {
			why = audio.State
		}
		return nil, errors.New("the module's call audio is not ready: " + why)
	}
	switch audio.Template {
	case "uac_at", "root_uac_route":
		d := m.State().Device
		if d == nil {
			return nil, ErrNotConnected
		}
		return media.HostCard{VID: int(d.VID), PID: int(d.PID)}, nil
	}
	return nil, media.ErrNoSource
}

// syncSound attaches the call's sound while a call is answered and a page
// is connected, and detaches it otherwise.
func (m *Manager) syncSound() {
	m.sound.sync.Lock()
	defer m.sound.sync.Unlock()
	m.sound.mu.Lock()
	sess := m.sound.sess
	m.sound.mu.Unlock()
	if sess == nil {
		return
	}
	active := m.callSnapshot().Status == CallActive
	attached := sess.Stats().Attached
	switch {
	case active && !attached:
		src, err := m.soundSource()
		var ep media.Endpoint
		if err == nil {
			ep, err = src.Open(context.Background())
		}
		m.sound.mu.Lock()
		if err != nil {
			m.sound.err = err.Error()
		} else {
			m.sound.err = ""
		}
		m.sound.mu.Unlock()
		if err != nil {
			m.cfg.Logf("sound: %v", err)
			return
		}
		sess.Attach(ep, src.Name())
	case !active && attached:
		sess.Detach()
	}
}

// soundRelayKnown is the module's copy as last found (no new search).
func (m *Manager) soundRelayKnown() (base, id string, ok bool) {
	m.relay.mu.Lock()
	defer m.relay.mu.Unlock()
	return m.relay.base, m.relay.id, m.relay.base != ""
}
