package device

import (
	"context"
	"fmt"
	"time"

	"github.com/modemist/modemist/internal/baseline"
)

// radioTimeout: AT+CFUN can take several seconds while the module detaches.
const radioTimeout = 15 * time.Second

// SetRadio turns the radio on (AT+CFUN=1) or off (AT+CFUN=4, airplane mode:
// the SIM, stored messages and AT keep working). Standard 3GPP, so it works
// without a profile. Turning it off is remembered as the user's choice, so
// the setup check does not suggest turning it straight back on. Returns the
// +CFUN value read back afterwards.
func (m *Manager) SetRadio(ctx context.Context, on bool) (int, error) {
	_, s := m.current()
	if s == nil {
		return 0, ErrNotConnected
	}
	cmd := "AT+CFUN=4"
	if on {
		cmd = "AT+CFUN=1"
	}
	r, err := s.Exec(ctx, cmd, radioTimeout)
	if err != nil {
		return 0, err
	}
	if !r.OK() {
		return 0, fmt.Errorf("%s: %s", cmd, r.Final)
	}
	n := 4
	if on {
		n = 1
	}
	if r, ok := m.exec(ctx, s, "AT+CFUN?"); ok && r.OK() {
		if v, err := baseline.ParseCFUN(r.Lines); err == nil {
			n = v
		}
	}
	m.setState(func(st *State) {
		st.Radio = &n
		st.RadioOffByUser = !on
	})
	m.Refresh()
	return n, nil
}
