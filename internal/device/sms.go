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
)

// SMS is one message as the UI shows it. Long messages are already joined.
type SMS struct {
	ID        string     `json:"id"`                // "ME:3" (lowest index) or "sent:2"
	Storage   string     `json:"storage,omitempty"` // module memory, empty for the sent log
	Indices   []int      `json:"indices,omitempty"`
	Direction string     `json:"direction"` // "in" or "out"
	Status    string     `json:"status"`    // "received", "draft", "sent"
	Unread    bool       `json:"unread,omitempty"`
	Peer      string     `json:"peer"`
	Time      *time.Time `json:"time,omitempty"`
	Text      string     `json:"text"`
	Parts     int        `json:"parts"` // parts expected
	Have      int        `json:"have"`  // parts present
	Error     string     `json:"error,omitempty"`
}

// SMSBox is the message list plus storage usage.
type SMSBox struct {
	Storage   baseline.Storage `json:"storage"`
	Messages  []SMS            `json:"messages"`
	Error     string           `json:"error,omitempty"`
	UpdatedAt time.Time        `json:"updated_at"`
}

// listed is one PDU read from module storage.
type listed struct {
	storage string
	baseline.ListedPDU
}

func statusName(stat int) (direction, status string) {
	switch stat {
	case 2:
		return "out", "draft"
	case 3:
		return "out", "sent"
	}
	return "in", "received"
}

func storageKey(mem string, index int) string { return mem + ":" + strconv.Itoa(index) }

