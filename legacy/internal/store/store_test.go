package store

import (
	"errors"
	"path/filepath"
	"testing"
	"time"
)

func open(t *testing.T, path string) *Store {
	t.Helper()
	s, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	return s
}

func byHash(ps []Part) map[string]Part {
	m := map[string]Part{}
	for _, p := range ps {
		m[p.Hash] = p
	}
	return m
}

func TestSyncReadDeleteAndReopen(t *testing.T) {
	path := filepath.Join(t.TempDir(), "m.db")
	s := open(t, path)
	a, b := "07912180958729F6040B911", "07912180958729F6040B922"
	if err := s.SyncParts("iccid:1", []string{"ME"}, []Listed{
		{Storage: "ME", Index: 0, Stat: 0, PDU: a},
		{Storage: "ME", Index: 1, Stat: 1, PDU: b},
	}); err != nil {
		t.Fatal(err)
	}
	ps, _ := s.Parts("iccid:1")
	m := byHash(ps)
	if len(ps) != 2 || !m[HashPDU(a)].Unread || m[HashPDU(b)].Unread || m[HashPDU(a)].Storage != "ME" {
		t.Fatalf("%+v", ps)
	}
	// Listing again (the module now says read) keeps our unread mark.
	s.SyncParts("iccid:1", []string{"ME"}, []Listed{{Storage: "ME", Index: 0, Stat: 1, PDU: a}, {Storage: "ME", Index: 1, Stat: 1, PDU: b}})
	ps, _ = s.Parts("iccid:1")
	if !byHash(ps)[HashPDU(a)].Unread {
		t.Fatal("unread mark lost on relist")
	}
	if err := s.MarkRead("iccid:1", []string{HashPDU(a)}); err != nil {
		t.Fatal(err)
	}
	// b was deleted in the module by something else: kept, without location.
	s.SyncParts("iccid:1", []string{"ME"}, []Listed{{Storage: "ME", Index: 0, Stat: 1, PDU: a}})
	ps, _ = s.Parts("iccid:1")
	m = byHash(ps)
	if len(ps) != 2 || m[HashPDU(a)].Unread || m[HashPDU(b)].Storage != "" || m[HashPDU(b)].Index != -1 {
		t.Fatalf("%+v", ps)
	}
	// A storage that was not listed this time keeps its locations.
	s.SyncParts("iccid:1", []string{"ME"}, []Listed{{Storage: "SM", Index: 4, Stat: 1, PDU: "0011"}})
	s.SyncParts("iccid:1", []string{"ME"}, nil)
	ps, _ = s.Parts("iccid:1")
	if p := byHash(ps)[HashPDU("0011")]; p.Storage != "SM" || p.Index != 4 {
		t.Fatalf("SM part lost its location: %+v", p)
	}

	id, err := s.AddSent("iccid:1", Sent{Peer: "10086", Text: "CXLL", Parts: 1, Time: time.Now()})
	if err != nil || id != 1 {
		t.Fatal(id, err)
	}
	if err := s.DeleteParts("iccid:1", []string{HashPDU(b)}); err != nil {
		t.Fatal(err)
	}
	s.Close()

	s = open(t, path)
	defer s.Close()
	ps, _ = s.Parts("iccid:1")
	sent, _ := s.SentMessages("iccid:1")
	if len(ps) != 2 || len(sent) != 1 || sent[0].ID != 1 || sent[0].Peer != "10086" {
		t.Fatalf("after reopen: %+v %+v", ps, sent)
	}
	if other, _ := s.Parts("iccid:2"); len(other) != 0 {
		t.Fatal("scopes leak")
	}
	if ok, _ := s.DeleteSent("iccid:1", 1); !ok {
		t.Fatal("delete sent")
	}
	if ok, _ := s.DeleteSent("iccid:1", 1); ok {
		t.Fatal("deleted twice")
	}
}

