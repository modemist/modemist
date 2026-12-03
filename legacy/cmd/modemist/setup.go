package main

import (
	"bufio"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"log"
	"os"
	"os/signal"
	"regexp"
	"strings"
	"syscall"
	"time"

	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/hub"
	"github.com/modemist/modemist/internal/setup"
)

// cmdSetup checks every module plugged in (read-only) and prints what is
// right and what it suggests; with --apply it asks about each suggestion.
func cmdSetup(args []string) error {
	fs := flag.NewFlagSet("setup", flag.ExitOnError)
	df := addDeviceFlags(fs)
	apply := fs.Bool("apply", false, "after the checks, ask about each suggestion and apply the ones you accept")
	wait := fs.Duration("wait", 90*time.Second, "how long to wait for the network and IMS before reporting")
	asJSON := fs.Bool("json", false, "print the reports as JSON")
	verbose := fs.Bool("v", false, "log what the program does")
	profDir := fs.String("profiles", "", "your own module profiles (default: <config dir>/Modemist/profiles)")
	fs.Parse(args)

	logf := func(string, ...any) {}
	if *verbose {
		logf = log.New(os.Stderr, "", log.LstdFlags).Printf
	}
	reg, pdir, err := loadProfiles(*profDir)
	if err != nil {
		return fmt.Errorf("profiles (%s): %w", pdir, err)
	}
	opt, err := df.setupOptions()
	if err != nil {
		return err
	}
	scanner, closeScan, err := df.scanner(logf)
	if err != nil {
		return err
	}
	defer closeScan()
	h := hub.New(hub.Config{
		Scanner: scanner,
		// Messages are left alone: listing them marks them read.
		Manager: device.Config{PollInterval: 2 * time.Second, Profiles: reg, NoSMS: true, NoCalls: true},
		Setup:   opt,
		Logf:    logf,
	})
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	runDone := make(chan struct{})
	go func() { h.Run(ctx); close(runDone) }()
	// Before USB is closed (deferred above): stop and wait until every
	// port is closed, or libusb aborts on exit.
	defer func() { stop(); <-runDone }()

	mods, err := waitModules(ctx, h)
	if err != nil {
		return err
	}
	fmt.Fprintf(os.Stderr, "Checking %d module(s) for %s…\n", len(mods), opt.Host.Name)
	reports := waitReports(ctx, mods, *wait)
	if *asJSON {
		enc := json.NewEncoder(os.Stdout)
		enc.SetIndent("", "  ")
		return enc.Encode(reports)
	}
	for i, m := range mods {
		printReport(os.Stdout, m, reports[i])
	}
	if !*apply {
		n := 0
		for _, r := range reports {
			n += r.Suggestions
		}
		if n > 0 {
			fmt.Printf("\n%d suggestion(s). Nothing was changed. Run `modemist setup --apply` to choose which to apply.\n", n)
		}
		return nil
	}
	return applyInteractive(ctx, mods, reports, *wait, opt.Pinned)
}

// waitModules waits until the hub has opened every module it can see.
func waitModules(ctx context.Context, h *hub.Hub) ([]*hub.Module, error) {
	deadline := time.Now().Add(15 * time.Second)
	settled := time.Time{}
	for {
		l := h.List()
		probing := false
		for _, d := range l.Devices {
			probing = probing || d.Status == "probing"
		}
		var mods []*hub.Module
		for _, m := range h.Modules() {
			if m.Connected() {
				mods = append(mods, m)
			}
		}
		if len(mods) > 0 && !probing {
			if settled.IsZero() {
				settled = time.Now()
			} else if time.Since(settled) > 3*time.Second { // a second module may still be coming
				return mods, nil
			}
		}
		if time.Now().After(deadline) {
			if len(mods) > 0 {
				return mods, nil
			}
			var why []string
			for _, d := range l.Devices {
				why = append(why, fmt.Sprintf("%s %s: %s", d.Key, d.Name, d.Error))
			}
			if len(why) > 0 {
				return nil, exitError{1, "no module could be opened:\n  " + strings.Join(why, "\n  ") +
					"\n(is `modemist serve` running? Then use the setup panel on its page.)"}
			}
			return nil, exitError{1, "no cellular module found"}
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-time.After(200 * time.Millisecond):
		}
	}
}

// waitReports waits until each module was checked and nothing waits any
// more (or the time is up).
func waitReports(ctx context.Context, mods []*hub.Module, wait time.Duration) []setup.Report {
	deadline := time.Now().Add(wait)
	out := make([]setup.Report, len(mods))
	lastNote := ""
	for {
		done := true
		var waiting []string
		for i, m := range mods {
			out[i] = m.SetupReport()
			if out[i].CheckedAt.IsZero() || out[i].Running {
				done = false
				continue
			}
			for _, it := range out[i].Items {
				if it.Status == setup.Wait {
					done = false
					waiting = append(waiting, it.Title)
				}
			}
		}
		if done || time.Now().After(deadline) || ctx.Err() != nil {
			return out
		}
		if note := strings.Join(waiting, ", "); note != "" && note != lastNote {
			fmt.Fprintf(os.Stderr, "  waiting for: %s\n", note)
			lastNote = note
		}
		select {
		case <-ctx.Done():
		case <-time.After(500 * time.Millisecond):
		}
	}
}

