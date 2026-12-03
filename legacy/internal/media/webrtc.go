package media

import (
	"context"
	"errors"
	"fmt"
	"net"
	"strings"
	"sync"
	"time"

	"github.com/pion/webrtc/v4"
	pmedia "github.com/pion/webrtc/v4/pkg/media"
)

// API builds WebRTC connections: PCMU 8 kHz only, IPv4 UDP on the given
// addresses only, answers fully gathered (no trickle). On a computer that
// is the loopback address (the page is served on 127.0.0.1, nothing listens
// on the network); inside a module it is the module's USB network address,
// where the iPad or computer it is plugged into reaches it.
type API struct{ api *webrtc.API }

// Options says where WebRTC may use addresses.
type Options struct {
	IPs []net.IP // none: loopback only
}

// NewAPI returns the WebRTC setup used for every module.
func NewAPI(opts ...Options) (*API, error) {
	var o Options
	if len(opts) > 0 {
		o = opts[0]
	}
	me := &webrtc.MediaEngine{}
	if err := me.RegisterCodec(webrtc.RTPCodecParameters{
		RTPCodecCapability: webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypePCMU, ClockRate: Rate, Channels: 1},
		PayloadType:        0,
	}, webrtc.RTPCodecTypeAudio); err != nil {
		return nil, err
	}
	se := webrtc.SettingEngine{}
	se.SetNetworkTypes([]webrtc.NetworkType{webrtc.NetworkTypeUDP4})
	allowed := o.IPs
	if len(allowed) == 0 {
		se.SetIncludeLoopbackCandidate(true)
		se.SetIPFilter(func(ip net.IP) bool { return ip.IsLoopback() })
	} else {
		for _, ip := range allowed {
			if ip.IsLoopback() {
				se.SetIncludeLoopbackCandidate(true)
			}
		}
		se.SetIPFilter(func(ip net.IP) bool {
			for _, a := range allowed {
				if a.Equal(ip) {
					return true
				}
			}
			return false
		})
	}
	return &API{api: webrtc.NewAPI(webrtc.WithMediaEngine(me), webrtc.WithSettingEngine(se))}, nil
}

// Session is the page's connection for one module. The module's Endpoint
// is attached while a call is answered; otherwise nothing flows.
type Session struct {
	pc    *webrtc.PeerConnection
	track *webrtc.TrackLocalStaticSample

	mu     sync.Mutex
	ep     Endpoint
	cancel context.CancelFunc // stops the downlink pump of ep
	stats  Stats
	closed bool
	done   chan struct{}
}

// Stats counts frames each way.
type Stats struct {
	State    string `json:"state"`       // the WebRTC connection state
	Attached bool   `json:"attached"`    // a call's sound is connected
	Down     int    `json:"frames_down"` // module -> page
	Up       int    `json:"frames_up"`   // page -> module
	Source   string `json:"source,omitempty"`
}

// ErrBadOffer: the page's offer cannot be used.
var ErrBadOffer = errors.New("bad WebRTC offer")

