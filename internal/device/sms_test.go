package device

import (
	"context"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/modemist/modemist/internal/sms"
	"github.com/modemist/modemist/internal/store"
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

func ready(t *testing.T, m *Manager) {
	t.Helper()
	waitBox(t, m, func(b SMSBox) bool { return b.Storage.Name == "ME" && b.SIM != "" }, "sms ready")
}

func TestSMSIncomingReadDelete(t *testing.T) {
	m, fo := newTestManager(t)
	ready(t, m)
	long := strings.Repeat("您本月套餐内流量已使用 80%，", 5)
	if err := fo.modem.DeliverSMS("10086", long); err != nil {
		t.Fatal(err)
	}
	b := waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 1 && b.Messages[0].Have == 2 }, "long sms")
	msg := b.Messages[0]
	if msg.Text != long || msg.Peer != "10086" || !msg.Unread || msg.Parts != 2 || !msg.InModule ||
		len(msg.Locations) != 2 || msg.Direction != "in" || msg.Time == nil || b.SIM != "iccid:89860012345678901234" {
		t.Fatalf("%+v %s", msg, b.SIM)
	}
	firstID := msg.ID
	if err := m.MarkSMSRead(msg.ID); err != nil {
		t.Fatal(err)
	}
	m.kickSMS(smsJob{full: true})
	time.Sleep(300 * time.Millisecond)
	b = m.SMS()
	if b.Messages[0].Unread || b.Messages[0].ID != firstID {
		t.Fatalf("after full sync: %+v", b.Messages[0])
	}
	if err := m.DeleteSMS(context.Background(), msg.ID); err != nil {
		t.Fatal(err)
	}
	waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 0 && b.Storage.Used == 0 }, "deleted")
	if left := fo.modem.Stored(); len(left) != 0 {
		t.Fatalf("still in module: %v", left)
	}
}

func TestSMSSendLong(t *testing.T) {
	m, fo := newTestManager(t)
	ready(t, m)
	text := strings.Repeat("测试长短信，", 15) // 90 UCS2 characters: 2 parts
	sent, err := m.SendSMS(context.Background(), "+8613800138000", text)
	if err != nil {
		t.Fatal(err)
	}
	if sent.Parts != 2 || sent.Direction != "out" || sent.ID != "s-1" {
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
	if b.Messages[0].ID != "s-1" || b.Messages[0].InModule {
		t.Fatalf("%+v", b.Messages)
	}
	if err := m.DeleteSMS(context.Background(), "s-1"); err != nil {
		t.Fatal(err)
	}
	waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 0 }, "sent deleted")
	if _, err := m.SendSMS(context.Background(), "not a number", "x"); err == nil {
		t.Fatal("bad number accepted")
	}
}

func TestSMSPersistsAcrossRestart(t *testing.T) {
	path := filepath.Join(t.TempDir(), "modemist.db")
	st, err := store.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	m, fo, stop := startManager(t, st)
	ready(t, m)
	fo.modem.DeliverSMS("10086", "您的验证码是 482913")
	b := waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 1 }, "received")
	if err := m.MarkSMSRead(b.Messages[0].ID); err != nil {
		t.Fatal(err)
	}
	if _, err := m.SendSMS(context.Background(), "10086", "CXLL"); err != nil {
		t.Fatal(err)
	}
	stop()
	st.Close()

	// Restart with the same file and a module whose storage is now empty.
	st2, err := store.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer st2.Close()
	m2, _, stop2 := startManager(t, st2)
	defer stop2()
	b = waitBox(t, m2, func(b SMSBox) bool { return len(b.Messages) == 2 && b.Storage.Name == "ME" }, "archive after restart")
	var in, out SMS
	for _, x := range b.Messages {
		if x.Direction == "in" {
			in = x
		} else {
			out = x
		}
	}
	if in.Text != "您的验证码是 482913" || in.Unread || in.InModule || out.Text != "CXLL" {
		t.Fatalf("in %+v\nout %+v", in, out)
	}
	// A message only in the archive can be deleted.
	if err := m2.DeleteSMS(context.Background(), in.ID); err != nil {
		t.Fatal(err)
	}
	waitBox(t, m2, func(b SMSBox) bool { return len(b.Messages) == 1 }, "archive delete")
}

func TestSMSDeletedElsewhereStaysInArchive(t *testing.T) {
	m, fo := newTestManager(t)
	ready(t, m)
	fo.modem.DeliverSMS("95588", "账户变动提醒")
	waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 1 && b.Messages[0].InModule }, "received")
	fo.modem.RemoveStored(fo.modem.Stored()[0])
	m.kickSMS(smsJob{full: true})
	b := waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 1 && !b.Messages[0].InModule }, "archived")
	if b.Messages[0].Text != "账户变动提醒" || len(b.Messages[0].Locations) != 0 {
		t.Fatalf("%+v", b.Messages[0])
	}
}

func TestSMSSIMSwap(t *testing.T) {
	m, fo := newTestManager(t)
	ready(t, m)
	fo.modem.DeliverSMS("10086", "message for SIM A")
	waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 1 }, "A message")

	fo.modem.SetICCID("89860099999999999999")
	m.kickSMS(smsJob{full: true})
	waitBox(t, m, func(b SMSBox) bool {
		return b.SIM == "iccid:89860099999999999999" && len(b.Messages) == 0
	}, "SIM B sees nothing of A")
	fo.modem.DeliverSMS("10010", "message for SIM B")
	waitBox(t, m, func(b SMSBox) bool { return len(b.Messages) == 1 && b.Messages[0].Peer == "10010" }, "B message")

	fo.modem.SetICCID("89860012345678901234")
	m.kickSMS(smsJob{full: true})
	b := waitBox(t, m, func(b SMSBox) bool { return b.SIM == "iccid:89860012345678901234" }, "back to A")
	if len(b.Messages) != 1 || b.Messages[0].Peer != "10086" {
		t.Fatalf("A after swap back: %+v", b.Messages)
	}
}

func TestBuildMessagesPartial(t *testing.T) {
	when := time.Date(2026, 12, 2, 9, 0, 0, 0, time.FixedZone("CST", 8*3600))
	pdus, err := sms.EncodeDeliver(sms.DeliverOptions{Sender: "95588", Text: strings.Repeat("账户变动提醒", 30), Time: when, ConcatReference: 9})
	if err != nil || len(pdus) < 3 {
		t.Fatal(len(pdus), err)
	}
	part := func(pdu string, idx int, unread bool, seen time.Time) store.Part {
		return store.Part{Hash: store.HashPDU(pdu), PDU: pdu, Stat: 1, Unread: unread, Storage: "ME", Index: idx, FirstSeen: seen}
	}
	t0 := time.Now()
	parts := []store.Part{
		part(pdus[2], 7, true, t0),
		part(pdus[0], 5, false, t0.Add(time.Minute)),
		{Hash: store.HashPDU("00ZZ"), PDU: "00ZZ", Stat: 1, Storage: "ME", Index: 9, FirstSeen: t0},
	}
	got := buildMessages(parts)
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
	if long.ID != "m-"+store.HashPDU(pdus[2])[:12] || long.Have != 2 || long.Parts != len(pdus) || !long.Unread ||
		!strings.Contains(long.Text, "[…]") || len(long.Locations) != 2 {
		t.Fatalf("%+v", long)
	}
	if !strings.HasPrefix(bad.Error, "cannot decode") || bad.Locations[0].Index != 9 {
		t.Fatalf("%+v", bad)
	}
}
