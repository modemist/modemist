package device

import (
	"context"
	"errors"
	"fmt"
	"regexp"
	"strings"

	"github.com/modemist/modemist/internal/baseline"
	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/internal/profile"
)

// APNSettings is the data context's APN and login.
type APNSettings struct {
	CID         int    `json:"cid"`
	Type        string `json:"type"` // IP, IPV6, IPV4V6
	APN         string `json:"apn"`
	Auth        string `json:"auth,omitempty"` // none, pap, chap, pap_chap; empty = could not be read
	Username    string `json:"username,omitempty"`
	PasswordSet bool   `json:"password_set,omitempty"` // only when the module gives the password back
	// Contexts: every defined context; IMS / emergency ones are marked and
	// are never changed here.
	Contexts []baseline.PDPContext `json:"contexts"`
	// RestartNeeded: after a change, it takes effect once the module
	// connects again (restart it).
	RestartNeeded bool `json:"restart_needed,omitempty"`
}

// APNChange is what SetAPN writes. Auth "" leaves the login as it is.
type APNChange struct {
	CID      *int   `json:"cid,omitempty"`  // default: the data context
	APN      string `json:"apn"`            // "" lets the network choose
	Type     string `json:"type,omitempty"` // default: the context's type, else IPV4V6
	Auth     string `json:"auth,omitempty"` // none, pap, chap, pap_chap
	Username string `json:"username,omitempty"`
	Password string `json:"password,omitempty"`
}

// APNError is a change that is not accepted (nothing was sent).
type APNError struct{ Reason string }

func (e *APNError) Error() string { return e.Reason }

var (
	apnName   = regexp.MustCompile(`^([A-Za-z0-9][A-Za-z0-9.-]{0,62})?$`)
	loginText = regexp.MustCompile(`^[\x20\x21\x23-\x3A\x3C-\x5B\x5D-\x7E]{0,64}$`)
	pdpNumber = map[string]int{"IP": 1, "IPV6": 2, "IPV4V6": 3}
)

// APN reads the data context and its login. The login comes from the
// profile's apn_auth feature when it has a query, else AT+CGAUTH?.
func (m *Manager) APN(ctx context.Context) (APNSettings, error) {
	_, s := m.current()
	if s == nil {
		return APNSettings{}, ErrNotConnected
	}
	r, err := s.Exec(ctx, "AT+CGDCONT?", radioTimeout)
	if err != nil {
		return APNSettings{}, err
	}
	if !r.OK() {
		return APNSettings{}, fmt.Errorf("AT+CGDCONT?: %s", r.Final)
	}
	d := &DataState{Contexts: baseline.ParseCGDCONT(r.Lines)}
	if r, ok := m.exec(ctx, s, "AT+CGACT?"); ok && r.OK() {
		act := baseline.ParseCGACT(r.Lines)
		for i := range d.Contexts {
			d.Contexts[i].Active = act[d.Contexts[i].CID]
		}
	}
	out := APNSettings{Contexts: d.Contexts, CID: 1, Type: "IPV4V6"}
	if c := d.DataContext(); c != nil {
		out.CID, out.Type, out.APN = c.CID, c.Type, c.APN
	}
	if a, ok := m.readAuth(ctx, out.CID); ok {
		out.Auth = baseline.AuthNames[a.Protocol]
		out.Username = a.Username
		out.PasswordSet = a.Password != ""
	}
	return out, nil
}

// readAuth reads one context's login.
func (m *Manager) readAuth(ctx context.Context, cid int) (baseline.Auth, bool) {
	p, s := m.current()
	if p != nil && p.Features["apn_auth"] != nil && len(p.Features["apn_auth"].Query) > 0 {
		res, err := m.QueryFeature(ctx, "apn_auth")
		if err != nil {
			return baseline.Auth{}, false
		}
		for _, rec := range res.Records {
			if n, ok := profile.AsInt(rec["cid"]); !ok || n != cid {
				continue
			}
			prot, _ := profile.AsInt(rec["auth"])
			a := baseline.Auth{CID: cid, Protocol: prot}
			a.Username, _ = rec["username"].(string)
			a.Password, _ = rec["password"].(string)
			return a, true
		}
		return baseline.Auth{}, false
	}
	if s == nil {
		return baseline.Auth{}, false
	}
	r, ok := m.exec(ctx, s, "AT+CGAUTH?")
	if !ok || !r.OK() {
		return baseline.Auth{}, false
	}
	a, found := baseline.ParseCGAUTH(r.Lines)[cid]
	if !found {
		// No line for the context: no login set.
		return baseline.Auth{CID: cid}, true
	}
	return a, true
}

