// Package setup is the setup wizard: it checks a module with read-only
// commands, lists what is already right and what it suggests changing for
// this computer, and (only after the user confirms) applies the fixes with
// one reboot at the end. What counts as right for a feature comes from the
// module profile's wizard blocks; this package decides when each applies.
// See TR3600-5G-Box/setup-wizard-plan-v0.2.md.
package setup

import (
	"context"
	"errors"
	"fmt"
	"slices"
	"strings"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/internal/hostnet"
	"github.com/modemist/modemist/internal/profile"
)

// Module is what the wizard needs from a module's manager.
type Module interface {
	State() device.State
	Profile() *profile.Profile
	QueryFeature(ctx context.Context, name string) (profile.Result, error)
	PlanSet(name, variant string, params map[string]any) (device.SetPlan, error)
	SetFeature(ctx context.Context, name, variant string, params map[string]any, force bool) (device.SetResult, error)
	Exec(ctx context.Context, cmd string, timeout time.Duration, force bool, text string) (at.Response, error)
	SMS() device.SMSBox
}

// Status of one check.
type Status string

const (
	OK      Status = "ok"      // already right
	Suggest Status = "suggest" // a fix is offered
	Info    Status = "info"    // something to know; nothing Modemist can change
	Wait    Status = "wait"    // too early to tell (searching for the network)
	Skip    Status = "skip"    // does not apply here
	Failed  Status = "error"   // the check itself failed
)

// Fix is what applying a suggestion would do.
type Fix struct {
	Feature  string         `json:"feature,omitempty"` // empty: standard commands sent as they are
	Variant  string         `json:"variant,omitempty"`
	Params   map[string]any `json:"params,omitempty"`
	Commands []string       `json:"commands"`
	Reboot   bool           `json:"reboot,omitempty"`
	Level    string         `json:"level,omitempty"` // "warning" / "danger": the user confirms it once more
	Reason   string         `json:"reason,omitempty"`
	// Inputs the user has to fill in; {name} in Commands is replaced with
	// the checked value when the fix is applied.
	Inputs []Input `json:"inputs,omitempty"`
}

// Input is one value a fix needs from the user.
type Input struct {
	Name    string `json:"name"`
	Label   string `json:"label"`
	Value   string `json:"value,omitempty"` // current value, as a starting point
	Pattern string `json:"pattern"`         // what is accepted (a regexp)
	Hint    string `json:"hint,omitempty"`
}

// Item is one check.
type Item struct {
	ID          string `json:"id"`
	Title       string `json:"title"`
	Status      Status `json:"status"`
	Value       string `json:"value,omitempty"`  // what the module has now
	Advice      string `json:"advice,omitempty"` // what to do, or why
	Fix         *Fix   `json:"fix,omitempty"`
	Dismissible bool   `json:"dismissible,omitempty"` // "don't show again" makes sense
	Dismissed   bool   `json:"dismissed,omitempty"`
}

// Options are the wizard's settings for this program.
type Options struct {
	Host Host
	// Pinned: the program was started for one device by VID:PID or
	// interface number; a USB mode change may make it lose the module.
	Pinned string
	// RegisterWait: how long to search before suggesting band / mode
	// resets; IMSWait: how long after registering before judging IMS.
	RegisterWait time.Duration
	IMSWait      time.Duration
	// DataWait: how long after registering the module gets to connect
	// before the wizard asks about the APN.
	DataWait time.Duration
	// HotC: at or above this temperature the radio is not switched on.
	HotC float64
	// Store keeps "don't show again" and "first seen" per module on this
	// computer (nil = only while the program runs).
	Store Store
	// NICs finds this computer's network interfaces of a USB device
	// (default: hostnet.ForUSB).
	NICs func(device.Info) ([]hostnet.NIC, error)
}

func (o *Options) defaults() {
	if o.Host.Kind == "" {
		o.Host = DetectHost()
	}
	if o.RegisterWait <= 0 {
		o.RegisterWait = 60 * time.Second
	}
	if o.IMSWait <= 0 {
		o.IMSWait = 30 * time.Second
	}
	if o.DataWait <= 0 {
		o.DataWait = 30 * time.Second
	}
	if o.HotC <= 0 {
		o.HotC = 75
	}
	if o.NICs == nil {
		o.NICs = usbNICs
	}
}

