package hub_test

import (
	"context"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/pion/webrtc/v4"
	pmedia "github.com/pion/webrtc/v4/pkg/media"

	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/fakeusb"
	"github.com/modemist/modemist/internal/hostnet"
	"github.com/modemist/modemist/internal/hub"
	"github.com/modemist/modemist/internal/media"
	"github.com/modemist/modemist/internal/server"
	"github.com/modemist/modemist/internal/setup"
)

func run(t *testing.T, mcfg device.Config, imei string) (*hub.Hub, *hub.Module) {
	t.Helper()
	bus := fakeusb.New()
	fm := fakeusb.WithIMEI(imei)
	fm.SetAutoAnswer(200 * time.Millisecond)
	bus.Plug(fm)
	mac, _ := setup.HostByKind("macos")
	mcfg.PollInterval, mcfg.CmdTimeout = 200*time.Millisecond, time.Second
	h := hub.New(hub.Config{
		Scanner: bus, ScanInterval: 30 * time.Millisecond, CmdTimeout: time.Second, RetryMax: 100 * time.Millisecond,
		Manager: mcfg,
		Setup: setup.Options{Host: mac, RegisterWait: time.Nanosecond, IMSWait: time.Nanosecond, DataWait: time.Nanosecond,
			NICs: func(device.Info) ([]hostnet.NIC, error) { return nil, hostnet.ErrUnsupported }},
	})
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { h.Run(ctx); close(done) }()
	t.Cleanup(func() { cancel(); <-done })
	id := hub.ModuleID("imei:" + imei)
	deadline := time.Now().Add(5 * time.Second)
	for {
		if m, ok := h.Module(id); ok && m.Connected() && m.State().Ready {
			return h, m
		}
		if time.Now().After(deadline) {
			t.Fatal("module did not come up")
		}
		time.Sleep(50 * time.Millisecond)
	}
}

// TestSoundRelayedToTheModule: the copy on the computer passes the page's
// offer to the copy inside the module, which carries the sound itself.
func TestSoundRelayedToTheModule(t *testing.T) {
	const imei = "860000000000005"
	inside, insideMod := run(t, device.Config{SoundSource: media.Loopback{Delay: 40 * time.Millisecond}, NoSoundRelay: true}, imei)
	ts := httptest.NewServer(server.New(server.FromHub(inside), nil))
	defer ts.Close()
	_, computerMod := run(t, device.Config{ModuleBackend: ts.URL}, imei)

	// the page
	me := &webrtc.MediaEngine{}
	me.RegisterDefaultCodecs()
	se := webrtc.SettingEngine{}
	se.SetIncludeLoopbackCandidate(true)
	se.SetNetworkTypes([]webrtc.NetworkType{webrtc.NetworkTypeUDP4})
	pc, _ := webrtc.NewAPI(webrtc.WithMediaEngine(me), webrtc.WithSettingEngine(se)).NewPeerConnection(webrtc.Configuration{})
	defer pc.Close()
	mic, _ := webrtc.NewTrackLocalStaticSample(webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypePCMU, ClockRate: 8000}, "mic", "page")
	pc.AddTrack(mic)
	loud := make(chan struct{}, 1)
	pc.OnTrack(func(tr *webrtc.TrackRemote, _ *webrtc.RTPReceiver) {
		for {
			pkt, _, err := tr.ReadRTP()
			if err != nil {
				return
			}
			for _, s := range media.DecodeULaw(nil, pkt.Payload) {
				if s > 6000 {
					select {
					case loud <- struct{}{}:
					default:
					}
				}
			}
		}
	})
	offer, _ := pc.CreateOffer(nil)
	g := webrtc.GatheringCompletePromise(pc)
	pc.SetLocalDescription(offer)
	<-g

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	answer, err := computerMod.OpenSound(ctx, pc.LocalDescription().SDP)
	if err != nil {
		t.Fatal(err)
	}
	if err := pc.SetRemoteDescription(webrtc.SessionDescription{Type: webrtc.SDPTypeAnswer, SDP: answer}); err != nil {
		t.Fatal(err)
	}
	if si := computerMod.SoundInfo(); si.Module != ts.URL || !si.Connected {
		t.Fatalf("the computer copy should report the module's connection: %+v", si)
	}
	if !insideMod.SoundInfo().Connected {
		t.Fatal("the module copy holds no connection")
	}
	go func() { // the page speaks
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
				mic.WriteSample(pmedia.Sample{Data: data, Duration: 20 * time.Millisecond})
			}
		}
	}()
	// a call answered on the module (the copy inside sees it on its own port)
	if _, err := insideMod.Dial(ctx, "10086"); err != nil {
		t.Fatal(err)
	}
	select {
	case <-loud:
	case <-ctx.Done():
		t.Fatalf("no sound through the module copy: %+v", insideMod.SoundInfo())
	}
	computerMod.CloseSound()
	deadline := time.Now().Add(3 * time.Second)
	for insideMod.SoundInfo().Connected {
		if time.Now().After(deadline) {
			t.Fatal("closing on the computer did not close the module's connection")
		}
		time.Sleep(50 * time.Millisecond)
	}
}
