// Package profile loads module profiles: YAML files that describe, for one
// module (or a family), which AT commands give which information, how to
// parse the answers, how to change settings, its USB modes and its risks.
//
// Adding a module means adding a file; no Go code is needed unless an answer
// format is too odd for the declarative rules (then a named builtin is
// referenced from the file). See profiles/README.md for the format.
package profile

import (
	"fmt"
	"regexp"
	"strings"
	"time"

	"gopkg.in/yaml.v3"

	"github.com/modemist/modemist/internal/guard"
)

// SchemaVersion is the profile format version this code understands.
const SchemaVersion = 1

// Profile describes one module or, if Abstract, a shared base.
type Profile struct {
	Schema        int                         `yaml:"schema"`
	Kind          string                      `yaml:"kind"` // "module" (default) or "board"
	ID            string                      `yaml:"id"`
	Name          string                      `yaml:"name"`
	Extends       string                      `yaml:"extends"`
	Abstract      bool                        `yaml:"abstract"`
	Match         Match                       `yaml:"match"`
	Sources       []string                    `yaml:"sources"`
	Notes         string                      `yaml:"notes"`
	Invalid       []string                    `yaml:"invalid"` // field values that mean "not available"
	Enums         map[string]map[string]any   `yaml:"enums"`
	USBModes      []USBMode                   `yaml:"usb_modes"`
	USBPrefer     map[string]int              `yaml:"usb_prefer"` // host kind -> usb_modes value
	Features      map[string]*Feature         `yaml:"features"`
	Guards        []GuardRule                 `yaml:"guards"`
	WindowsDriver *Driver                     `yaml:"windows_driver"`
	Voice         *Voice                      `yaml:"voice"` // calls; nil = not described
	Setup         map[string]*Feature         `yaml:"setup"` // board files: named setup steps
	File          string                      `yaml:"-"`     // where it was loaded from
	compiled      map[string]*compiledFeature // filled by compile()
	modelRE       *regexp.Regexp
	guards        []guard.Rule
}

// Match says which devices a profile is for.
type Match struct {
	USB   []string `yaml:"usb"`   // "2c7c:0801"
	Model string   `yaml:"model"` // regexp on AT+CGMM (or ATI) output
}

// USBMode is one USB composition the module can be switched to.
type USBMode struct {
	Value       int    `yaml:"value"`
	Name        string `yaml:"name"`
	Net         string `yaml:"net"` // qmi, ecm, ncm, mbim, rndis, none
	PID         string `yaml:"pid"`
	ATInterface *int   `yaml:"at_interface"` // nil = not documented (probe)
	NoAT        bool   `yaml:"no_at"`
	ADB         bool   `yaml:"adb"`
	Level       string `yaml:"level"` // "", warn, danger: switching to it needs confirmation
	Reason      string `yaml:"reason"`
	Source      string `yaml:"source"`
	// Shared names the other modules that use the same VID:PID (e.g. a
	// vendor's stock ID that a rebadged module can be switched to). The
	// device is then not named from the USB ID alone; AT+CGMM decides.
	Shared string `yaml:"shared"`
}

// Feature is one thing the module can report or change.
type Feature struct {
	Doc      string              `yaml:"doc"`
	Source   string              `yaml:"source"`   // manual, community, inferred
	Verified bool                `yaml:"verified"` // tried on real hardware
	Query    []Command           `yaml:"query"`
	Set      map[string]Commands `yaml:"set"` // variant -> commands
	Params   map[string]Param    `yaml:"params"`
	Reboot   bool                `yaml:"reboot"`  // takes effect after a reboot
	Saved    *bool               `yaml:"saved"`   // survives a reboot (nil = unknown)
	Timeout  Duration            `yaml:"timeout"` // for set commands
	Level    string              `yaml:"level"`   // warn / danger for set
	Reason   string              `yaml:"reason"`
	// MayNotAnswer: the module may reset before answering (AT+CFUN=15); a
	// timeout then counts as done.
	MayNotAnswer bool `yaml:"may_not_answer"`
	// AppliesTo limits a board setup step to some module profiles (ids or
	// id prefixes ending in "*").
	AppliesTo []string `yaml:"applies_to"`
	// Wizard tells the setup wizard what "already right" looks like and
	// how to fix it. When the wizard uses it is decided in Go by feature
	// name (see internal/setup); unknown names go to "other suggestions".
	Wizard *Wizard `yaml:"wizard"`
}

// Voice describes calls on a module: which audio template carries the call
// sound (TR3600-5G-Box/voice-call-plan §2.4.1) and the call-control
// commands that differ from the standard ones.
type Voice struct {
	// Audio: uac_at, pcm_serial_at, root_uac_route, root_program or none.
	Audio    string `yaml:"audio"`
	Reason   string `yaml:"reason"` // with audio none: why calls are not offered
	Source   string `yaml:"source"`
	Verified bool   `yaml:"verified"`
	Notes    string `yaml:"notes"`
	Hangup   string `yaml:"hangup"` // default AT+CHUP
	DTMF     string `yaml:"dtmf"`   // one key, {digit}; default AT+VTS={digit}
	// Params: the audio template's own settings; each template checks its
	// own when it is written.
	Params map[string]any `yaml:",inline"`
}