// usbNICs looks a device up by its USB bus and address ("BUS.ADDR"), or
// only by VID / PID where the port is not a libusb one (a Windows COM port,
// a port handed over by Android).
func usbNICs(info device.Info) ([]hostnet.NIC, error) {
	var bus, addr int
	if _, err := fmt.Sscanf(info.Key, "%d.%d", &bus, &addr); err != nil {
		if info.VID == 0 {
			return nil, ErrNotUSB
		}
		bus, addr = -1, -1
	}
	return hostnet.ForUSB(bus, addr, info.VID, info.PID)
}

// ErrNotUSB: the module is not on USB (serial port, fake), so there is no
// interface to look for.
var ErrNotUSB = errors.New("not a USB device")

// checker runs one round of checks.
type checker struct {
	ctx  context.Context
	mod  Module
	opt  Options
	st   device.State
	prof *profile.Profile
	now  time.Time

	usbTarget *profile.USBMode // the mode the USB check suggests, if any
	usbNow    *profile.USBMode
	dialFix   bool // the auto dial check suggests switching it on
	dataDown  bool // the module should have connected by now and has not
}

// Check runs every check once. It sends only read commands.
func Check(ctx context.Context, mod Module, opt Options) []Item {
	opt.defaults()
	c := &checker{ctx: ctx, mod: mod, opt: opt, st: mod.State(), prof: mod.Profile(), now: time.Now()}
	if !c.st.Connected {
		return []Item{{ID: "module", Title: "Module", Status: Info, Value: "not connected", Advice: "Plug the module in; the checks run when it is back."}}
	}
	items := []Item{c.module(), c.radio(), c.sim()}
	items = append(items, c.network()...)
	items = append(items, c.ims(), c.usbMode(), c.autoDial(), c.data())
	if c.dataDown {
		items = append(items, c.apn())
	}
	items = append(items, c.others()...)
	items = append(items, c.sms(), c.hostNIC())
	return items
}

var known = map[string]bool{"ims": true, "auto_dial": true, "bands": true, "network_mode": true, "usb_mode": true}

// moduleDials: in these USB modes the module starts the data connection
// and hands the computer an address; in QMI / MBIM the computer does.
func moduleDials(net string) bool { return net == "ecm" || net == "ncm" || net == "rndis" }

// mode is the USB mode the module has, or is about to get.
func (c *checker) mode() *profile.USBMode {
	if c.usbTarget != nil {
		return c.usbTarget
	}
	return c.usbNow
}

func (c *checker) query(name string) (profile.Result, bool) {
	if c.prof == nil || c.prof.Features[name] == nil || len(c.prof.Features[name].Query) == 0 {
		return profile.Result{}, false
	}
	res, err := c.mod.QueryFeature(c.ctx, name)
	if err != nil || len(res.Records) == 0 {
		return res, false
	}
	return res, true
}

// fixFor builds the wizard fix of a feature and judges its risk.
// (Items with a fix can always be hidden; see applyHidden.)
func (c *checker) fixFor(name, variant string, params map[string]any) (*Fix, error) {
	plan, err := c.mod.PlanSet(name, variant, params)
	if err != nil {
		return nil, err
	}
	f := &Fix{Feature: name, Variant: variant, Params: params, Commands: plan.Commands, Reboot: plan.Reboot}
	if plan.Risk.Level == guard.Block {
		return nil, fmt.Errorf("%s: %s", name, plan.Risk.Reason)
	}
	if plan.Risk.Level >= guard.Warn {
		f.Level, f.Reason = plan.Risk.Level.String(), plan.Risk.Reason
	}
	return f, nil
}

func (c *checker) wizardFix(name string) (*Fix, error) {
	w := c.prof.Features[name].Wizard
	return c.fixFor(name, w.Fix, w.Params)
}

// 1. Which module, which profile.
func (c *checker) module() Item {
	it := Item{ID: "module", Title: "Module", Status: OK}
	id := c.st.Identity
	name := strings.TrimSpace(id.Manufacturer + " " + id.Model)
	if name == "" && c.st.Device != nil {
		name = c.st.Device.Name
	}
	if c.prof == nil {
		it.Status = Info
		it.Value = name
		it.Advice = "No module profile matches this model, so only the standard checks run (SIM, radio, network, IMS)."
		return it
	}
	it.Value = fmt.Sprintf("%s · profile %s", name, c.prof.ID)
	return it
}