// Syncing the same listing again must not write anything.
func TestNoWriteWhenUnchanged(t *testing.T) {
	s := open(t, filepath.Join(t.TempDir(), "m.db"))
	defer s.Close()
	items := []Listed{{Storage: "ME", Index: 0, Stat: 1, PDU: "0011"}}
	s.SyncParts("x", []string{"ME"}, items)
	st := s.db.Stats()
	before := st.TxStats.GetWrite()
	s.SyncParts("x", []string{"ME"}, items)
	s.MarkRead("x", []string{HashPDU("0011")}) // already read
	s.DeleteParts("x", []string{"nope"})
	st = s.db.Stats()
	if after := st.TxStats.GetWrite(); after != before {
		t.Fatalf("wrote %d pages for nothing", after-before)
	}
	// Adding one new message writes once.
	s.SyncParts("x", nil, []Listed{{Storage: "ME", Index: 1, Stat: 0, PDU: "0022"}})
	st = s.db.Stats()
	if after := st.TxStats.GetWrite(); after == before {
		t.Fatal("new message not written")
	}
}

func TestOpenTwice(t *testing.T) {
	path := filepath.Join(t.TempDir(), "m.db")
	s := open(t, path)
	defer s.Close()
	if _, err := Open(path); !errors.Is(err, ErrInUse) {
		t.Fatalf("second open: %v", err)
	}
}

// The module's own storage survives a SIM swap; its old messages stay with
// the SIM that received them.
func TestSIMSwapKeepsMessagesWithTheirSIM(t *testing.T) {
	s := open(t, filepath.Join(t.TempDir(), "m.db"))
	defer s.Close()
	old := Listed{Storage: "ME", Index: 0, Stat: 0, PDU: "00AA"}
	s.SyncParts("iccid:A", []string{"ME"}, []Listed{old})
	s.SyncParts("iccid:B", []string{"ME"}, []Listed{old, {Storage: "ME", Index: 1, Stat: 0, PDU: "00BB"}})
	a, _ := s.Parts("iccid:A")
	b, _ := s.Parts("iccid:B")
	if len(a) != 1 || len(b) != 1 || b[0].Hash != HashPDU("00BB") {
		t.Fatalf("A %+v\nB %+v", a, b)
	}
}

func TestCallLog(t *testing.T) {
	path := filepath.Join(t.TempDir(), "m.db")
	s := open(t, path)
	now := time.Now().Truncate(time.Second)
	id, err := s.AddCall("iccid:1", CallRecord{Direction: "in", Number: "10086", StartedAt: now, Result: "ongoing"})
	if err != nil || id == 0 {
		t.Fatal(id, err)
	}
	end := now.Add(time.Minute)
	if ok, err := s.UpdateCall("iccid:1", CallRecord{ID: id, Direction: "in", Number: "10086", StartedAt: now, EndedAt: &end, Result: "missed", New: true}); !ok || err != nil {
		t.Fatal(ok, err)
	}
	if ok, _ := s.UpdateCall("iccid:1", CallRecord{ID: 99}); ok {
		t.Fatal("updated a call that does not exist")
	}
	s.Close()
	s = open(t, path)
	calls, err := s.Calls("iccid:1")
	if err != nil || len(calls) != 1 || calls[0].Result != "missed" || !calls[0].New || calls[0].EndedAt == nil {
		t.Fatalf("%+v %v", calls, err)
	}
	if other, _ := s.Calls("iccid:2"); len(other) != 0 {
		t.Fatal("calls leak across SIMs")
	}
	if err := s.MarkCallsSeen("iccid:1"); err != nil {
		t.Fatal(err)
	}
	if calls, _ = s.Calls("iccid:1"); calls[0].New {
		t.Fatal("still new")
	}
	if ok, err := s.DeleteCall("iccid:1", id); !ok || err != nil {
		t.Fatal(ok, err)
	}
	if calls, _ = s.Calls("iccid:1"); len(calls) != 0 {
		t.Fatal("not deleted")
	}
}