// AudioTemplates are the audio templates a profile may name.
var AudioTemplates = []string{"uac_at", "pcm_serial_at", "root_uac_route", "root_program", "none"}

// Wizard is a feature's setup-wizard rule.
type Wizard struct {
	// OK: the query found a record with these field values (a list value
	// means any of them, unless the field itself is a list). Empty = the
	// wizard cannot tell, it only offers the fix when Go decides to.
	OK     map[string]any `yaml:"ok"`
	Fix    string         `yaml:"fix"`    // set variant that makes it right
	Params map[string]any `yaml:"params"` // parameters for that variant
}

// Command is one query command and the rules that read its answer.
type Command struct {
	Cmd     string     `yaml:"cmd"`
	Timeout Duration   `yaml:"timeout"`
	Lines   []LineRule `yaml:"lines"`
	Parser  string     `yaml:"parser"` // builtin parser name instead of lines
	// Records, with cmd left empty: fixed records, nothing is sent. For
	// facts the module cannot be asked about (e.g. its supported bands).
	Records []map[string]any `yaml:"records"`
}

// LineRule turns matching answer lines into records.
type LineRule struct {
	Prefix  string         `yaml:"prefix"` // e.g. "+QENG:"; stripped before splitting
	Regex   string         `yaml:"regex"`  // alternative to prefix; named groups become fields
	When    map[int]string `yaml:"when"`   // field index -> value ("a|b" = either), case-insensitive
	Split   string         `yaml:"split"`  // default ","
	Fields  []string       `yaml:"fields"` // field specs, see fieldspec.go
	Set     map[string]any `yaml:"set"`    // constants added to the record
	Invalid []string       `yaml:"invalid"`
	// Continue: after this rule matches, later rules may match the same
	// line too (one line holding several readings, e.g. three temperatures).
	Continue bool `yaml:"continue"`
}

// Param describes one value a set command takes.
type Param struct {
	Type   string `yaml:"type"`   // int, string, enum, list
	Values []any  `yaml:"values"` // allowed values (enum / int)
	Min    *int   `yaml:"min"`
	Max    *int   `yaml:"max"`
	Item   string `yaml:"item"`   // list item type: int or string
	Join   string `yaml:"join"`   // list separator in the command
	From   string `yaml:"from"`   // "usb_modes": allowed values come from the table
	Encode string `yaml:"encode"` // list items: "fibocom_bands" (B3 / n78 -> 103 / 5078), "lte_bitmask" ([1, 3] -> 0x5)
	Offset int    `yaml:"offset"` // int: added before sending (slot 1/2 -> 0/1)
}

// GuardRule adds a module-specific risk to the global guard list.
type GuardRule struct {
	Match  string `yaml:"match"` // regexp on the command, spaces removed, upper-cased
	Level  string `yaml:"level"` // warn, danger, block
	Reason string `yaml:"reason"`
}

// Driver tells Windows users where to get the AT-port driver.
type Driver struct {
	URL    string `yaml:"url"`
	Source string `yaml:"source"` // vendor, microsoft, thirdparty
	Note   string `yaml:"note"`
}

// Commands is a list of AT commands; YAML may give a single string.
type Commands []string

// UnmarshalYAML accepts a string or a list of strings.
func (c *Commands) UnmarshalYAML(n *yaml.Node) error {
	if n.Kind == yaml.ScalarNode {
		*c = Commands{n.Value}
		return nil
	}
	var list []string
	if err := n.Decode(&list); err != nil {
		return err
	}
	*c = list
	return nil
}

// Duration reads "3s", "90s", "2m".
type Duration time.Duration

// UnmarshalYAML parses a Go duration string.
func (d *Duration) UnmarshalYAML(n *yaml.Node) error {
	v, err := time.ParseDuration(strings.TrimSpace(n.Value))
	if err != nil {
		return fmt.Errorf("line %d: bad duration %q", n.Line, n.Value)
	}
	*d = Duration(v)
	return nil
}

// D returns the duration, or def when unset.
func (d Duration) D(def time.Duration) time.Duration {
	if d <= 0 {
		return def
	}
	return time.Duration(d)
}

// Record is one parsed line: field name -> value (string, int64, float64,
// []int64 ...).
type Record map[string]any

// Result is what a feature query returns.
type Result struct {
	Feature string         `json:"feature"`
	Records []Record       `json:"records"`
	Derived map[string]any `json:"derived,omitempty"`
	Errors  []string       `json:"errors,omitempty"` // commands that failed
}