// 2. Radio on (AT+CFUN).
func (c *checker) radio() Item {
	it := Item{ID: "radio", Title: "Radio"}
	switch {
	case c.st.Radio == nil:
		it.Status, it.Advice = Skip, "The module did not answer AT+CFUN?."
	case *c.st.Radio == 1:
		it.Status, it.Value = OK, "on"
	case c.st.RadioOffByUser:
		it.Status, it.Value = Info, "off (airplane mode)"
		it.Advice = "Turned off on purpose. Turn the radio on again for service."
	default:
		it.Value = fmt.Sprintf("off (CFUN %d)", *c.st.Radio)
		if t, ok := c.hottest(); ok && t >= c.opt.HotC {
			it.Status = Info
			it.Advice = fmt.Sprintf("The module is at %.0f °C; the radio may be off to protect it. Let it cool down first.", t)
			return it
		}
		it.Status = Suggest
		it.Advice = "Turn the radio on (airplane mode off)."
		it.Fix = &Fix{Commands: []string{"AT+CFUN=1"}}
	}
	return it
}

func (c *checker) hottest() (float64, bool) {
	res, ok := c.query("temperature")
	if !ok {
		return 0, false
	}
	best, found := 0.0, false
	for _, r := range res.Records {
		var v float64
		switch n := r["celsius"].(type) {
		case int64:
			v = float64(n)
		case float64:
			v = n
		default:
			continue
		}
		if !found || v > best {
			best, found = v, true
		}
	}
	return best, found
}

func (c *checker) simReady() bool { return strings.EqualFold(c.st.SIM, "READY") }

// 3. SIM card.
func (c *checker) sim() Item {
	it := Item{ID: "sim", Title: "SIM card", Value: c.st.SIM}
	slot := ""
	if res, ok := c.query("sim_slot"); ok {
		if v, ok := res.Records[0]["slot"]; ok {
			slot = fmt.Sprint(v)
		}
	}
	u := strings.ToUpper(c.st.SIM)
	switch {
	case u == "READY":
		it.Status, it.Value = OK, "ready"
		if slot != "" {
			it.Value += " (slot " + slot + ")"
		}
	case strings.Contains(u, "PIN") || strings.Contains(u, "PUK"):
		it.Status = Info
		it.Advice = "The SIM asks for a " + map[bool]string{true: "PUK", false: "PIN"}[strings.Contains(u, "PUK")] +
			". Turn the PIN lock off in a phone, then put the card back."
	case u == "BUSY" || u == "NOT READY":
		it.Status, it.Advice = Wait, "The SIM is starting."
	default:
		it.Status = Info
		if it.Value == "" {
			it.Value = "not found"
		}
		it.Advice = "No usable SIM card. Check that it sits properly in the socket."
		if slot != "" {
			it.Advice += " This module has two slots and uses slot " + slot + " now; the card may be in the other one (change sim_slot in the settings)."
		}
	}
	return it
}

// 4. Registration, and band / mode resets when there is no service.
func (c *checker) network() []Item {
	it := Item{ID: "network", Title: "Network"}
	n := c.st.Network
	switch {
	case n.Registered():
		it.Status = OK
		it.Value = strings.TrimSpace(n.Operator.Name + " · " + n.Operator.AcTName)
		it.Value = strings.Trim(it.Value, " ·")
		if it.Value == "" {
			it.Value = "registered"
		}
		return []Item{it}
	case c.st.Radio != nil && *c.st.Radio != 1:
		it.Status, it.Advice = Skip, "The radio is off."
		return []Item{it}
	case !c.simReady():
		it.Status, it.Advice = Skip, "Needs a SIM card."
		return []Item{it}
	case c.now.Sub(c.st.ConnectedAt) < c.opt.RegisterWait:
		it.Status, it.Value, it.Advice = Wait, "searching", fmt.Sprintf("Looking for the network (up to %d s).", int(c.opt.RegisterWait.Seconds()))
		return []Item{it}
	}
	it.Status, it.Value = Info, "not registered"
	it.Advice = "No service after a minute. Check the antennas and that the SIM has service here. If bands or the network type were locked before, the suggestions below undo that."
	out := []Item{it}
	for _, name := range []string{"network_mode", "bands"} {
		if c.prof == nil || c.prof.Features[name] == nil || c.prof.Features[name].Wizard == nil {
			continue
		}
		out = append(out, c.resetItem(name))
	}
	return out
}