// SetAPN writes the APN (standard AT+CGDCONT) and, when Auth is given, the
// login: the profile's apn_auth feature (e.g. Quectel AT+QICSGP), else the
// standard AT+CGAUTH. IMS and emergency contexts are refused. The password
// never appears in errors. It takes effect after the module reconnects.
func (m *Manager) SetAPN(ctx context.Context, ch APNChange) (APNSettings, error) {
	p, s := m.current()
	if s == nil {
		return APNSettings{}, ErrNotConnected
	}
	ch.Type = strings.ToUpper(strings.TrimSpace(ch.Type))
	ch.APN = strings.TrimSpace(ch.APN)
	switch {
	case !apnName.MatchString(ch.APN):
		return APNSettings{}, &APNError{"the APN may hold letters, digits, dots and dashes only (up to 63)"}
	case ch.Type != "" && pdpNumber[ch.Type] == 0:
		return APNSettings{}, &APNError{"type must be IP, IPV6 or IPV4V6"}
	case !loginText.MatchString(ch.Username) || !loginText.MatchString(ch.Password):
		return APNSettings{}, &APNError{`username and password: up to 64 printable ASCII characters, without " \ ;`}
	}
	prot := -1
	if ch.Auth != "" {
		n, ok := baseline.AuthNumber(ch.Auth)
		if !ok {
			return APNSettings{}, &APNError{"auth must be none, pap, chap or pap_chap"}
		}
		prot = n
		if n == 0 {
			ch.Username, ch.Password = "", ""
		}
	}
	cur, err := m.APN(ctx)
	if err != nil {
		return APNSettings{}, err
	}
	cid, typ := cur.CID, cur.Type
	if ch.CID != nil {
		cid, typ = *ch.CID, ""
		if cid < 1 || cid > 24 {
			return APNSettings{}, &APNError{"cid must be 1-24"}
		}
		for _, c := range cur.Contexts {
			if c.CID == cid {
				typ = c.Type
			}
		}
	}
	for _, c := range cur.Contexts {
		if c.CID == cid && c.IMS {
			return APNSettings{}, &APNError{fmt.Sprintf("context %d carries IMS / emergency calls (%s); it is not changed here", cid, c.APN)}
		}
	}
	if baseline.IsIMSAPN(ch.APN) {
		return APNSettings{}, &APNError{"that is an IMS / emergency APN, not one for data"}
	}
	if ch.Type != "" {
		typ = ch.Type
	}
	if pdpNumber[typ] == 0 {
		typ = "IPV4V6"
	}

	cmds := []string{fmt.Sprintf(`AT+CGDCONT=%d,"%s","%s"`, cid, typ, ch.APN)}
	secret := ""
	if prot >= 0 {
		secret = ch.Password
		if p != nil && p.Features["apn_auth"] != nil && p.Features["apn_auth"].Set["default"] != nil {
			built, err := p.BuildSet("apn_auth", "default", map[string]any{
				"cid": cid, "pdp": pdpNumber[typ], "apn": ch.APN,
				"username": ch.Username, "password": ch.Password, "auth": prot,
			})
			if err != nil {
				return APNSettings{}, &APNError{redact(err.Error(), secret)}
			}
			cmds = append(cmds, built...)
		} else if prot == 0 {
			cmds = append(cmds, fmt.Sprintf("AT+CGAUTH=%d,0", cid))
		} else {
			cmds = append(cmds, fmt.Sprintf(`AT+CGAUTH=%d,%d,"%s","%s"`, cid, prot, ch.Username, ch.Password))
		}
	}
	for _, c := range cmds {
		if f := m.guardFor(p, c); f.Level >= guard.Warn {
			return APNSettings{}, &APNError{"refused by the safety rules: " + f.Reason}
		}
	}
	for _, c := range cmds {
		r, err := s.Exec(ctx, c, radioTimeout)
		if err != nil {
			return APNSettings{}, errors.New(redact(fmt.Sprintf("%s: %v", c, err), secret))
		}
		if !r.OK() {
			return APNSettings{}, errors.New(redact(fmt.Sprintf("%s: %s", c, r.Final), secret))
		}
	}
	m.Refresh()
	out, err := m.APN(ctx)
	out.RestartNeeded = true
	return out, err
}

// redact hides a password in a message.
func redact(msg, secret string) string {
	if secret == "" {
		return msg
	}
	return strings.ReplaceAll(msg, secret, "***")
}
