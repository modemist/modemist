package voice

import (
	"context"
	"fmt"
	"regexp"
	"strings"
	"time"

	"github.com/modemist/modemist/internal/profile"
)

// uacAT: the vendor's AT commands put the call sound on a USB sound card
// (case ①; e.g. RM500Q: the usbcfg USB-audio switch once, AT+QPCMV=1,2 after
// every boot, manual 11.12). Settings in the profile's voice section:
//
//	usb_config: AT+QCFG="usbcfg"   # reads "<name>",<VID>,<PID>,<switch>,...
//	usb_audio_field: 7              # which switch (1-based, after VID and PID) is USB audio
//	each_boot: ['AT+QPCMV=1,2']     # sent after every connect (not saved by the module)
//	check:                          # optional read-back
//	  command: AT+QPCMV?
//	  want: "+QPCMV: 1,2"
//
// Turning the switch on rewrites the whole composition, so the command is
// built from the value just read with only that one switch changed; it is
// risky (a wrong composition hides the module) and needs a restart.
type uacAT struct{}

type uacParams struct {
	usbConfig string
	field     int
	eachBoot  []string
	check     string
	checkWant string
}

var atCommand = regexp.MustCompile(`^AT[A-Z0-9+&$#^%*=?",._:-]*$`)

func parseUAC(v *profile.Voice) (uacParams, error) {
	var p uacParams
	for k := range v.Params {
		switch k {
		case "usb_config", "usb_audio_field", "each_boot", "check":
		default:
			return p, fmt.Errorf("unknown setting %q", k)
		}
	}
	var ok bool
	if p.usbConfig, ok = v.Params["usb_config"].(string); !ok || !atCommand.MatchString(strings.ToUpper(p.usbConfig)) {
		return p, fmt.Errorf("usb_config must be the AT command that reads the USB composition")
	}
	if p.field, ok = v.Params["usb_audio_field"].(int); !ok || p.field < 1 || p.field > 16 {
		return p, fmt.Errorf("usb_audio_field must be 1-16")
	}
	if raw, has := v.Params["each_boot"]; has {
		list, ok := raw.([]any)
		if !ok {
			return p, fmt.Errorf("each_boot must be a list of AT commands")
		}
		for _, x := range list {
			c, ok := x.(string)
			if !ok || !atCommand.MatchString(strings.ToUpper(c)) {
				return p, fmt.Errorf("each_boot: %v is not an AT command", x)
			}
			p.eachBoot = append(p.eachBoot, c)
		}
	}
	if raw, has := v.Params["check"]; has {
		m, ok := raw.(map[string]any)
		cmd, ok1 := m["command"].(string)
		want, ok2 := m["want"].(string)
		if !ok || !ok1 || !ok2 || len(m) != 2 || !atCommand.MatchString(strings.ToUpper(cmd)) || want == "" {
			return p, fmt.Errorf("check must be {command: <AT read command>, want: <text in the answer>}")
		}
		p.check, p.checkWant = cmd, want
	}
	return p, nil
}

func (uacAT) CheckParams(v *profile.Voice) error {
	_, err := parseUAC(v)
	return err
}

// composition is the answer to the usb_config command.
type composition struct {
	head     string   // the command's response prefix and name, e.g. +QCFG: "usbcfg"
	vid, pid string   // as read (0x2C7C)
	switches []string // as read
}

var hexID = regexp.MustCompile(`^0[xX][0-9A-Fa-f]{1,4}$`)

// readComposition sends the read command and finds the line with the
// composition: <prefix>: "<name>",<VID>,<PID>,<0|1>,...
func readComposition(ctx context.Context, m Module, cmd string) (composition, error) {
	r, err := m.Exec(ctx, cmd, 5*time.Second)
	if err != nil {
		return composition{}, err
	}
	if !r.OK() {
		return composition{}, fmt.Errorf("%s: %s", cmd, r.Final)
	}
	for _, l := range r.Lines {
		i := strings.Index(l, ":")
		if i < 0 {
			continue
		}
		parts := strings.Split(l[i+1:], ",")
		for j := range parts {
			parts[j] = strings.TrimSpace(parts[j])
		}
		if len(parts) < 4 || !strings.HasPrefix(parts[0], `"`) || !hexID.MatchString(parts[1]) || !hexID.MatchString(parts[2]) {
			continue
		}
		c := composition{head: l[:i+1] + " " + parts[0], vid: parts[1], pid: parts[2], switches: parts[3:]}
		for _, s := range c.switches {
			if s != "0" && s != "1" {
				return composition{}, fmt.Errorf("unexpected USB composition %q", l)
			}
		}
		return c, nil
	}
	return composition{}, fmt.Errorf("%s: no USB composition in the answer", cmd)
}

func (uacAT) Status(ctx context.Context, m Module, v *profile.Voice) Status {
	return uacStatus(ctx, m, v, false)
}

func (uacAT) Prepare(ctx context.Context, m Module, v *profile.Voice) Status {
	return uacStatus(ctx, m, v, true)
}

func uacStatus(ctx context.Context, m Module, v *profile.Voice, send bool) Status {
	p, _ := parseUAC(v) // checked by run
	c, err := readComposition(ctx, m, p.usbConfig)
	if err != nil {
		return Status{State: StateError, Reason: err.Error()}
	}
	if p.field > len(c.switches) {
		return Status{State: StateError, Reason: fmt.Sprintf("the USB composition has %d switches, the profile names switch %d", len(c.switches), p.field)}
	}
	if c.switches[p.field-1] != "1" {
		next := append([]string(nil), c.switches...)
		next[p.field-1] = "1"
		cmd := fmt.Sprintf("%s,%s,%s,%s", p.usbConfig, c.vid, c.pid, strings.Join(next, ","))
		return Status{State: StateNeedsSetup, Reason: "the module's USB sound card is off", Steps: []Step{{
			ID: "usb_audio", Title: "Turn on the module's USB sound card", Commands: []string{cmd}, Restart: true, Risky: true,
			Why: "rewrites the module's USB composition (only the sound-card switch changes); a wrong composition can hide the module from this computer",
		}}}
	}
	if send {
		for _, cmd := range p.eachBoot {
			r, err := m.Exec(ctx, cmd, 5*time.Second)
			if err != nil {
				return Status{State: StateError, Reason: fmt.Sprintf("%s: %v", cmd, err)}
			}
			if !r.OK() {
				return Status{State: StateError, Reason: fmt.Sprintf("%s: %s", cmd, r.Final)}
			}
		}
	}
	if p.check != "" {
		r, err := m.Exec(ctx, p.check, 5*time.Second)
		if err != nil || !r.OK() || !strings.Contains(strings.ReplaceAll(r.Text(), " ", ""), strings.ReplaceAll(p.checkWant, " ", "")) {
			why := "the module's call sound is not switched to USB yet"
			if !send {
				why += " (it is sent after every connect)"
			}
			return Status{State: StateError, Reason: why}
		}
	}
	return Status{State: StateModuleReady, Reason: "the module hands the call sound to its USB sound card; Modemist does not carry it to this computer's speaker and microphone yet"}
}