func (c *checker) resetItem(name string) Item {
	title := map[string]string{"network_mode": "Network type", "bands": "Band lock"}[name]
	it := Item{ID: name, Title: title}
	res, _ := c.mod.QueryFeature(c.ctx, name)
	it.Value = summarize(res)
	if c.prof.WizardCheck(name, res) == profile.WizardOK {
		it.Status = OK
		return it
	}
	fix, err := c.wizardFix(name)
	if err != nil {
		it.Status, it.Advice = Failed, err.Error()
		return it
	}
	it.Status, it.Fix = Suggest, fix
	it.Advice = map[string]string{
		"network_mode": "Let the module search every network type again.",
		"bands":        "Unlock all bands again.",
	}[name]
	return it
}

// 5. IMS: judged by whether it registered, not by the switch.
func (c *checker) ims() Item {
	it := Item{ID: "ims", Title: "IMS (VoLTE, SMS on 5G SA)"}
	n := c.st.Network
	switch {
	case !c.simReady():
		it.Status, it.Advice = Skip, "Needs a SIM card."
		return it
	case !n.Registered():
		it.Status, it.Advice = Skip, "Waits for the network."
		return it
	}
	// Where does registration come from: the standard AT+CIREG?, else a
	// "registered" field in the profile's ims query. Neither: say so now
	// instead of waiting for nothing.
	registered, known, switchVal := false, false, ""
	if n.IMS != nil {
		registered, known = n.IMS.Registered, true
		if registered {
			var svc []string
			if n.IMS.Voice {
				svc = append(svc, "voice")
			}
			if n.IMS.SMS {
				svc = append(svc, "SMS")
			}
			it.Value = "registered"
			if len(svc) > 0 {
				it.Value += " (" + strings.Join(svc, ", ") + ")"
			}
		}
	} else if res, ok := c.query("ims"); ok {
		switchVal = summarize(res)
		if v, has := res.Records[0]["registered"]; has {
			registered, known = fmt.Sprint(v) == "1", true
			if registered {
				it.Value = "registered"
			}
		}
	}
	if !known {
		it.Status = Skip
		it.Advice = "This module does not report whether IMS registered (no AT+CIREG?), so the wizard leaves IMS alone."
		if switchVal != "" {
			it.Value = "switch: " + switchVal
		}
		return it
	}
	if !registered && c.st.RegisteredSince != nil && c.now.Sub(*c.st.RegisteredSince) < c.opt.IMSWait {
		it.Status, it.Value, it.Advice = Wait, "registering", "IMS registers some seconds after the network."
		return it
	}
	if registered {
		it.Status = OK
		return it
	}
	it.Value = "not registered"
	it.Dismissible = true
	f := (*profile.Feature)(nil)
	if c.prof != nil {
		f = c.prof.Features["ims"]
	}
	if f == nil || f.Wizard == nil {
		it.Status = Info
		it.Advice = "IMS did not register, and this module's IMS switch cannot be changed from here. Without IMS there are no calls, and on 5G SA often no SMS."
		return it
	}
	res, _ := c.mod.QueryFeature(c.ctx, "ims")
	switch c.prof.WizardCheck("ims", res) {
	case profile.WizardOK:
		it.Status = Info
		it.Advice = "IMS is already switched on but did not register. The SIM probably has no VoLTE (common for IoT and data-only cards); ask the carrier. Without it there are no calls, and on 5G SA often no SMS."
	case profile.WizardFix:
		fix, err := c.wizardFix("ims")
		if err != nil {
			it.Status, it.Advice = Failed, err.Error()
			return it
		}
		it.Status, it.Fix = Suggest, fix
		if v, ok := res.Records[0]["setting"]; ok {
			it.Value = fmt.Sprintf("not registered · switch %v", v)
		}
		it.Advice = "Switch IMS on (after a restart). Needed for calls, and for SMS on 5G SA. If the SIM has no VoLTE it will still not register; then hide this."
	default:
		it.Status, it.Advice = Info, "IMS did not register, and the IMS switch could not be read."
	}
	return it
}

