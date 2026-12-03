package media

import (
	"context"
	"math"
	"net"
	"strings"
	"testing"
	"time"

	"github.com/pion/webrtc/v4"
	pmedia "github.com/pion/webrtc/v4/pkg/media"
)

func TestULaw(t *testing.T) {
	// G.711 reference points
	for s, b := range map[int16]byte{0: 0xFF, -1: 0x7F, 32767: 0x80, -32768: 0x00} {
		if got := ulawEncode(s); got != b {
			t.Errorf("encode %d: %#x, want %#x", s, got, b)
		}
	}
	for _, s := range []int16{0, 100, -100, 1000, -1000, 8000, -8000, 30000, -30000} {
		back := ulawDecode(ulawEncode(s))
		if d := math.Abs(float64(back) - float64(s)); d > math.Abs(float64(s))/16+16 {
			t.Errorf("%d -> %d", s, back)
		}
	}
}

func TestLoopbackDelaysAndPaces(t *testing.T) {
	ep, _ := Loopback{Delay: 60 * time.Millisecond}.Open(context.Background())
	defer ep.Close()
	frame := make([]int16, FrameSamples)
	for i := range frame {
		frame[i] = 1234
	}
	ep.WriteFrame(frame)
	ep.WriteFrame(frame)
	ep.WriteFrame(frame)
	buf := make([]int16, FrameSamples)
	start := time.Now()
	if err := ep.ReadFrame(context.Background(), buf); err != nil || buf[0] != 1234 {
		t.Fatalf("first frame %d %v", buf[0], err)
	}
	for i := 0; i < 4; i++ {
		ep.ReadFrame(context.Background(), buf)
	}
	if d := time.Since(start); d < 70*time.Millisecond {
		t.Fatalf("5 frames in %v: not paced", d)
	}
	if buf[0] != 0 {
		t.Fatalf("queue should be empty: %d", buf[0])
	}
}

// TestSessionLoopback: a Go peer plays the page: it sends a tone as PCMU,
// the session hands it to a loopback endpoint and the peer hears it back.
func TestSessionLoopback(t *testing.T) {
	api, err := NewAPI()
	if err != nil {
		t.Fatal(err)
	}
	// the "page"
	me := &webrtc.MediaEngine{}
	if err := me.RegisterDefaultCodecs(); err != nil {
		t.Fatal(err)
	}
	se := webrtc.SettingEngine{}
	se.SetIncludeLoopbackCandidate(true)
	se.SetNetworkTypes([]webrtc.NetworkType{webrtc.NetworkTypeUDP4})
	page, err := webrtc.NewAPI(webrtc.WithMediaEngine(me), webrtc.WithSettingEngine(se)).NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	defer page.Close()
	mic, _ := webrtc.NewTrackLocalStaticSample(webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypePCMU, ClockRate: 8000}, "mic", "page")
	if _, err := page.AddTrack(mic); err != nil {
		t.Fatal(err)
	}
	heard := make(chan int16, 1000)
	page.OnTrack(func(tr *webrtc.TrackRemote, _ *webrtc.RTPReceiver) {
		for {
			pkt, _, err := tr.ReadRTP()
			if err != nil {
				return
			}
			for _, b := range pkt.Payload {
				select {
				case heard <- ulawDecode(b):
				default:
				}
			}
		}
	})
	offer, _ := page.CreateOffer(nil)
	gathered := webrtc.GatheringCompletePromise(page)
	page.SetLocalDescription(offer)
	<-gathered

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	s, answer, err := api.Answer(ctx, page.LocalDescription().SDP)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := page.SetRemoteDescription(webrtc.SessionDescription{Type: webrtc.SDPTypeAnswer, SDP: answer}); err != nil {
		t.Fatal(err)
	}
	ep, _ := Loopback{Delay: 40 * time.Millisecond}.Open(ctx)
	s.Attach(ep, "loopback")

	// the page speaks: a loud constant level, 20 ms at a time
	go func() {
		frame := make([]int16, FrameSamples)
		for i := range frame {
			frame[i] = 8000
		}
		data := EncodeULaw(nil, frame)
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
	for {
		select {
		case v := <-heard:
			if v > 6000 {
				st := s.Stats()
				if st.Up == 0 || st.Down == 0 || !st.Attached {
					t.Fatalf("stats %+v", st)
				}
				return // our own voice came back
			}
		case <-ctx.Done():
			t.Fatalf("never heard the loopback; stats %+v", s.Stats())
		}
	}
}

func TestAnswerRefusesNonsense(t *testing.T) {
	api, _ := NewAPI()
	if _, _, err := api.Answer(context.Background(), "v=0\r\n"); err == nil {
		t.Fatal("accepted an offer without audio")
	}
}

func TestCards(t *testing.T) {
	cards, err := Cards()
	if err != nil {
		t.Fatal(err)
	}
	for _, c := range cards {
		t.Logf("%+v", c)
		if c.ID == "" || (c.Inputs == 0 && c.Outputs == 0) {
			t.Errorf("odd card %+v", c)
		}
	}
	if v, p, ok := usbIDs("RM500Q-GL:2C7C:0800"); !ok || v != 0x2c7c || p != 0x0800 {
		t.Fatal(v, p, ok)
	}
	if _, err := (HostCard{VID: 0x2c7c, PID: 0x0800}).Find(); err == nil {
		t.Log("an RM500Q sound card is plugged in")
	}
}

func TestAnswerUsesOnlyGivenAddresses(t *testing.T) {
	api, err := NewAPI(Options{IPs: []net.IP{net.IPv4(127, 0, 0, 1)}})
	if err != nil {
		t.Fatal(err)
	}
	page, _ := webrtc.NewPeerConnection(webrtc.Configuration{})
	defer page.Close()
	page.AddTransceiverFromKind(webrtc.RTPCodecTypeAudio)
	offer, _ := page.CreateOffer(nil)
	page.SetLocalDescription(offer)
	s, answer, err := api.Answer(context.Background(), page.LocalDescription().SDP)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	for _, l := range strings.Split(answer, "\n") {
		if strings.HasPrefix(l, "a=candidate:") && !strings.Contains(l, " 127.0.0.1 ") {
			t.Fatalf("candidate outside the allowed address: %s", l)
		}
	}
	if !strings.Contains(answer, " 127.0.0.1 ") {
		t.Fatal("no candidate on the allowed address")
	}
}

func TestStreamOverTCP(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	// the "module program": echoes what it gets
	go func() {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		defer c.Close()
		buf := make([]byte, 4096)
		for {
			n, err := c.Read(buf)
			if err != nil {
				return
			}
			c.Write(buf[:n])
		}
	}()
	src, err := StreamAt("tcp://" + ln.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	ep, err := src.Open(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer ep.Close()
	frame := make([]int16, FrameSamples)
	for i := range frame {
		frame[i] = int16(i * 100)
	}
	ep.WriteFrame(frame)
	got := make([]int16, FrameSamples)
	if err := ep.ReadFrame(ctx, got); err != nil {
		t.Fatal(err)
	}
	if got[0] != 0 || got[159] != 15900 {
		t.Fatalf("got %d … %d", got[0], got[159])
	}
	for _, bad := range []string{"udp://x", "relative/path", "tcp://nohost"} {
		if _, err := StreamAt(bad); err == nil {
			t.Errorf("accepted %q", bad)
		}
	}
}