// buildMessages decodes listed PDUs and joins the parts of long messages.
// Missing parts are shown as "[…]" so nothing silently disappears.
func buildMessages(items []listed, unseen map[string]bool) []SMS {
	type part struct {
		seq  int
		text string
		item listed
	}
	type group struct {
		msg   SMS
		total int
		parts []part
	}
	groups := map[string]*group{}
	var order []string
	var out []SMS

	for _, it := range items {
		dir, status := statusName(it.Stat)
		base := SMS{
			Storage: it.storage, Indices: []int{it.Index}, Direction: dir, Status: status,
			ID: storageKey(it.storage, it.Index), Parts: 1, Have: 1,
			Unread: unseen[storageKey(it.storage, it.Index)],
		}
		m, err := sms.DecodeHexPDU(it.PDU)
		if err != nil {
			base.Error = "cannot decode: " + err.Error()
			out = append(out, base)
			continue
		}
		base.Peer = m.Peer.Value
		if m.ServiceCenterTime != nil {
			t := m.ServiceCenterTime.Time
			base.Time = &t
		}
		text := m.Text
		if m.Alphabet == sms.Alphabet8Bit {
			text = fmt.Sprintf("[binary message, %d bytes]", len(m.Binary))
		}
		if m.Type == sms.MessageStatusReport {
			base.Direction, base.Status = "in", "report"
			text = "[delivery report]"
		}
		if m.Header == nil || m.Header.Concatenation == nil {
			base.Text = text
			out = append(out, base)
			continue
		}
		c := m.Header.Concatenation
		key := fmt.Sprintf("%s|%s|%s|%d|%d|%v", it.storage, m.Type, base.Peer, c.Reference, c.Total, c.SixteenBit)
		g, ok := groups[key]
		if !ok {
			g = &group{msg: base, total: c.Total}
			groups[key] = g
			order = append(order, key)
		}
		g.parts = append(g.parts, part{seq: c.Sequence, text: text, item: it})
	}

	for _, key := range order {
		g := groups[key]
		sort.Slice(g.parts, func(i, j int) bool { return g.parts[i].seq < g.parts[j].seq })
		m := g.msg
		m.Indices = nil
		m.Unread = false
		var b strings.Builder
		have := map[int]bool{}
		next := 1
		for _, p := range g.parts {
			if have[p.seq] {
				continue // duplicate part
			}
			have[p.seq] = true
			for ; next < p.seq; next++ {
				b.WriteString("[…]")
			}
			b.WriteString(p.text)
			next = p.seq + 1
			m.Indices = append(m.Indices, p.item.Index)
			if unseen[storageKey(p.item.storage, p.item.Index)] {
				m.Unread = true
			}
		}
		for ; next <= g.total; next++ {
			b.WriteString("[…]")
		}
		sort.Ints(m.Indices)
		m.ID = storageKey(m.Storage, m.Indices[0])
		m.Text = b.String()
		m.Parts, m.Have = g.total, len(have)
		out = append(out, m)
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
	m.mu.Lock()
	defer m.mu.Unlock()
	old, _ := json.Marshal(SMSBox{Storage: m.box.Storage, Messages: m.box.Messages, Error: m.box.Error})
	cur, _ := json.Marshal(SMSBox{Storage: box.Storage, Messages: box.Messages, Error: box.Error})
	if string(old) == string(cur) {
		return
	}
	box.UpdatedAt = time.Now()
	m.box = box
	b := box
	m.publishLocked(Event{Type: "sms", SMS: &b, Time: box.UpdatedAt})
}

// composeBox merges module messages with the in-memory sent log.
func (m *Manager) composeBox(st baseline.Storage, msgs []SMS, errText string) SMSBox {
	m.mu.Lock()
	all := append(msgs, m.sent...)
	m.mu.Unlock()
	sortMessages(all)
	if all == nil {
		all = []SMS{}
	}
	return SMSBox{Storage: st, Messages: all, Error: errText}
}

// smsSetup makes sure new messages are stored and announced with +CMTI.
func (m *Manager) smsSetup(ctx context.Context, s *at.Session) {
	m.smsMu.Lock()
	defer m.smsMu.Unlock()
	if r, ok := m.exec(ctx, s, "AT+CMGF=0"); !ok || !r.OK() {
		m.cfg.Logf("sms: module does not accept PDU mode (AT+CMGF=0); SMS disabled")
		return
	}
	if r, ok := m.exec(ctx, s, "AT+CNMI?"); ok && r.OK() {
		if _, mt, err := baseline.ParseCNMI(r.Lines); err == nil && mt != 1 {
			if r, ok := m.exec(ctx, s, "AT+CNMI=2,1,0,0,0"); ok && r.OK() {
				m.cfg.Logf("sms: set AT+CNMI=2,1,0,0,0 so new messages are stored and announced (was mt=%d)", mt)
			}
		}
	}
}

func (m *Manager) listStorage(ctx context.Context, s *at.Session, mem string) ([]listed, error) {
	r, err := s.Exec(ctx, "AT+CMGL=4", 20*time.Second)
	if err != nil {
		return nil, err
	}
	if !r.OK() {
		return nil, fmt.Errorf("AT+CMGL=4: %s", r.Final)
	}
	var out []listed
	for _, p := range baseline.ParseCMGL(r.Lines) {
		out = append(out, listed{storage: mem, ListedPDU: p})
	}
	return out, nil
}

// refreshSMS re-reads the message list. extraMem is a storage named by a
// +CMTI that is not the current read storage.
func (m *Manager) refreshSMS(ctx context.Context, s *at.Session, extraMem string) {
	m.smsMu.Lock()
	defer m.smsMu.Unlock()
	if r, ok := m.exec(ctx, s, "AT+CMGF=0"); !ok || !r.OK() {
		m.setBox(m.composeBox(baseline.Storage{}, nil, "module does not support PDU-mode SMS"))
		return
	}
	var st baseline.Storage
	if r, ok := m.exec(ctx, s, "AT+CPMS?"); ok && r.OK() {
		st, _ = baseline.ParseCPMS(r.Lines)
	}
	items, err := m.listStorage(ctx, s, st.Name)
	if err != nil {
		m.setBox(m.composeBox(st, nil, err.Error()))
		return
	}
	if extraMem != "" && st.Name != "" && !strings.EqualFold(extraMem, st.Name) {
		if r, ok := m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, extraMem)); ok && r.OK() {
			more, err := m.listStorage(ctx, s, extraMem)
			if err == nil {
				items = append(items, more...)
			}
			m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, st.Name))
		}
	}

	m.mu.Lock()
	for _, it := range items {
		if it.Stat == 0 { // listing marks them read in the module; remember here
			m.unseen[storageKey(it.storage, it.Index)] = true
		}
	}
	unseen := make(map[string]bool, len(m.unseen))
	for k, v := range m.unseen {
		unseen[k] = v
	}
	m.mu.Unlock()
	m.setBox(m.composeBox(st, buildMessages(items, unseen), ""))
}

// ErrSMSNotFound is returned for an unknown message id.
var ErrSMSNotFound = errors.New("message not found")