// 6. USB network mode for this computer.
func (c *checker) usbMode() Item {
	it := Item{ID: "usb_mode", Title: "USB network mode"}
	if c.prof == nil || c.prof.Features["usb_mode"] == nil || len(c.prof.USBModes) == 0 {
		it.Status, it.Advice = Skip, "The module profile cannot read the USB mode."
		return it
	}
	res, ok := c.query("usb_mode")
	if !ok {
		it.Status, it.Advice = Failed, "Reading the USB mode failed."
		return it
	}
	cur := c.prof.USBModeByValue(res.Records[0]["value"])
	if cur == nil {
		it.Status, it.Value = Info, fmt.Sprint(res.Records[0]["value"])
		it.Advice = "This USB mode is not in the module profile."
		return it
	}
	c.usbNow = cur
	h := c.opt.Host
	it.Value = fmt.Sprintf("%s (%d)", cur.Name, cur.Value)
	if h.Usable(cur.Net) {
		it.Status = OK
		it.Value += " · " + h.Name + " can use it"
		return it
	}
	target := c.pickMode()
	if target == nil {
		it.Status = Info
		it.Advice = fmt.Sprintf("%s cannot use %s without extra drivers, and this module has no mode it can use (%s).", h.Name, strings.ToUpper(cur.Net), strings.ToUpper(strings.Join(h.Nets, ", ")))
		return it
	}
	fix, err := c.fixFor("usb_mode", "", map[string]any{"value": target.Value})
	if err != nil {
		it.Status, it.Advice = Failed, err.Error()
		return it
	}
	c.usbTarget = target
	it.Status, it.Fix = Suggest, fix
	it.Advice = fmt.Sprintf("%s cannot use %s without extra drivers. Switch to %s (%d); the module restarts for it.", h.Name, strings.ToUpper(cur.Net), target.Name, target.Value)
	if c.opt.Pinned != "" {
		it.Advice += " Modemist was started for " + c.opt.Pinned + " only; after the switch the module may not match that any more, so restart Modemist without --dev / --if."
		if fix.Level == "" {
			fix.Level, fix.Reason = guard.Warn.String(), "Modemist was started with "+c.opt.Pinned
		}
	}
	return it
}

// pickMode: the profile's usb_prefer for this host if this host can use
// it, else the first usable mode that keeps an AT port, needs no extra
// confirmation and has no ADB.
func (c *checker) pickMode() *profile.USBMode {
	h := c.opt.Host
	if v, ok := c.prof.USBPrefer[h.Prefer]; ok {
		if m := c.prof.USBModeByValue(v); m != nil && h.Usable(m.Net) && !m.NoAT {
			return m
		}
	}
	var fallback *profile.USBMode
	for i := range c.prof.USBModes {
		m := &c.prof.USBModes[i]
		if !h.Usable(m.Net) || m.NoAT || m.Level != "" {
			continue
		}
		if !m.ADB {
			return m
		}
		if fallback == nil {
			fallback = m
		}
	}
	return fallback
}

// 7. Auto dial, when the module (not the computer) dials.
func (c *checker) autoDial() Item {
	it := Item{ID: "auto_dial", Title: "Automatic connection"}
	mode := c.mode()
	hasRule := c.prof != nil && c.prof.Features["auto_dial"] != nil && c.prof.Features["auto_dial"].Wizard != nil
	switch {
	case mode == nil:
		it.Status, it.Advice = Skip, "The USB mode is not known."
		return it
	case !moduleDials(mode.Net):
		it.Status = Skip
		it.Advice = fmt.Sprintf("In %s mode the computer dials, not the module.", strings.ToUpper(mode.Net))
		return it
	case !hasRule:
		// e.g. RM500Q: its manual has no command that makes it dial by itself
		it.Status = Info
		it.Advice = fmt.Sprintf("In %s mode the module should start the connection, but its profile knows no command to make it do so by itself. If no address arrives, the connection may have to be started by hand. Not tested yet.", strings.ToUpper(mode.Net))
		return it
	}
	res, _ := c.mod.QueryFeature(c.ctx, "auto_dial")
	it.Value = summarize(res)
	switch c.prof.WizardCheck("auto_dial", res) {
	case profile.WizardOK:
		it.Status, it.Value = OK, "on"
	case profile.WizardFix:
		fix, err := c.wizardFix("auto_dial")
		if err != nil {
			it.Status, it.Advice = Failed, err.Error()
			return it
		}
		it.Status, it.Fix, it.Value = Suggest, fix, "off"
		it.Advice = fmt.Sprintf("In %s mode the module connects by itself and gives this computer an address; switch that on.", strings.ToUpper(mode.Net))
		c.dialFix = true
	default:
		it.Status, it.Advice = Failed, "Reading the automatic connection setting failed."
	}
	return it
}

