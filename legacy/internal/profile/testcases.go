package profile

import (
	"bytes"
	"context"
	"fmt"
	"strings"
	"time"

	"gopkg.in/yaml.v3"

	"github.com/modemist/modemist/internal/at"
)

// TestFile is a *.test.yaml: recorded answers and what the profile should
// make of them, or set calls and the commands they should produce.
type TestFile struct {
	Profile string     `yaml:"profile"`
	Cases   []TestCase `yaml:"cases"`
}

// TestCase is one check.
type TestCase struct {
	Name     string            `yaml:"name"`
	Feature  string            `yaml:"feature"`
	Answers  map[string]string `yaml:"answers"`  // command -> answer text (last line = final result)
	Records  []map[string]any  `yaml:"records"`  // expected records (only the keys given are compared)
	Derived  map[string]any    `yaml:"derived"`  // expected derived values
	Errors   int               `yaml:"errors"`   // expected number of failed commands
	Variant  string            `yaml:"variant"`  // set: variant
	Params   map[string]any    `yaml:"params"`   // set: parameters
	Commands []string          `yaml:"commands"` // set: expected commands
	Error    bool              `yaml:"error"`    // set: expected to be refused
	// Wizard: what the feature's wizard block makes of the answers: "ok"
	// (already right), "fix" or "unknown". With commands, they are compared
	// with what the fix would send.
	Wizard string `yaml:"wizard"`
}

// CaseResult is the outcome of one case; Problems is empty when it passed.
type CaseResult struct {
	Name     string
	Problems []string
}

// Canned answers AT commands from a map; unknown commands get ERROR.
type Canned map[string]string

// Exec implements Execer.
func (c Canned) Exec(ctx context.Context, cmd string, timeout time.Duration) (at.Response, error) {
	text, ok := c[cmd]
	if !ok {
		return at.Response{Command: cmd, Final: "ERROR"}, nil
	}
	var lines []string
	for _, l := range strings.Split(strings.TrimSpace(text), "\n") {
		if l = strings.TrimRight(l, "\r"); strings.TrimSpace(l) != "" {
			lines = append(lines, l)
		}
	}
	if len(lines) == 0 {
		return at.Response{Command: cmd, Final: "OK"}, nil
	}
	return at.Response{Command: cmd, Lines: lines[:len(lines)-1], Final: lines[len(lines)-1]}, nil
}

// DecodeTestFile reads a *.test.yaml strictly.
func DecodeTestFile(data []byte) (TestFile, error) {
	dec := yaml.NewDecoder(bytes.NewReader(data))
	dec.KnownFields(true)
	var tf TestFile
	err := dec.Decode(&tf)
	return tf, err
}

func same(want, got any) bool { return fmt.Sprint(want) == fmt.Sprint(got) }

// RunCase checks one case against a profile.
func (p *Profile) RunCase(c TestCase) CaseResult {
	res := CaseResult{Name: c.Name}
	fail := func(format string, a ...any) { res.Problems = append(res.Problems, fmt.Sprintf(format, a...)) }
	if c.Wizard != "" {
		out, err := p.Query(context.Background(), Canned(c.Answers), c.Feature)
		if err != nil {
			fail("%v", err)
			return res
		}
		if got := p.WizardCheck(c.Feature, out); string(got) != c.Wizard {
			fail("wizard: got %s, want %s (records %v)", got, c.Wizard, out.Records)
		}
		if c.Commands != nil {
			cmds, err := p.WizardFixCommands(c.Feature)
			if err != nil {
				fail("%v", err)
			} else if !same(c.Commands, cmds) {
				fail("fix commands: got %q, want %q", cmds, c.Commands)
			}
		}
		return res
	}
	if c.Commands != nil || c.Params != nil || c.Variant != "" || (c.Error && c.Answers == nil) {
		cmds, err := p.BuildSet(c.Feature, c.Variant, c.Params)
		switch {
		case c.Error && err == nil:
			fail("expected the parameters to be refused, got %q", cmds)
		case !c.Error && err != nil:
			fail("%v", err)
		case !c.Error && !same(c.Commands, cmds):
			fail("commands: got %q, want %q", cmds, c.Commands)
		}
		return res
	}
	out, err := p.Query(context.Background(), Canned(c.Answers), c.Feature)
	if err != nil {
		fail("%v", err)
		return res
	}
	if len(out.Errors) != c.Errors {
		fail("failed commands: got %d %q, want %d", len(out.Errors), out.Errors, c.Errors)
	}
	if len(out.Records) != len(c.Records) {
		fail("records: got %d, want %d; got %v", len(out.Records), len(c.Records), out.Records)
		return res
	}
	for i, want := range c.Records {
		for k, v := range want {
			if !same(v, out.Records[i][k]) {
				fail("record %d %s: got %v, want %v (record %v)", i, k, out.Records[i][k], v, out.Records[i])
			}
		}
	}
	for k, v := range c.Derived {
		if !same(v, out.Derived[k]) {
			fail("derived %s: got %v, want %v", k, out.Derived[k], v)
		}
	}
	return res
}

// RunTestFile runs every case of a test file against the registry.
func (r *Registry) RunTestFile(data []byte) (string, []CaseResult, error) {
	tf, err := DecodeTestFile(data)
	if err != nil {
		return "", nil, err
	}
	p := r.Get(tf.Profile)
	if p == nil {
		return tf.Profile, nil, fmt.Errorf("no profile %q", tf.Profile)
	}
	var out []CaseResult
	for _, c := range tf.Cases {
		out = append(out, p.RunCase(c))
	}
	return tf.Profile, out, nil
}
