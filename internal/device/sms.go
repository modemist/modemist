package device

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math/rand/v2"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/baseline"
	"github.com/modemist/modemist/internal/sms"
	"github.com/modemist/modemist/internal/store"
)

// SMSStore is where messages are kept. *store.Store implements it; a nil
// Config.Store uses an in-memory version (lost on restart).
type SMSStore interface {
	SyncParts(scope string, listedStorages []string, items []store.Listed) error
	Parts(scope string) ([]store.Part, error)
	MarkRead(scope string, hashes []string) error
	DeleteParts(scope string, hashes []string) error
	ClearLocation(scope string, hashes []string) error
	AddSent(scope string, m store.Sent) (uint64, error)
	SentMessages(scope string) ([]store.Sent, error)
	DeleteSent(scope string, id uint64) (bool, error)
	// The call log lives in the same archive, per SIM.
	AddCall(scope string, c store.CallRecord) (uint64, error)
	UpdateCall(scope string, c store.CallRecord) (bool, error)
	Calls(scope string) ([]store.CallRecord, error)
	DeleteCall(scope string, id uint64) (bool, error)
	MarkCallsSeen(scope string) error
}

// Location is where one part of a message sits in the module.
type Location struct {
	Storage string `json:"storage"`
	Index   int    `json:"index"`
}

// SMS is one message as the UI shows it. Long messages are already joined.
type SMS struct {
	ID        string     `json:"id"`        // "m-<hash>" for received / stored, "s-<n>" for sent
	Direction string     `json:"direction"` // "in" or "out"
	Status    string     `json:"status"`    // "received", "draft", "sent", "report"
	Unread    bool       `json:"unread,omitempty"`
	Peer      string     `json:"peer"`
	Time      *time.Time `json:"time,omitempty"`
	Text      string     `json:"text"`
	Parts     int        `json:"parts"` // parts expected
	Have      int        `json:"have"`  // parts present
	InModule  bool       `json:"in_module"`
	Locations []Location `json:"locations,omitempty"`
	Error     string     `json:"error,omitempty"`

	hashes []string // store keys of the parts
	sentID uint64   // for "s-" messages
}

// SMSBox is the message list of the current SIM plus storage usage.
type SMSBox struct {
	SIM     string           `json:"sim"` // "iccid:…" / "imei:…"
	Storage baseline.Storage `json:"storage"`
	// AutoClean: received messages are deleted from the module once they
	// are safely in the archive (the module stores only 100–200).
	AutoClean bool `json:"auto_clean,omitempty"`
	// Off: messages are not read in this mode (`modemist setup`).
	Off       bool      `json:"off,omitempty"`
	Messages  []SMS     `json:"messages"`
	Error     string    `json:"error,omitempty"`
	UpdatedAt time.Time `json:"updated_at"`
}

// smsJob asks the serve loop to read SMS: one message, or everything.
type smsJob struct {
	full  bool
	mem   string
	index int
}

const fullSyncEvery = 10 * time.Minute

// groupWindow: parts of one long message arrive within this time; a later
// message that happens to reuse the same reference starts a new group.
const groupWindow = 72 * time.Hour

func statusName(stat int) (direction, status string) {
	switch stat {
	case 2:
		return "out", "draft"
	case 3:
		return "out", "sent"
	}
	return "in", "received"
}

// scopeFor names the SIM the messages belong to.
func scopeFor(id Identity) string {
	switch {
	case id.ICCID != "":
		return "iccid:" + id.ICCID
	case id.IMEI != "":
		return "imei:" + id.IMEI
	}
	return "unknown"
}