// 8. The module's own data connection (when the module dials).
func (c *checker) data() Item {
	it := Item{ID: "data", Title: "Data connection (module)"}
	d, mode := c.st.Data, c.mode()
	switch {
	case !c.simReady():
		it.Status, it.Advice = Skip, "Needs a SIM card."
		return it
	case !c.st.Network.Registered():
		it.Status, it.Advice = Skip, "Waits for the network."
		return it
	case d == nil:
		it.Status, it.Advice = Skip, "The module does not report its data connection (AT+CGACT?)."
		return it
	case c.usbTarget != nil:
		it.Status, it.Advice = Skip, "Checked after the USB mode change."
		return it
	case mode != nil && !moduleDials(mode.Net):
		it.Status = Skip
		it.Advice = fmt.Sprintf("In %s mode this computer starts the connection, not the module.", strings.ToUpper(mode.Net))
		return it
	}
	dc := d.DataContext()
	if d.Up {
		it.Status, it.Value = OK, "connected"
		if dc != nil {
			parts := []string{}
			if dc.APN != "" {
				parts = append(parts, "APN "+dc.APN)
			}
			parts = append(parts, dc.Addrs...)
			if len(parts) > 0 {
				it.Value += " · " + strings.Join(parts, " · ")
			}
		}
		return it
	}
	it.Value = "not connected"
	if dc != nil && dc.APN != "" {
		it.Value += " · APN " + dc.APN
	}
	switch {
	case mode == nil:
		it.Status, it.Advice = Skip, "The USB network mode is not known, so the wizard cannot tell whether the module or this computer should connect."
	case c.dialFix:
		it.Status, it.Advice = Skip, "Comes up once automatic connection is on."
	case c.st.RegisteredSince != nil && c.now.Sub(*c.st.RegisteredSince) < c.opt.DataWait:
		it.Status, it.Advice = Wait, "The module connects some seconds after it registers."
	default:
		it.Status = Info
		it.Advice = "The module is registered but did not connect. Data-only and IoT SIMs often need their own APN (below); otherwise check that the SIM has data."
		c.dataDown = true
	}
	return it
}

// apnPattern: letters, digits, dots and dashes (27.007 APN network
// identifier); nothing that could end the command.
const apnPattern = `^[A-Za-z0-9][A-Za-z0-9.-]{0,62}$`

// 8b. APN, only when the module should have connected and has not.
func (c *checker) apn() Item {
	it := Item{ID: "apn", Title: "APN", Dismissible: true}
	cid, typ, cur := 1, "IPV4V6", ""
	if dc := c.st.Data.DataContext(); dc != nil {
		cid, cur = dc.CID, dc.APN
		if dc.Type != "" {
			typ = dc.Type
		}
	}
	it.Value = cur
	if cur == "" {
		it.Value = "(empty)"
	}
	it.Status = Suggest
	it.Advice = "Enter the APN your carrier gives for this SIM (data-only and IoT cards often need one). The module restarts to use it."
	it.Fix = &Fix{
		Commands: []string{fmt.Sprintf(`AT+CGDCONT=%d,"%s","{apn}"`, cid, typ)},
		Reboot:   true,
		Inputs: []Input{{Name: "apn", Label: "APN", Value: cur, Pattern: apnPattern,
			Hint: "From the carrier or the SIM's papers, e.g. cmiot, 3gnet, ctnet"}},
	}
	return it
}

// 9. Messages: can they be read, and is the module's storage kept free.
func (c *checker) sms() Item {
	it := Item{ID: "sms", Title: "SMS"}
	box := c.mod.SMS()
	switch {
	case box.Off:
		it.Status, it.Advice = Skip, "Messages are not read here; `modemist serve` reads them."
		return it
	case !c.simReady():
		it.Status, it.Advice = Skip, "Needs a SIM card."
		return it
	case box.Error != "":
		it.Status, it.Value, it.Advice = Info, "not available", box.Error
		return it
	case box.UpdatedAt.IsZero() || box.Storage.Name == "":
		it.Status, it.Advice = Wait, "Reading the messages."
		return it
	}
	st := box.Storage
	it.Status = OK
	it.Value = fmt.Sprintf("ready · module storage %s %d/%d", st.Name, st.Used, st.Total)
	if box.AutoClean {
		it.Value += " · removed from the module once archived"
		return it
	}
	it.Value += " · kept in the module"
	if st.Total > 0 && st.Used >= st.Total-5 {
		it.Status = Info
		it.Advice = "The module's message storage is almost full; new messages are lost until some are deleted. Delete some in the message list, or let Modemist remove archived ones from the module."
	}
	return it
}

