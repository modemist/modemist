// Package store keeps Modemist's own data on disk in a bbolt file: an
// archive of SMS parts read from modules, the messages sent from Modemist,
// and read marks. Everything is kept per SIM (scope), so swapping SIM cards
// shows each card's own messages.
//
// Layout:
//
//	meta/schema            "1"
//	sims/<scope>/parts/<sha256 of PDU>   JSON Part
//	sims/<scope>/sent/<uint64 sequence>  JSON Sent
package store

import (
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	bolt "go.etcd.io/bbolt"
)

const schema = "1"

var (
	bMeta  = []byte("meta")
	bSims  = []byte("sims")
	bParts = []byte("parts")
	bSent  = []byte("sent")
	bCalls = []byte("calls")
)

// ErrInUse means another process (another modemist serve) has the file open.
var ErrInUse = errors.New("store: database is in use by another process")

// Part is one stored SMS PDU.
type Part struct {
	Hash      string    `json:"-"`
	PDU       string    `json:"pdu"`
	Stat      int       `json:"stat"`    // 27.005 <stat> when first seen
	Unread    bool      `json:"unread"`  // not yet opened in the UI
	Storage   string    `json:"storage"` // where it is in the module now; "" = only in the archive
	Index     int       `json:"index"`
	FirstSeen time.Time `json:"first_seen"`
}

// Listed is one PDU just read from module storage.
type Listed struct {
	Storage string
	Index   int
	Stat    int
	PDU     string
}

// Sent is a message sent from Modemist (modules do not store those).
type Sent struct {
	ID    uint64    `json:"-"`
	Peer  string    `json:"peer"`
	Text  string    `json:"text"`
	Parts int       `json:"parts"`
	Time  time.Time `json:"time"`
}

// Store is an open database file.
type Store struct {
	db *bolt.DB
}

// DefaultPath is <user config dir>/Modemist/modemist.db
// (macOS: ~/Library/Application Support/Modemist/modemist.db).
func DefaultPath() (string, error) {
	dir, err := os.UserConfigDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(dir, "Modemist", "modemist.db"), nil
}

// Open opens (creating if needed) the database at path. The file holds
// message text, so it is created readable by the owner only.
func Open(path string) (*Store, error) {
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return nil, err
	}
	db, err := bolt.Open(path, 0o600, &bolt.Options{Timeout: time.Second})
	if err != nil {
		if errors.Is(err, bolt.ErrTimeout) {
			return nil, fmt.Errorf("%w: %s", ErrInUse, path)
		}
		return nil, err
	}
	err = db.Update(func(tx *bolt.Tx) error {
		meta, err := tx.CreateBucketIfNotExists(bMeta)
		if err != nil {
			return err
		}
		if v := meta.Get([]byte("schema")); v != nil && string(v) != schema {
			return fmt.Errorf("store: unknown schema %q (newer Modemist?)", v)
		}
		if err := meta.Put([]byte("schema"), []byte(schema)); err != nil {
			return err
		}
		_, err = tx.CreateBucketIfNotExists(bSims)
		return err
	})
	if err != nil {
		db.Close()
		return nil, err
	}
	return &Store{db: db}, nil
}

// Close closes the file.
func (s *Store) Close() error { return s.db.Close() }

// Path is the file location.
func (s *Store) Path() string { return s.db.Path() }

// HashPDU is the key of a part: the same PDU read twice is the same part.
func HashPDU(pdu string) string {
	sum := sha256.Sum256([]byte(strings.ToUpper(strings.TrimSpace(pdu))))
	return hex.EncodeToString(sum[:])
}

func simBucket(tx *bolt.Tx, scope string, create bool) (*bolt.Bucket, error) {
	sims := tx.Bucket(bSims)
	if !create {
		return sims.Bucket([]byte(scope)), nil
	}
	sim, err := sims.CreateBucketIfNotExists([]byte(scope))
	if err != nil {
		return nil, err
	}
	if _, err := sim.CreateBucketIfNotExists(bParts); err != nil {
		return nil, err
	}
	if _, err := sim.CreateBucketIfNotExists(bSent); err != nil {
		return nil, err
	}
	if _, err := sim.CreateBucketIfNotExists(bCalls); err != nil {
		return nil, err
	}
	return sim, nil
}