// buildMessages decodes stored parts and joins long messages. Missing parts
// are shown as "[…]" so nothing silently disappears.
func buildMessages(parts []store.Part) []SMS {
	type decoded struct {
		p    store.Part
		m    sms.Message
		when time.Time
		seq  int
	}
	type group struct {
		key    string
		anchor time.Time
		total  int
		parts  []decoded
		seqs   map[int]bool
	}
	var out []SMS
	var multi []decoded
	single := func(p store.Part, m *sms.Message, text, errText string) SMS {
		dir, status := statusName(p.Stat)
		x := SMS{
			ID: "m-" + p.Hash[:12], Direction: dir, Status: status, Unread: p.Unread,
			Text: text, Parts: 1, Have: 1, Error: errText, hashes: []string{p.Hash},
		}
		if m != nil {
			x.Peer = m.Peer.Value
			if m.ServiceCenterTime != nil {
				t := m.ServiceCenterTime.Time
				x.Time = &t
			}
			if m.Type == sms.MessageStatusReport {
				x.Direction, x.Status = "in", "report"
			}
		}
		if p.Storage != "" {
			x.InModule = true
			x.Locations = []Location{{p.Storage, p.Index}}
		}
		return x
	}
	textOf := func(m sms.Message) string {
		switch {
		case m.Type == sms.MessageStatusReport:
			return "[delivery report]"
		case m.Alphabet == sms.Alphabet8Bit:
			return fmt.Sprintf("[binary message, %d bytes]", len(m.Binary))
		}
		return m.Text
	}

	for _, p := range parts {
		m, err := sms.DecodeHexPDU(p.PDU)
		if err != nil {
			out = append(out, single(p, nil, "", "cannot decode: "+err.Error()))
			continue
		}
		if m.Header == nil || m.Header.Concatenation == nil {
			out = append(out, single(p, &m, textOf(m), ""))
			continue
		}
		when := p.FirstSeen
		if m.ServiceCenterTime != nil {
			when = m.ServiceCenterTime.Time
		}
		multi = append(multi, decoded{p: p, m: m, when: when, seq: m.Header.Concatenation.Sequence})
	}

	// Group long-message parts: same sender, reference and size, close in time.
	sort.Slice(multi, func(i, j int) bool { return multi[i].when.Before(multi[j].when) })
	var groups []*group
	for _, d := range multi {
		c := d.m.Header.Concatenation
		key := fmt.Sprintf("%s|%s|%d|%d|%v", d.m.Type, d.m.Peer.Value, c.Reference, c.Total, c.SixteenBit)
		var g *group
		for _, cand := range groups {
			if cand.key == key && !cand.seqs[d.seq] && d.when.Sub(cand.anchor) < groupWindow {
				g = cand
				break
			}
		}
		if g == nil {
			g = &group{key: key, anchor: d.when, total: c.Total, seqs: map[int]bool{}}
			groups = append(groups, g)
		}
		g.seqs[d.seq] = true
		g.parts = append(g.parts, d)
	}
	for _, g := range groups {
		sort.Slice(g.parts, func(i, j int) bool { return g.parts[i].seq < g.parts[j].seq })
		first := g.parts[0]
		x := single(first.p, &first.m, "", "")
		x.hashes, x.Locations, x.InModule, x.Unread = nil, nil, false, false
		// The id comes from the part seen first, so it does not change when
		// later parts arrive.
		idPart := g.parts[0].p
		for _, d := range g.parts {
			if d.p.FirstSeen.Before(idPart.FirstSeen) || (d.p.FirstSeen.Equal(idPart.FirstSeen) && d.p.Hash < idPart.Hash) {
				idPart = d.p
			}
		}
		x.ID = "m-" + idPart.Hash[:12]
		var b strings.Builder
		next := 1
		for _, d := range g.parts {
			for ; next < d.seq; next++ {
				b.WriteString("[…]")
			}
			b.WriteString(textOf(d.m))
			next = d.seq + 1
			x.hashes = append(x.hashes, d.p.Hash)
			if d.p.Unread {
				x.Unread = true
			}
			if d.p.Storage != "" {
				x.InModule = true
				x.Locations = append(x.Locations, Location{d.p.Storage, d.p.Index})
			}
		}
		for ; next <= g.total; next++ {
			b.WriteString("[…]")
		}
		x.Text = b.String()
		x.Parts, x.Have = g.total, len(g.parts)
		out = append(out, x)
	}
	return out
}

