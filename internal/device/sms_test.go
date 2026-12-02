package device

import (
	"context"
	"strings"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/baseline"
	"github.com/modemist/modemist/internal/sms"
)

func waitBox(t *testing.T, m *Manager, cond func(SMSBox) bool, what string) SMSBox {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if b := m.SMS(); cond(b) {
			return b
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s; box %+v", what, m.SMS())
	return SMSBox{}
}

func TestSMSIncomingReadDelete(t *testing.T) {
	m, fo := newTestManager(t)
	waitBox(t, m, func(b SMSBox) bool { return b.Storage.Name == "ME" }, "sms ready")

	long := strings.Repeat("您本月套餐内流量已使用 80%，", 5)
	if err := fo.modem.DeliverSMS("10086", long); err != nil {
		t.Fatal(err)
	}
	b := waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 1 && b.Messages[0].Have == 2 }, "long sms")
	msg := b.Messages[0]
	if msg.Text != long || msg.Peer != "10086" || !msg.Unread || msg.Parts != 2 || msg.Direction != "in" || msg.Time == nil {
		t.Fatalf("%+v", msg)
	}
	if err := m.MarkSMSRead(msg.ID); err != nil {
		t.Fatal(err)
	}
	if m.SMS().Messages[0].Unread {
		t.Fatal("still unread")
	}
	// A refresh must not bring the unread mark back (the module already
	// marked it read when it was listed).
	m.kickSMS("")
	time.Sleep(300 * time.Millisecond)
	if m.SMS().Messages[0].Unread {
		t.Fatal("unread came back after refresh")
	}
	if err := m.DeleteSMS(context.Background(), msg.ID); err != nil {
		t.Fatal(err)
	}
	waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 0 && b.Storage.Used == 0 }, "deleted")
}

func TestSMSSendLong(t *testing.T) {
	m, fo := newTestManager(t)
	waitBox(t, m, func(b SMSBox) bool { return b.Storage.Name == "ME" }, "sms ready")
	text := strings.Repeat("测试长短信，", 15) // 90 UCS2 characters: 2 parts
	sent, err := m.SendSMS(context.Background(), "+8613800138000", text)
	if err != nil {
		t.Fatal(err)
	}
	if sent.Parts != 2 || sent.Direction != "out" {
		t.Fatalf("%+v", sent)
	}
	var parts []sms.Message
	for _, h := range fo.modem.Sent() {
		p, err := sms.DecodeHexPDU(h)
		if err != nil {
			t.Fatalf("module got a bad PDU %q: %v", h, err)
		}
		if p.Type != sms.MessageSubmit || p.Peer.Value != "+8613800138000" {
			t.Fatalf("%+v", p)
		}
		parts = append(parts, p)
	}
	whole, err := sms.Reassemble(parts)
	if err != nil || whole.Message.Text != text {
		t.Fatalf("%q %v", whole.Message.Text, err)
	}
	b := waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 1 }, "sent log")
	if b.Messages[0].ID != sent.ID {
		t.Fatalf("%+v", b.Messages)
	}
	if _, err := m.SendSMS(context.Background(), "not a number", "x"); err == nil {
		t.Fatal("bad number accepted")
	}
}

func TestBuildMessagesPartial(t *testing.T) {
	when := time.Date(2026, 12, 2, 9, 0, 0, 0, time.FixedZone("CST", 8*3600))
	pdus, err := sms.EncodeDeliver(sms.DeliverOptions{Sender: "95588", Text: strings.Repeat("账户变动提醒", 30), Time: when, ConcatReference: 9})
	if err != nil || len(pdus) < 3 {
		t.Fatal(len(pdus), err)
	}
	items := []listed{
		{storage: "ME", ListedPDU: baseline.ListedPDU{Index: 7, Stat: 0, PDU: pdus[2]}},
		{storage: "ME", ListedPDU: baseline.ListedPDU{Index: 5, Stat: 1, PDU: pdus[0]}},
		{storage: "ME", ListedPDU: baseline.ListedPDU{Index: 9, Stat: 1, PDU: "00ZZ"}},
	}
	got := buildMessages(items, map[string]bool{"ME:7": true})
	if len(got) != 2 {
		t.Fatalf("%+v", got)
	}
	var long, bad SMS
	for _, g := range got {
		if g.Error != "" {
			bad = g
		} else {
			long = g
		}
	}
	if long.ID != "ME:5" || long.Have != 2 || long.Parts != len(pdus) || !long.Unread || !strings.Contains(long.Text, "[…]") {
		t.Fatalf("%+v", long)
	}
	if bad.ID != "ME:9" || !strings.HasPrefix(bad.Error, "cannot decode") {
		t.Fatalf("%+v", bad)
	}
}