// SyncParts records PDUs just read from the module.
//
// New parts are added (unread if the module had them unread) and known parts
// get their current location. If listedStorages names the storages that were
// listed completely, parts that were in one of them but are gone now stay in
// the archive without a location. Pass nil after reading single messages.
//
// A new part that is already archived under another SIM is left there: the
// module's own storage ("ME") keeps messages across SIM swaps, and they
// belong to the SIM that received them.
//
// Nothing is written when nothing changed: the check runs in a read
// transaction, because even an empty bbolt write transaction rewrites the
// meta page and syncs, which wears a module's flash for no reason.
func (s *Store) SyncParts(scope string, listedStorages []string, items []Listed) error {
	type change struct {
		key  string
		part Part
	}
	var changes []change
	now := time.Now()
	err := s.db.View(func(tx *bolt.Tx) error {
		var parts *bolt.Bucket
		if sim, _ := simBucket(tx, scope, false); sim != nil {
			parts = sim.Bucket(bParts)
		}
		otherSIM := func(key string) bool {
			found := false
			tx.Bucket(bSims).ForEachBucket(func(name []byte) error {
				if string(name) != scope && !found {
					if b := tx.Bucket(bSims).Bucket(name).Bucket(bParts); b != nil && b.Get([]byte(key)) != nil {
						found = true
					}
				}
				return nil
			})
			return found
		}
		seen := map[string]bool{}
		for _, it := range items {
			key := HashPDU(it.PDU)
			if seen[key] {
				continue
			}
			seen[key] = true
			var p Part
			var v []byte
			if parts != nil {
				v = parts.Get([]byte(key))
			}
			if v != nil {
				if err := json.Unmarshal(v, &p); err != nil {
					return err
				}
				if p.Storage == it.Storage && p.Index == it.Index {
					continue
				}
			} else {
				if otherSIM(key) {
					continue
				}
				p = Part{PDU: strings.ToUpper(strings.TrimSpace(it.PDU)), Stat: it.Stat, Unread: it.Stat == 0, FirstSeen: now}
			}
			p.Storage, p.Index = it.Storage, it.Index
			changes = append(changes, change{key, p})
		}
		if parts == nil || len(listedStorages) == 0 {
			return nil
		}
		listed := map[string]bool{}
		for _, st := range listedStorages {
			listed[strings.ToUpper(st)] = true
		}
		return parts.ForEach(func(k, v []byte) error {
			if seen[string(k)] {
				return nil
			}
			var p Part
			if err := json.Unmarshal(v, &p); err != nil {
				return err
			}
			if p.Storage != "" && listed[strings.ToUpper(p.Storage)] {
				p.Storage, p.Index = "", -1
				changes = append(changes, change{string(k), p})
			}
			return nil
		})
	})
	if err != nil || len(changes) == 0 {
		return err
	}
	return s.db.Update(func(tx *bolt.Tx) error {
		sim, err := simBucket(tx, scope, true)
		if err != nil {
			return err
		}
		parts := sim.Bucket(bParts)
		for _, c := range changes {
			if err := putJSON(parts, []byte(c.key), c.part); err != nil {
				return err
			}
		}
		return nil
	})
}

// Parts returns every stored part of a SIM.
func (s *Store) Parts(scope string) ([]Part, error) {
	var out []Part
	err := s.db.View(func(tx *bolt.Tx) error {
		sim, _ := simBucket(tx, scope, false)
		if sim == nil {
			return nil
		}
		return sim.Bucket(bParts).ForEach(func(k, v []byte) error {
			var p Part
			if err := json.Unmarshal(v, &p); err != nil {
				return err
			}
			p.Hash = string(k)
			out = append(out, p)
			return nil
		})
	})
	return out, err
}

