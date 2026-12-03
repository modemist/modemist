package device

import (
	"context"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/fakemodem"
	"github.com/modemist/modemist/internal/media"
	"github.com/pion/webrtc/v4"
	pmedia "github.com/pion/webrtc/v4/pkg/media"
)

// page is a Go WebRTC peer standing in for the browser.
type page struct {
	pc    *webrtc.PeerConnection
	mic   *webrtc.TrackLocalStaticSample
	heard chan int16
}

func newPage(t *testing.T) *page {
	me := &webrtc.MediaEngine{}
	me.RegisterDefaultCodecs()
	se := webrtc.SettingEngine{}
	se.SetIncludeLoopbackCandidate(true)
	se.SetNetworkTypes([]webrtc.NetworkType{webrtc.NetworkTypeUDP4})
	pc, err := webrtc.NewAPI(webrtc.WithMediaEngine(me), webrtc.WithSettingEngine(se)).NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	p := &page{pc: pc, heard: make(chan int16, 4000)}
	p.mic, _ = webrtc.NewTrackLocalStaticSample(webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypePCMU, ClockRate: 8000}, "mic", "page")
	pc.AddTrack(p.mic)
	pc.OnTrack(func(tr *webrtc.TrackRemote, _ *webrtc.RTPReceiver) {
		for {
			pkt, _, err := tr.ReadRTP()
			if err != nil {
				return
			}
			for _, s := range media.DecodeULaw(nil, pkt.Payload) {
				select {
				case p.heard <- s:
				default:
				}
			}
		}
	})
	t.Cleanup(func() { pc.Close() })
	return p
}

func (p *page) offer(t *testing.T) string {
	o, _ := p.pc.CreateOffer(nil)
	g := webrtc.GatheringCompletePromise(p.pc)
	p.pc.SetLocalDescription(o)
	<-g
	return p.pc.LocalDescription().SDP
}

func (p *page) speak(ctx context.Context) {
	frame := make([]int16, media.FrameSamples)
	for i := range frame {
		frame[i] = 8000
	}
	data := media.EncodeULaw(nil, frame)
	tick := time.NewTicker(20 * time.Millisecond)
	defer tick.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
			p.mic.WriteSample(pmedia.Sample{Data: data, Duration: 20 * time.Millisecond})
		}
	}
}

func TestSoundFollowsTheCall(t *testing.T) {
	m, fo, stop := startManagerWith(t, Config{SoundSource: media.Loopback{Delay: 40 * time.Millisecond}})
	defer stop()
	waitState(t, m, func(s State) bool { return s.Connected && s.Ready }, "connected")
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	p := newPage(t)
	answer, err := m.OpenSound(ctx, p.offer(t))
	if err != nil {
		t.Fatal(err)
	}
	if err := p.pc.SetRemoteDescription(webrtc.SessionDescription{Type: webrtc.SDPTypeAnswer, SDP: answer}); err != nil {
		t.Fatal(err)
	}
	go p.speak(ctx)
	if si := m.SoundInfo(); !si.Connected || si.Stats.Attached {
		t.Fatalf("before the call: %+v", si)
	}

	fo.modem.SetAutoAnswer(200 * time.Millisecond)
	if _, err := m.Dial(ctx, "10086"); err != nil {
		t.Fatal(err)
	}
	waitCall(t, m, status(CallActive), "active")
	for loud := false; !loud; {
		select {
		case v := <-p.heard:
			loud = v > 6000 // our own voice came back through the "module"
		case <-ctx.Done():
			t.Fatalf("no sound during the call: %+v", m.SoundInfo())
		}
	}
	if _, err := m.Hangup(ctx); err != nil {
		t.Fatal(err)
	}
	waitCall(t, m, status(CallIdle), "idle")
	deadline := time.Now().Add(3 * time.Second)
	for m.SoundInfo().Stats.Attached {
		if time.Now().After(deadline) {
			t.Fatal("sound still attached after the call")
		}
		time.Sleep(50 * time.Millisecond)
	}
	m.CloseSound()
	if m.SoundInfo().Connected {
		t.Fatal("still connected after CloseSound")
	}
}

// startManagerWith runs a manager with cfg against a fresh fake modem.
func startManagerWith(t *testing.T, cfg Config) (*Manager, *fakeOpener, func()) {
	t.Helper()
	fo := &fakeOpener{modem: fakemodem.New()}
	cfg.Open, cfg.PollInterval, cfg.CmdTimeout, cfg.RetryMax = fo.open, 200*time.Millisecond, time.Second, 200*time.Millisecond
	m := NewManager(cfg)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { m.Run(ctx); close(done) }()
	return m, fo, func() {
		cancel()
		fo.unplug()
		<-done
	}
}