// ErrBadSMS means the number or text cannot be encoded.
var ErrBadSMS = errors.New("cannot send this message")

// SendSMS sends text to number, split into parts as needed. Sent messages
// are kept in memory only (they are not stored in the module).
func (m *Manager) SendSMS(ctx context.Context, number, text string) (SMS, error) {
	m.mu.Lock()
	s := m.sess
	m.mu.Unlock()
	if s == nil {
		return SMS{}, ErrNotConnected
	}
	parts, err := sms.EncodeSubmit(sms.SubmitOptions{
		Destination: strings.TrimSpace(number), Text: text, ConcatReference: uint16(rand.IntN(256)),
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
	m.mu.Lock()
	m.sentSeq++
	msg := SMS{
		ID: "sent:" + strconv.Itoa(m.sentSeq), Direction: "out", Status: "sent", Peer: strings.TrimSpace(number),
		Time: &now, Text: text, Parts: len(parts), Have: len(parts),
	}
	m.sent = append(m.sent, msg)
	m.mu.Unlock()
	m.republish()
	return msg, nil
}

// republish rebuilds the box from the module messages already read plus the
// current sent log, without talking to the module.
func (m *Manager) republish() {
	m.mu.Lock()
	box := m.box
	m.mu.Unlock()
	var mods []SMS
	for _, x := range box.Messages {
		if x.Storage != "" {
			mods = append(mods, x)
		}
	}
	m.setBox(m.composeBox(box.Storage, mods, box.Error))
}

// DeleteSMS deletes a message (all its parts) from the module, or drops it
// from the sent log.
func (m *Manager) DeleteSMS(ctx context.Context, id string) error {
	m.mu.Lock()
	s := m.sess
	var target *SMS
	for i := range m.box.Messages {
		if m.box.Messages[i].ID == id {
			t := m.box.Messages[i]
			target = &t
		}
	}
	if target != nil && target.Storage == "" {
		for i := range m.sent {
			if m.sent[i].ID == id {
				m.sent = append(m.sent[:i], m.sent[i+1:]...)
				break
			}
		}
	}
	m.mu.Unlock()
	if target == nil {
		return ErrSMSNotFound
	}
	if target.Storage == "" {
		m.republish()
		return nil
	}
	if s == nil {
		return ErrNotConnected
	}
	m.smsMu.Lock()
	cur := ""
	if r, ok := m.exec(ctx, s, "AT+CPMS?"); ok && r.OK() {
		if st, err := baseline.ParseCPMS(r.Lines); err == nil {
			cur = st.Name
		}
	}
	switched := cur != "" && !strings.EqualFold(cur, target.Storage)
	if switched {
		m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, target.Storage))
	}
	var failed []string
	for _, idx := range target.Indices {
		if r, ok := m.exec(ctx, s, "AT+CMGD="+strconv.Itoa(idx)); !ok || !r.OK() {
			failed = append(failed, fmt.Sprintf("%d (%s)", idx, r.Final))
		}
		m.mu.Lock()
		delete(m.unseen, storageKey(target.Storage, idx))
		m.mu.Unlock()
	}
	if switched {
		m.exec(ctx, s, fmt.Sprintf(`AT+CPMS="%s"`, cur))
	}
	m.smsMu.Unlock()
	m.kickSMS("")
	if len(failed) > 0 {
		return fmt.Errorf("could not delete index %s", strings.Join(failed, ", "))
	}
	return nil
}

// MarkSMSRead clears the unread mark of a message.
func (m *Manager) MarkSMSRead(id string) error {
	m.mu.Lock()
	var target *SMS
	for i := range m.box.Messages {
		if m.box.Messages[i].ID == id {
			target = &m.box.Messages[i]
		}
	}
	if target == nil {
		m.mu.Unlock()
		return ErrSMSNotFound
	}
	for _, idx := range target.Indices {
		delete(m.unseen, storageKey(target.Storage, idx))
	}
	box := m.box
	box.Messages = append([]SMS(nil), m.box.Messages...)
	for i := range box.Messages {
		if box.Messages[i].ID == id {
			box.Messages[i].Unread = false
		}
	}
	m.mu.Unlock()
	m.setBox(box)
	return nil
}

func (m *Manager) kickSMS(mem string) {
	select {
	case m.smsKick <- mem:
	default:
	}
}