func (s *Store) updateParts(scope string, hashes []string, fn func(b *bolt.Bucket, key []byte, p *Part) error) error {
	return s.db.Update(func(tx *bolt.Tx) error {
		sim, _ := simBucket(tx, scope, false)
		if sim == nil {
			return nil
		}
		parts := sim.Bucket(bParts)
		for _, h := range hashes {
			v := parts.Get([]byte(h))
			if v == nil {
				continue
			}
			var p Part
			if err := json.Unmarshal(v, &p); err != nil {
				return err
			}
			if err := fn(parts, []byte(h), &p); err != nil {
				return err
			}
		}
		return nil
	})
}

// MarkRead clears the unread mark of the given parts.
func (s *Store) MarkRead(scope string, hashes []string) error {
	if !s.anyPart(scope, hashes, func(p Part) bool { return p.Unread }) {
		return nil
	}
	return s.updateParts(scope, hashes, func(b *bolt.Bucket, key []byte, p *Part) error {
		if !p.Unread {
			return nil
		}
		p.Unread = false
		return putJSON(b, key, *p)
	})
}

// ClearLocation records that the parts are no longer in the module (they
// were deleted there after being archived).
func (s *Store) ClearLocation(scope string, hashes []string) error {
	if !s.anyPart(scope, hashes, func(p Part) bool { return p.Storage != "" }) {
		return nil
	}
	return s.updateParts(scope, hashes, func(b *bolt.Bucket, key []byte, p *Part) error {
		if p.Storage == "" {
			return nil
		}
		p.Storage, p.Index = "", 0
		return putJSON(b, key, *p)
	})
}

// anyPart reports whether any of the parts exists and matches, without a
// write transaction.
func (s *Store) anyPart(scope string, hashes []string, match func(Part) bool) bool {
	found := false
	s.db.View(func(tx *bolt.Tx) error {
		sim, _ := simBucket(tx, scope, false)
		if sim == nil {
			return nil
		}
		parts := sim.Bucket(bParts)
		for _, h := range hashes {
			v := parts.Get([]byte(h))
			if v == nil {
				continue
			}
			var p Part
			if json.Unmarshal(v, &p) == nil && match(p) {
				found = true
				return nil
			}
		}
		return nil
	})
	return found
}

// DeleteParts removes parts from the archive.
func (s *Store) DeleteParts(scope string, hashes []string) error {
	if !s.anyPart(scope, hashes, func(Part) bool { return true }) {
		return nil
	}
	return s.updateParts(scope, hashes, func(b *bolt.Bucket, key []byte, _ *Part) error {
		return b.Delete(key)
	})
}

// AddSent records a sent message and returns its id.
func (s *Store) AddSent(scope string, m Sent) (uint64, error) {
	var id uint64
	err := s.db.Update(func(tx *bolt.Tx) error {
		sim, err := simBucket(tx, scope, true)
		if err != nil {
			return err
		}
		b := sim.Bucket(bSent)
		if id, err = b.NextSequence(); err != nil {
			return err
		}
		return putJSON(b, u64(id), m)
	})
	return id, err
}

// SentMessages lists sent messages of a SIM, oldest first.
func (s *Store) SentMessages(scope string) ([]Sent, error) {
	var out []Sent
	err := s.db.View(func(tx *bolt.Tx) error {
		sim, _ := simBucket(tx, scope, false)
		if sim == nil {
			return nil
		}
		return sim.Bucket(bSent).ForEach(func(k, v []byte) error {
			var m Sent
			if err := json.Unmarshal(v, &m); err != nil {
				return err
			}
			m.ID = binary.BigEndian.Uint64(k)
			out = append(out, m)
			return nil
		})
	})
	return out, err
}

// DeleteSent removes a sent message; false if it did not exist.
func (s *Store) DeleteSent(scope string, id uint64) (bool, error) {
	found := false
	err := s.db.Update(func(tx *bolt.Tx) error {
		sim, _ := simBucket(tx, scope, false)
		if sim == nil {
			return nil
		}
		b := sim.Bucket(bSent)
		if b.Get(u64(id)) == nil {
			return nil
		}
		found = true
		return b.Delete(u64(id))
	})
	return found, err
}