func sortMessages(msgs []SMS) {
	sort.SliceStable(msgs, func(i, j int) bool {
		a, b := msgs[i].Time, msgs[j].Time
		switch {
		case a != nil && b != nil:
			return a.After(*b)
		case a != nil:
			return true
		case b != nil:
			return false
		}
		return msgs[i].ID < msgs[j].ID
	})
}

// ---------------------------------------------------------------- manager side

// SMS returns the current message list.
func (m *Manager) SMS() SMSBox {
	m.mu.Lock()
	defer m.mu.Unlock()
	box := m.box
	box.Messages = append([]SMS(nil), m.box.Messages...)
	return box
}

func (m *Manager) setBox(box SMSBox) {
	if box.Messages == nil {
		box.Messages = []SMS{}
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	strip := func(b SMSBox) string {
		b.UpdatedAt = time.Time{}
		j, _ := json.Marshal(b)
		return string(j)
	}
	if strip(m.box) == strip(box) {
		return
	}
	box.UpdatedAt = time.Now()
	m.box = box
	b := box
	m.publishLocked(Event{Type: "sms", SMS: &b, Time: box.UpdatedAt})
}

// rebuildBox reads the SIM's messages from the store and publishes them.
func (m *Manager) rebuildBox(scope string, st baseline.Storage, errText string) {
	if scope == "" {
		m.setBox(SMSBox{Error: errText})
		return
	}
	parts, err := m.store.Parts(scope)
	if err != nil {
		m.setBox(SMSBox{SIM: scope, Storage: st, Error: "store: " + err.Error()})
		return
	}
	msgs := buildMessages(parts)
	sent, err := m.store.SentMessages(scope)
	if err != nil && errText == "" {
		errText = "store: " + err.Error()
	}
	for _, s := range sent {
		t := s.Time
		msgs = append(msgs, SMS{
			ID: "s-" + strconv.FormatUint(s.ID, 10), Direction: "out", Status: "sent",
			Peer: s.Peer, Time: &t, Text: s.Text, Parts: s.Parts, Have: s.Parts, sentID: s.ID,
		})
	}
	sortMessages(msgs)
	m.setBox(SMSBox{SIM: scope, Storage: st, Messages: msgs, Error: errText, AutoClean: m.autoClean})
}

// reclaim deletes received messages from the module once they are in the
// archive, like SimHolder's cleanup: each slot is read again and deleted
// only if it still holds exactly the archived PDU (the module reuses
// slots), with AT+CMGD=<index>,0 (that slot only). One try per part per
// connection; a failure leaves the message where it is. Called with smsMu
// held; returns whether anything was deleted.
func (m *Manager) reclaim(ctx context.Context, s *at.Session, scope string) bool {
	if !m.autoClean {
		return false
	}
	parts, err := m.store.Parts(scope)
	if err != nil {
		return false
	}
	cur := m.readStorage(ctx, s).Name
	inMem := cur
	var cleared []string
	for _, p := range parts {
		if p.Storage == "" || (p.Stat != 0 && p.Stat != 1) || m.reclaimTried[p.Hash] {
			continue // drafts / sent ones in the module are not ours to remove
		}
		m.reclaimTried[p.Hash] = true
		if !strings.EqualFold(inMem, p.Storage) {
			if r, ok := m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, p.Storage)); !ok || !r.OK() {
				continue
			}
			inMem = p.Storage
		}
		r, ok := m.exec(ctx, s, "AT+CMGR="+strconv.Itoa(p.Index))
		if !ok || !r.OK() {
			continue
		}
		if _, pdu, ok := baseline.ParseCMGR(r.Lines); !ok || store.HashPDU(pdu) != p.Hash {
			continue // the slot holds something else now
		}
		if r, ok := m.exec(ctx, s, fmt.Sprintf("AT+CMGD=%d,0", p.Index)); !ok || !r.OK() {
			m.cfg.Logf("sms: could not delete %s:%d from the module (%s); it stays there", p.Storage, p.Index, r.Final)
			continue
		}
		cleared = append(cleared, p.Hash)
	}
	if cur != "" && !strings.EqualFold(inMem, cur) {
		m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, cur))
	}
	if len(cleared) == 0 {
		return false
	}
	if err := m.store.ClearLocation(scope, cleared); err != nil {
		m.cfg.Logf("sms: store: %v", err)
	}
	m.cfg.Logf("sms: %d message part(s) archived and removed from the module", len(cleared))
	return true
}

