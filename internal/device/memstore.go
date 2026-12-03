package device

import (
	"strings"
	"sync"
	"time"

	"github.com/modemist/modemist/internal/store"
)

// memStore is an SMSStore that lives in memory (used when no file is given).
type memStore struct {
	mu    sync.Mutex
	parts map[string]map[string]store.Part
	sent  map[string][]store.Sent
	calls map[string][]store.CallRecord
	seq   uint64
}

func newMemStore() *memStore {
	return &memStore{parts: map[string]map[string]store.Part{}, sent: map[string][]store.Sent{},
		calls: map[string][]store.CallRecord{}}
}

func (s *memStore) SyncParts(scope string, listed []string, items []store.Listed) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	ps := s.parts[scope]
	if ps == nil {
		ps = map[string]store.Part{}
		s.parts[scope] = ps
	}
	seen := map[string]bool{}
	for _, it := range items {
		h := store.HashPDU(it.PDU)
		seen[h] = true
		p, ok := ps[h]
		if !ok {
			other := false
			for sc, o := range s.parts {
				if sc != scope {
					if _, ok := o[h]; ok {
						other = true
					}
				}
			}
			if other {
				continue // archived under another SIM
			}
			p = store.Part{Hash: h, PDU: strings.ToUpper(it.PDU), Stat: it.Stat, Unread: it.Stat == 0, FirstSeen: time.Now()}
		}
		p.Storage, p.Index = it.Storage, it.Index
		ps[h] = p
	}
	in := map[string]bool{}
	for _, l := range listed {
		in[strings.ToUpper(l)] = true
	}
	for h, p := range ps {
		if !seen[h] && p.Storage != "" && in[strings.ToUpper(p.Storage)] {
			p.Storage, p.Index = "", -1
			ps[h] = p
		}
	}
	return nil
}

func (s *memStore) Parts(scope string) ([]store.Part, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var out []store.Part
	for _, p := range s.parts[scope] {
		out = append(out, p)
	}
	return out, nil
}

func (s *memStore) MarkRead(scope string, hashes []string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, h := range hashes {
		if p, ok := s.parts[scope][h]; ok {
			p.Unread = false
			s.parts[scope][h] = p
		}
	}
	return nil
}

func (s *memStore) ClearLocation(scope string, hashes []string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, h := range hashes {
		if p, ok := s.parts[scope][h]; ok {
			p.Storage, p.Index = "", 0
			s.parts[scope][h] = p
		}
	}
	return nil
}

func (s *memStore) DeleteParts(scope string, hashes []string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, h := range hashes {
		delete(s.parts[scope], h)
	}
	return nil
}

func (s *memStore) AddSent(scope string, m store.Sent) (uint64, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.seq++
	m.ID = s.seq
	s.sent[scope] = append(s.sent[scope], m)
	return m.ID, nil
}

func (s *memStore) SentMessages(scope string) ([]store.Sent, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]store.Sent(nil), s.sent[scope]...), nil
}

func (s *memStore) DeleteSent(scope string, id uint64) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for i, m := range s.sent[scope] {
		if m.ID == id {
			s.sent[scope] = append(s.sent[scope][:i], s.sent[scope][i+1:]...)
			return true, nil
		}
	}
	return false, nil
}

func (s *memStore) AddCall(scope string, c store.CallRecord) (uint64, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.seq++
	c.ID = s.seq
	s.calls[scope] = append(s.calls[scope], c)
	return c.ID, nil
}

func (s *memStore) UpdateCall(scope string, c store.CallRecord) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for i := range s.calls[scope] {
		if s.calls[scope][i].ID == c.ID {
			s.calls[scope][i] = c
			return true, nil
		}
	}
	return false, nil
}

func (s *memStore) Calls(scope string) ([]store.CallRecord, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]store.CallRecord(nil), s.calls[scope]...), nil
}

func (s *memStore) DeleteCall(scope string, id uint64) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for i, c := range s.calls[scope] {
		if c.ID == id {
			s.calls[scope] = append(s.calls[scope][:i], s.calls[scope][i+1:]...)
			return true, nil
		}
	}
	return false, nil
}

func (s *memStore) MarkCallsSeen(scope string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	for i := range s.calls[scope] {
		s.calls[scope][i].New = false
	}
	return nil
}