// 10. Wizard blocks on features this package has no rule for.
func (c *checker) others() []Item {
	if c.prof == nil {
		return nil
	}
	var out []Item
	for _, name := range c.prof.WizardFeatures() {
		if known[name] {
			continue
		}
		it := Item{ID: "other." + name, Title: c.prof.Features[name].Doc}
		if it.Title == "" {
			it.Title = name
		}
		res, _ := c.mod.QueryFeature(c.ctx, name)
		it.Value = summarize(res)
		switch c.prof.WizardCheck(name, res) {
		case profile.WizardOK:
			it.Status = OK
		default:
			fix, err := c.wizardFix(name)
			if err != nil {
				it.Status, it.Advice = Failed, err.Error()
			} else {
				it.Status, it.Fix, it.Dismissible = Suggest, fix, true
			}
		}
		out = append(out, it)
	}
	return out
}

// 9. Did this computer get a network interface from the module?
func (c *checker) hostNIC() Item {
	it := Item{ID: "host_nic", Title: "Network interface on this computer"}
	if c.st.Device == nil {
		it.Status, it.Advice = Skip, "Not a USB device."
		return it
	}
	nics, err := c.opt.NICs(*c.st.Device)
	switch {
	case errors.Is(err, ErrNotUSB):
		it.Status, it.Advice = Skip, "Not a USB device."
		return it
	case errors.Is(err, hostnet.ErrUnsupported):
		it.Status, it.Advice = Skip, "Not checked on "+c.opt.Host.Name+" yet."
		return it
	case err != nil:
		it.Status, it.Advice = Failed, "Looking for the interface failed: "+err.Error()
		return it
	}
	for _, n := range nics {
		if n.HasAddress() {
			it.Status = OK
			it.Value = n.Name + " · " + strings.Join(append(append([]string{}, n.IPv4...), n.IPv6...), ", ")
			return it
		}
	}
	if len(nics) > 0 {
		var names []string
		for _, n := range nics {
			names = append(names, n.Name)
		}
		it.Status, it.Value = Info, strings.Join(names, ", ")+" · no address"
		it.Advice = "The interface is there but has no address yet."
		if c.usbNow != nil && (c.usbNow.Net == "qmi" || c.usbNow.Net == "mbim") {
			it.Advice += " In " + strings.ToUpper(c.usbNow.Net) + " mode this computer has to start the connection (a dialer)."
		} else {
			it.Advice += " The module connects by itself once it has service; if it stays like this, check the APN in the module."
		}
		return it
	}
	switch {
	case c.usbTarget != nil:
		it.Status, it.Advice = Skip, "Appears after the USB mode change."
	case c.usbNow != nil && !c.opt.Host.Usable(c.usbNow.Net):
		it.Status, it.Advice = Info, fmt.Sprintf("None: %s cannot use %s by itself.", c.opt.Host.Name, strings.ToUpper(c.usbNow.Net))
	case c.usbNow == nil:
		it.Status, it.Value = Info, "none"
		it.Advice = "No network interface from this module. Its USB network mode is not in the module profile, so the wizard cannot tell whether this computer could use it."
	default:
		it.Status, it.Value = Info, "none"
		it.Advice = "No network interface from this module."
		if c.opt.Host.Kind == "macos" {
			it.Advice += " Look in System Settings > Network; macOS may ask to allow the new device."
		}
	}
	return it
}

// summarize prints a query result briefly: "mode AUTO", "setting 0".
func summarize(res profile.Result) string {
	var parts []string
	for _, r := range res.Records {
		var kv []string
		for k, v := range r {
			if k == "rat" || k == "role" {
				continue
			}
			kv = append(kv, fmt.Sprintf("%s %v", k, v))
		}
		slices.Sort(kv)
		prefix := ""
		if rat, ok := r["rat"]; ok {
			prefix = fmt.Sprint(rat) + ": "
		}
		parts = append(parts, prefix+strings.Join(kv, ", "))
	}
	return strings.Join(parts, "; ")
}