func (m *Manager) curScope() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.scope
}

// kickSMS queues an SMS read for the serve loop.
func (m *Manager) kickSMS(job smsJob) {
	select {
	case m.smsJobs <- job:
	default:
	}
}

// smsSetup makes sure new messages are stored and announced with +CMTI.
func (m *Manager) smsSetup(ctx context.Context, s *at.Session) bool {
	m.smsMu.Lock()
	defer m.smsMu.Unlock()
	if r, ok := m.exec(ctx, s, "AT+CMGF=0"); !ok || !r.OK() {
		m.cfg.Logf("sms: module does not accept PDU mode (AT+CMGF=0); SMS disabled")
		return false
	}
	if r, ok := m.exec(ctx, s, "AT+CNMI?"); ok && r.OK() {
		if _, mt, err := baseline.ParseCNMI(r.Lines); err == nil && mt != 1 {
			if r, ok := m.exec(ctx, s, "AT+CNMI=2,1,0,0,0"); ok && r.OK() {
				m.cfg.Logf("sms: set AT+CNMI=2,1,0,0,0 so new messages are stored and announced (was mt=%d)", mt)
			}
		}
	}
	return true
}

// refreshScope re-reads the ICCID (the SIM may have been swapped) and
// returns the scope. Called with smsMu held.
func (m *Manager) refreshScope(ctx context.Context, s *at.Session) string {
	m.mu.Lock()
	id := m.state.Identity
	m.mu.Unlock()
	if r, ok := m.exec(ctx, s, baseline.ICCIDCommand); ok && r.OK() {
		if iccid := baseline.ParseICCID(r.Lines); iccid != "" && iccid != id.ICCID {
			id.ICCID = iccid
			m.setState(func(st *State) { st.Identity.ICCID = iccid })
		}
	}
	scope := scopeFor(id)
	m.mu.Lock()
	m.scope = scope
	m.mu.Unlock()
	return scope
}

func (m *Manager) readStorage(ctx context.Context, s *at.Session) baseline.Storage {
	var st baseline.Storage
	if r, ok := m.exec(ctx, s, "AT+CPMS?"); ok && r.OK() {
		st, _ = baseline.ParseCPMS(r.Lines)
	}
	return st
}

func (m *Manager) listStorage(ctx context.Context, s *at.Session, mem string) ([]store.Listed, error) {
	r, err := s.Exec(ctx, "AT+CMGL=4", 20*time.Second)
	if err != nil {
		return nil, err
	}
	if !r.OK() {
		return nil, fmt.Errorf("AT+CMGL=4: %s", r.Final)
	}
	var out []store.Listed
	for _, p := range baseline.ParseCMGL(r.Lines) {
		out = append(out, store.Listed{Storage: mem, Index: p.Index, Stat: p.Stat, PDU: p.PDU})
	}
	return out, nil
}

