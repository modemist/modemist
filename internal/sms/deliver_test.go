package sms

import (
	"strings"
	"testing"
	"time"
)

func TestEncodeDeliverRoundTrip(t *testing.T) {
	when := time.Date(2026, 12, 2, 18, 30, 5, 0, time.FixedZone("CST", 8*3600))
	long := strings.Repeat("您的流量余额为 1.2 GB，", 6) // > 70 UCS2 characters: 2 parts
	pdus, err := EncodeDeliver(DeliverOptions{Sender: "10086", Text: long, Time: when, ConcatReference: 7})
	if err != nil {
		t.Fatal(err)
	}
	if len(pdus) != 2 {
		t.Fatalf("parts %d", len(pdus))
	}
	var parts []Message
	for _, p := range pdus {
		m, err := DecodeHexPDU(p)
		if err != nil {
			t.Fatal(err)
		}
		if m.Type != MessageDeliver || m.Peer.Value != "10086" || !m.ServiceCenterTime.Time.Equal(when) || m.ServiceCenterTime.OffsetMinutes != 480 {
			t.Fatalf("%+v", m)
		}
		parts = append(parts, m)
	}
	whole, err := Reassemble([]Message{parts[1], parts[0]})
	if err != nil || whole.Message.Text != long {
		t.Fatalf("%q %v", whole.Message.Text, err)
	}

	short, _ := EncodeDeliver(DeliverOptions{Sender: "+8613800138000", Text: "Hello", Time: when.In(time.FixedZone("W", -5*3600))})
	m, err := DecodeHexPDU(short[0])
	if err != nil || m.Text != "Hello" || m.Alphabet != AlphabetGSM7 || m.ServiceCenterTime.OffsetMinutes != -300 {
		t.Fatalf("%+v %v", m, err)
	}
}
