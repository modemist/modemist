package setup

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"sync"
	"time"
)

// Dismissals are the suggestions hidden ("don't show again") for one
// module on this computer: item id -> when.
type Dismissals map[string]time.Time

// Has reports whether an item is hidden.
func (d Dismissals) Has(id string) bool {
	_, ok := d[id]
	return ok
}

// DismissStore keeps dismissals per module (by module id, a hash of the
// IMEI) on this computer.
type DismissStore interface {
	Load(module string) (Dismissals, error)
	Save(module string, d Dismissals) error
}

// MemStore keeps dismissals in memory (tests, development mode).
type MemStore struct {
	mu sync.Mutex
	m  map[string]Dismissals
}

// Load implements DismissStore.
func (s *MemStore) Load(module string) (Dismissals, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := Dismissals{}
	for k, v := range s.m[module] {
		out[k] = v
	}
	return out, nil
}

// Save implements DismissStore.
func (s *MemStore) Save(module string, d Dismissals) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.m == nil {
		s.m = map[string]Dismissals{}
	}
	s.m[module] = d
	return nil
}

// FileStore keeps every module's dismissals in one JSON file.
type FileStore struct {
	path string
	mu   sync.Mutex
}

// NewFileStore uses path (created on first save).
func NewFileStore(path string) *FileStore { return &FileStore{path: path} }

// DefaultStorePath is <user config dir>/Modemist/setup.json.
func DefaultStorePath() (string, error) {
	dir, err := os.UserConfigDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(dir, "Modemist", "setup.json"), nil
}

type fileData struct {
	Modules map[string]struct {
		Dismissed Dismissals `json:"dismissed"`
	} `json:"modules"`
}

func (s *FileStore) read() (fileData, error) {
	var fd fileData
	b, err := os.ReadFile(s.path)
	if errors.Is(err, os.ErrNotExist) {
		return fd, nil
	}
	if err != nil {
		return fd, err
	}
	err = json.Unmarshal(b, &fd)
	return fd, err
}

// Load implements DismissStore.
func (s *FileStore) Load(module string) (Dismissals, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	fd, err := s.read()
	out := Dismissals{}
	for k, v := range fd.Modules[module].Dismissed {
		out[k] = v
	}
	return out, err
}

// Save implements DismissStore.
func (s *FileStore) Save(module string, d Dismissals) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	fd, err := s.read()
	if err != nil {
		return err
	}
	if fd.Modules == nil {
		fd.Modules = map[string]struct {
			Dismissed Dismissals `json:"dismissed"`
		}{}
	}
	e := fd.Modules[module]
	e.Dismissed = d
	if len(d) == 0 {
		delete(fd.Modules, module)
	} else {
		fd.Modules[module] = e
	}
	b, err := json.MarshalIndent(fd, "", "  ")
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(s.path), 0o700); err != nil {
		return err
	}
	tmp := s.path + ".tmp"
	if err := os.WriteFile(tmp, b, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, s.path)
}

// Dismiss hides an item for this module on this computer (hide=false shows
// it again) and updates the report.
func (r *Runner) Dismiss(item string, hide bool) (Report, error) {
	r.mu.Lock()
	if r.hidden == nil {
		r.hidden = Dismissals{}
	}
	if hide {
		r.hidden[item] = time.Now()
	} else {
		delete(r.hidden, item)
	}
	saved := Dismissals{}
	for k, v := range r.hidden {
		saved[k] = v
	}
	store := r.opt.Dismiss
	r.mu.Unlock()
	var err error
	if store != nil {
		err = store.Save(r.id, saved)
	}
	rep := r.update(func(rep *Report) { r.applyHidden(rep) })
	return rep, err
}