// fullSync lists the read storage (and extraMem, if a +CMTI named another
// one) and records it. Used on connect, after deletes and every 10 minutes,
// to notice messages deleted by something else.
func (m *Manager) fullSync(ctx context.Context, s *at.Session, extraMem string) {
	m.smsMu.Lock()
	defer m.smsMu.Unlock()
	if r, ok := m.exec(ctx, s, "AT+CMGF=0"); !ok || !r.OK() {
		m.rebuildBox(m.curScope(), baseline.Storage{}, "module does not support PDU-mode SMS")
		return
	}
	scope := m.refreshScope(ctx, s)
	st := m.readStorage(ctx, s)
	items, err := m.listStorage(ctx, s, st.Name)
	if err != nil {
		m.rebuildBox(scope, st, err.Error())
		return
	}
	listed := []string{st.Name}
	if extraMem != "" && st.Name != "" && !strings.EqualFold(extraMem, st.Name) {
		if r, ok := m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, extraMem)); ok && r.OK() {
			if more, err := m.listStorage(ctx, s, extraMem); err == nil {
				items = append(items, more...)
				listed = append(listed, extraMem)
			}
			m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, st.Name))
		}
	}
	errText := ""
	if err := m.store.SyncParts(scope, listed, items); err != nil {
		errText = "store: " + err.Error()
	} else if m.reclaim(ctx, s, scope) {
		st = m.readStorage(ctx, s)
	}
	m.rebuildBox(scope, st, errText)
}

// readOne reads just the message a +CMTI announced. Falls back to a full
// sync if the module will not read it on its own.
func (m *Manager) readOne(ctx context.Context, s *at.Session, mem string, index int) {
	done := func() bool {
		m.smsMu.Lock()
		defer m.smsMu.Unlock()
		if r, ok := m.exec(ctx, s, "AT+CMGF=0"); !ok || !r.OK() {
			return false
		}
		scope := m.curScope()
		st := m.readStorage(ctx, s)
		switched := mem != "" && st.Name != "" && !strings.EqualFold(mem, st.Name)
		if switched {
			if r, ok := m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, mem)); !ok || !r.OK() {
				return false
			}
		}
		r, ok := m.exec(ctx, s, "AT+CMGR="+strconv.Itoa(index))
		if switched {
			m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, st.Name))
		}
		if !ok || !r.OK() {
			return false
		}
		stat, pdu, ok := baseline.ParseCMGR(r.Lines)
		if !ok {
			return false
		}
		where := mem
		if where == "" {
			where = st.Name
		}
		if err := m.store.SyncParts(scope, nil, []store.Listed{{Storage: where, Index: index, Stat: stat, PDU: pdu}}); err != nil {
			m.cfg.Logf("sms: store: %v", err)
		} else {
			m.reclaim(ctx, s, scope)
		}
		st = m.readStorage(ctx, s) // usage changed
		m.rebuildBox(scope, st, "")
		return true
	}()
	if !done {
		m.fullSync(ctx, s, mem)
	}
}

// ErrSMSNotFound is returned for an unknown message id.
var ErrSMSNotFound = errors.New("message not found")

// ErrBadSMS means the number or text cannot be encoded.
var ErrBadSMS = errors.New("cannot send this message")

func (m *Manager) findSMS(id string) (SMS, bool) {
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, x := range m.box.Messages {
		if x.ID == id {
			return x, true
		}
	}
	return SMS{}, false
}