var statusMark = map[setup.Status]string{
	setup.OK: "✓", setup.Suggest: "→", setup.Info: "!", setup.Wait: "…", setup.Skip: "–", setup.Failed: "✗",
}

func printReport(w io.Writer, m *hub.Module, r setup.Report) {
	mi := m.Info()
	name := mi.Model
	if name == "" {
		name = mi.Name
	}
	tail := mi.ID
	if mi.IMEI != "" {
		tail = "IMEI …" + mi.IMEI[max(0, len(mi.IMEI)-4):] + ", id " + mi.ID
	}
	fmt.Fprintf(w, "\n%s (%s) · for %s\n", name, tail, r.Host.Name)
	for _, it := range r.Items {
		mark := statusMark[it.Status]
		line := fmt.Sprintf("  %s %-30s %s", mark, it.Title, it.Value)
		if it.Dismissed {
			line += "  (hidden)"
		}
		fmt.Fprintln(w, strings.TrimRight(line, " "))
		if it.Advice != "" && it.Status != setup.OK {
			fmt.Fprintf(w, "      %s\n", it.Advice)
		}
		if it.Fix != nil && it.Status == setup.Suggest {
			fmt.Fprintf(w, "      would send: %s", strings.Join(it.Fix.Commands, " ; "))
			if it.Fix.Reboot {
				fmt.Fprint(w, " (then restart)")
			}
			fmt.Fprintln(w)
		}
	}
}

// applyInteractive asks y/n per suggestion and applies the accepted ones,
// one module at a time.
func applyInteractive(ctx context.Context, mods []*hub.Module, reports []setup.Report, wait time.Duration, pinned string) error {
	for i, m := range mods {
		r := reports[i]
		var chosen []string
		inputs := map[string]string{}
		reboot := false
		for _, it := range r.Items {
			if it.Status != setup.Suggest || it.Fix == nil || it.Dismissed {
				continue
			}
			fmt.Printf("\n%s — %s\n  %s\n  sends: %s", it.Title, it.Value, it.Advice, strings.Join(it.Fix.Commands, " ; "))
			if it.Fix.Reboot {
				fmt.Print(" (then restart)")
			}
			fmt.Println()
			if it.Fix.Level != "" {
				fmt.Printf("  Caution (%s): %s\n", it.Fix.Level, it.Fix.Reason)
			}
			switch answer("  Apply this? [y]es, [N]o, [h]ide for good: ") {
			case "y", "yes":
				ok := true
				for _, in := range it.Fix.Inputs {
					if v, good := askInput(in); good {
						inputs[in.Name] = v
					} else {
						ok = false
					}
				}
				if !ok {
					fmt.Println("  skipped")
					continue
				}
				chosen = append(chosen, it.ID)
				reboot = reboot || it.Fix.Reboot
			case "h", "hide":
				if _, err := m.DismissSetup(it.ID, true); err != nil {
					fmt.Printf("  could not hide it: %v\n", err)
				} else {
					fmt.Println("  hidden on this computer (the setup page can show it again)")
				}
			}
		}
		if len(chosen) == 0 {
			continue
		}
		if reboot && pinned != "" && !ask(fmt.Sprintf("Modemist was started with %s; after the restart the module may not match it. Go ahead? [y/N] ", pinned)) {
			continue
		}
		if err := m.ApplySetup(chosen, inputs, true); err != nil {
			fmt.Printf("  not applied: %v\n", err)
			continue
		}
		printed := map[int]string{}
		for {
			rep := m.SetupReport()
			if rep.Apply != nil {
				for j, st := range rep.Apply.Steps {
					line := fmt.Sprintf("  %-8s %s", st.Status, st.Title)
					if st.Detail != "" {
						line += " — " + st.Detail
					}
					if printed[j] != line {
						fmt.Println(line)
						printed[j] = line
					}
				}
				if !rep.Apply.Running {
					if rep.Apply.Error != "" {
						fmt.Printf("  finished with problems: %s\n", rep.Apply.Error)
					}
					break
				}
			}
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-time.After(300 * time.Millisecond):
			}
		}
		final := waitReports(ctx, []*hub.Module{m}, wait)
		printReport(os.Stdout, m, final[0])
	}
	return nil
}

// askInput asks for a fix's value until it is accepted or left empty.
func askInput(in setup.Input) (string, bool) {
	re, err := regexp.Compile(in.Pattern)
	if err != nil {
		return "", false
	}
	for {
		prompt := "  " + in.Label
		if in.Hint != "" {
			prompt += " (" + in.Hint + ")"
		}
		if in.Value != "" {
			prompt += " [" + in.Value + "]"
		}
		fmt.Print(prompt + ": ")
		line, _ := stdin.ReadString('\n')
		v := strings.TrimSpace(line)
		if v == "" {
			v = in.Value
		}
		switch {
		case v == "":
			return "", false
		case re.MatchString(v):
			return v, true
		}
		fmt.Println("  not accepted; letters, digits, dots and dashes only")
	}
}

func ask(prompt string) bool {
	a := answer(prompt)
	return a == "y" || a == "yes"
}

func answer(prompt string) string {
	fmt.Print(prompt)
	line, _ := stdin.ReadString('\n')
	return strings.ToLower(strings.TrimSpace(line))
}

var stdin = bufio.NewReader(os.Stdin)