// Answer takes the page's SDP offer and returns the session and its
// answer. The offer must carry an audio section that can send and receive
// PCMU.
func (a *API) Answer(ctx context.Context, offer string) (*Session, string, error) {
	if len(offer) > 64<<10 || !strings.Contains(offer, "m=audio") {
		return nil, "", fmt.Errorf("%w: no audio section", ErrBadOffer)
	}
	pc, err := a.api.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		return nil, "", err
	}
	s := &Session{pc: pc, done: make(chan struct{}), stats: Stats{State: "new"}}
	fail := func(err error) (*Session, string, error) {
		pc.Close()
		return nil, "", err
	}
	s.track, err = webrtc.NewTrackLocalStaticSample(webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypePCMU, ClockRate: Rate, Channels: 1}, "audio", "modemist")
	if err != nil {
		return fail(err)
	}
	if _, err := pc.AddTrack(s.track); err != nil {
		return fail(err)
	}
	pc.OnTrack(s.onTrack)
	pc.OnConnectionStateChange(func(st webrtc.PeerConnectionState) {
		s.mu.Lock()
		s.stats.State = st.String()
		s.mu.Unlock()
		if st == webrtc.PeerConnectionStateFailed || st == webrtc.PeerConnectionStateClosed {
			go s.Close() // not from inside pion's callback
		}
	})
	if err := pc.SetRemoteDescription(webrtc.SessionDescription{Type: webrtc.SDPTypeOffer, SDP: offer}); err != nil {
		return fail(fmt.Errorf("%w: %v", ErrBadOffer, err))
	}
	ans, err := pc.CreateAnswer(nil)
	if err != nil {
		return fail(fmt.Errorf("%w: %v", ErrBadOffer, err))
	}
	gathered := webrtc.GatheringCompletePromise(pc)
	if err := pc.SetLocalDescription(ans); err != nil {
		return fail(err)
	}
	select {
	case <-gathered:
	case <-ctx.Done():
		return fail(ctx.Err())
	case <-time.After(5 * time.Second):
		return fail(errors.New("gathering WebRTC candidates took too long"))
	}
	return s, pc.LocalDescription().SDP, nil
}

// onTrack pumps the page's voice into the attached endpoint.
func (s *Session) onTrack(t *webrtc.TrackRemote, _ *webrtc.RTPReceiver) {
	if !strings.EqualFold(t.Codec().MimeType, webrtc.MimeTypePCMU) {
		return
	}
	var pcm []int16
	var pending []int16
	for {
		pkt, _, err := t.ReadRTP()
		if err != nil {
			return
		}
		if len(pkt.Payload) > 1600 {
			continue
		}
		pcm = DecodeULaw(pcm, pkt.Payload)
		pending = append(pending, pcm...)
		for len(pending) >= FrameSamples {
			s.mu.Lock()
			ep := s.ep
			if ep != nil {
				s.stats.Up++
			}
			s.mu.Unlock()
			if ep != nil {
				ep.WriteFrame(pending[:FrameSamples])
			}
			pending = pending[FrameSamples:]
		}
	}
}

// Attach connects a call's endpoint (replacing one already attached).
func (s *Session) Attach(ep Endpoint, source string) {
	ctx, cancel := context.WithCancel(context.Background())
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		cancel()
		ep.Close()
		return
	}
	old, oldCancel := s.ep, s.cancel
	s.ep, s.cancel = ep, cancel
	s.stats.Attached, s.stats.Source = true, source
	s.mu.Unlock()
	if oldCancel != nil {
		oldCancel()
		old.Close()
	}
	go s.downlink(ctx, ep)
}

// Detach disconnects the call's endpoint and closes it.
func (s *Session) Detach() {
	s.mu.Lock()
	ep, cancel := s.ep, s.cancel
	s.ep, s.cancel = nil, nil
	s.stats.Attached, s.stats.Source = false, ""
	s.mu.Unlock()
	if cancel != nil {
		cancel()
		ep.Close()
	}
}

func (s *Session) downlink(ctx context.Context, ep Endpoint) {
	buf := make([]int16, FrameSamples)
	var data []byte
	for {
		if err := ep.ReadFrame(ctx, buf); err != nil {
			return
		}
		data = EncodeULaw(data, buf)
		if err := s.track.WriteSample(pmedia.Sample{Data: append([]byte(nil), data...), Duration: 20 * time.Millisecond}); err != nil {
			return
		}
		s.mu.Lock()
		s.stats.Down++
		s.mu.Unlock()
	}
}

// Stats returns the counters.
func (s *Session) Stats() Stats {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.stats
}

// Done is closed when the session ends.
func (s *Session) Done() <-chan struct{} { return s.done }

// Close ends the session and detaches the endpoint.
func (s *Session) Close() {
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return
	}
	s.closed = true
	s.mu.Unlock()
	s.Detach()
	s.pc.Close()
	close(s.done)
}