// SendSMS sends text to number, split into parts as needed, and records it.
func (m *Manager) SendSMS(ctx context.Context, number, text string) (SMS, error) {
	m.mu.Lock()
	s := m.sess
	m.mu.Unlock()
	if s == nil {
		return SMS{}, ErrNotConnected
	}
	number = strings.TrimSpace(number)
	parts, err := sms.EncodeSubmit(sms.SubmitOptions{
		Destination: number, Text: text, ConcatReference: uint16(rand.IntN(256)),
	})
	if err != nil {
		return SMS{}, fmt.Errorf("%w: %v", ErrBadSMS, err)
	}
	m.smsMu.Lock()
	defer m.smsMu.Unlock()
	if r, err := s.Exec(ctx, "AT+CMGF=0", m.cfg.CmdTimeout); err != nil || !r.OK() {
		return SMS{}, fmt.Errorf("AT+CMGF=0 failed: %v %s", err, r.Final)
	}
	for i, p := range parts {
		hexPDU := p.Hex
		r, err := s.ExecPrompt(ctx, fmt.Sprintf("AT+CMGS=%d", p.TPDULength), 90*time.Second,
			func() (string, bool) { return hexPDU, false })
		if err != nil {
			return SMS{}, fmt.Errorf("part %d/%d: %w", i+1, len(parts), err)
		}
		if !r.OK() {
			return SMS{}, fmt.Errorf("part %d/%d: %s", i+1, len(parts), r.Final)
		}
	}
	now := time.Now()
	scope := m.curScope()
	id, err := m.store.AddSent(scope, store.Sent{Peer: number, Text: text, Parts: len(parts), Time: now})
	if err != nil {
		m.cfg.Logf("sms: sent, but could not record it: %v", err)
	}
	box := m.SMS()
	m.rebuildBox(scope, box.Storage, box.Error)
	return SMS{ID: "s-" + strconv.FormatUint(id, 10), Direction: "out", Status: "sent", Peer: number,
		Time: &now, Text: text, Parts: len(parts), Have: len(parts)}, nil
}

// DeleteSMS deletes a message: from the module (all its parts) and from the
// archive. A message that is only in the archive can be deleted offline.
func (m *Manager) DeleteSMS(ctx context.Context, id string) error {
	target, ok := m.findSMS(id)
	if !ok {
		return ErrSMSNotFound
	}
	scope := m.curScope()
	box := m.SMS()
	if target.sentID > 0 {
		if _, err := m.store.DeleteSent(scope, target.sentID); err != nil {
			return err
		}
		m.rebuildBox(scope, box.Storage, box.Error)
		return nil
	}
	if len(target.Locations) == 0 {
		if err := m.store.DeleteParts(scope, target.hashes); err != nil {
			return err
		}
		m.rebuildBox(scope, box.Storage, box.Error)
		return nil
	}

	m.mu.Lock()
	s := m.sess
	m.mu.Unlock()
	if s == nil {
		return ErrNotConnected
	}
	m.smsMu.Lock()
	cur := m.readStorage(ctx, s).Name
	var failed []string
	byStorage := map[string][]int{}
	for _, l := range target.Locations {
		byStorage[l.Storage] = append(byStorage[l.Storage], l.Index)
	}
	for mem, idxs := range byStorage {
		switched := cur != "" && !strings.EqualFold(cur, mem)
		if switched {
			m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, mem))
		}
		for _, idx := range idxs {
			if r, ok := m.exec(ctx, s, "AT+CMGD="+strconv.Itoa(idx)); !ok || !r.OK() {
				failed = append(failed, fmt.Sprintf("%s:%d (%s)", mem, idx, r.Final))
			}
		}
		if switched {
			m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, cur))
		}
	}
	m.smsMu.Unlock()
	if len(failed) == 0 {
		if err := m.store.DeleteParts(scope, target.hashes); err != nil {
			return err
		}
	}
	m.kickSMS(smsJob{full: true}) // re-check what is left in the module
	if len(failed) > 0 {
		return fmt.Errorf("could not delete %s; kept in the archive", strings.Join(failed, ", "))
	}
	return nil
}

// MarkSMSRead clears the unread mark of a message.
func (m *Manager) MarkSMSRead(id string) error {
	target, ok := m.findSMS(id)
	if !ok {
		return ErrSMSNotFound
	}
	if target.sentID > 0 || !target.Unread {
		return nil
	}
	scope := m.curScope()
	if err := m.store.MarkRead(scope, target.hashes); err != nil {
		return err
	}
	box := m.SMS()
	m.rebuildBox(scope, box.Storage, box.Error)
	return nil
}