// CallRecord is one call in the log.
type CallRecord struct {
	ID         uint64     `json:"id"`
	Direction  string     `json:"direction"` // "in" or "out"
	Number     string     `json:"number,omitempty"`
	StartedAt  time.Time  `json:"started_at"` // ringing or dialling began
	AnsweredAt *time.Time `json:"answered_at,omitempty"`
	EndedAt    *time.Time `json:"ended_at,omitempty"`
	// Result: ongoing, answered, missed, rejected (incoming, hung up here),
	// cancelled (outgoing, hung up before answer), busy, no_answer, failed.
	Result string `json:"result"`
	New    bool   `json:"new,omitempty"` // a missed call nobody looked at yet
}

// AddCall records a call and returns its id.
func (s *Store) AddCall(scope string, c CallRecord) (uint64, error) {
	var id uint64
	err := s.db.Update(func(tx *bolt.Tx) error {
		sim, err := simBucket(tx, scope, true)
		if err != nil {
			return err
		}
		b := sim.Bucket(bCalls)
		if id, err = b.NextSequence(); err != nil {
			return err
		}
		c.ID = id
		return putJSON(b, u64(id), c)
	})
	return id, err
}

// UpdateCall rewrites a call (by c.ID); false if it does not exist.
func (s *Store) UpdateCall(scope string, c CallRecord) (bool, error) {
	found := false
	err := s.db.Update(func(tx *bolt.Tx) error {
		sim, err := simBucket(tx, scope, true)
		if err != nil {
			return err
		}
		b := sim.Bucket(bCalls)
		if b.Get(u64(c.ID)) == nil {
			return nil
		}
		found = true
		return putJSON(b, u64(c.ID), c)
	})
	return found, err
}

// Calls lists a SIM's calls, oldest first.
func (s *Store) Calls(scope string) ([]CallRecord, error) {
	var out []CallRecord
	err := s.db.View(func(tx *bolt.Tx) error {
		sim, _ := simBucket(tx, scope, false)
		if sim == nil || sim.Bucket(bCalls) == nil { // a SIM archived before calls existed
			return nil
		}
		return sim.Bucket(bCalls).ForEach(func(k, v []byte) error {
			var c CallRecord
			if err := json.Unmarshal(v, &c); err != nil {
				return err
			}
			c.ID = binary.BigEndian.Uint64(k)
			out = append(out, c)
			return nil
		})
	})
	return out, err
}

// DeleteCall removes a call from the log; false if it did not exist.
func (s *Store) DeleteCall(scope string, id uint64) (bool, error) {
	found := false
	err := s.db.Update(func(tx *bolt.Tx) error {
		sim, _ := simBucket(tx, scope, false)
		if sim == nil || sim.Bucket(bCalls) == nil || sim.Bucket(bCalls).Get(u64(id)) == nil {
			return nil
		}
		found = true
		return sim.Bucket(bCalls).Delete(u64(id))
	})
	return found, err
}

// MarkCallsSeen clears the "new" mark of every missed call; nothing is
// written when none is marked.
func (s *Store) MarkCallsSeen(scope string) error {
	calls, err := s.Calls(scope)
	if err != nil {
		return err
	}
	var marked []CallRecord
	for _, c := range calls {
		if c.New {
			c.New = false
			marked = append(marked, c)
		}
	}
	if len(marked) == 0 {
		return nil
	}
	return s.db.Update(func(tx *bolt.Tx) error {
		sim, err := simBucket(tx, scope, true)
		if err != nil {
			return err
		}
		for _, c := range marked {
			if err := putJSON(sim.Bucket(bCalls), u64(c.ID), c); err != nil {
				return err
			}
		}
		return nil
	})
}

func u64(v uint64) []byte {
	b := make([]byte, 8)
	binary.BigEndian.PutUint64(b, v)
	return b
}

func putJSON(b *bolt.Bucket, key []byte, v any) error {
	data, err := json.Marshal(v)
	if err != nil {
		return err
	}
	return b.Put(key, data)
}
