// Command modemist finds a cellular module on USB and talks AT to it.
//
// This is milestone M0: a command-line tool for bring-up and testing.
//
//	modemist list [--all] [--probe]
//	modemist at [--dev ...] [--if N | --tty PATH] CMD [CMD ...]
//	modemist term [--dev ...] [--if N | --tty PATH]
package main

import (
	"bufio"
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/signal"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/modemist/modemist/internal/at"
	"github.com/modemist/modemist/internal/guard"
	"github.com/modemist/modemist/internal/modem"
	"github.com/modemist/modemist/internal/port"
	"github.com/modemist/modemist/internal/usb"
)

const version = "0.0.1-m0"

func usage() {
	fmt.Fprint(os.Stderr, `modemist `+version+` — talk to USB cellular modules over AT

Usage:
  modemist list [--all] [--probe]       list cellular modules and their interfaces
  modemist at [options] CMD [CMD ...]   send commands, print the answers
  modemist term [options]               interactive AT terminal
  modemist version

Options for at / term:
  --dev VID:PID | BUS.ADDR   pick a device (needed if more than one is plugged in,
                             or if the vendor is not in the built-in list)
  --if N                     use USB interface N, skip probing
  --tty PATH                 use a serial device instead of USB (CDC ACM modules,
                             /dev/ttyUSB* on Linux, cmd/fakemodem)
  --timeout DUR              wait this long for a final result (default 10s)
  --force                    send commands flagged as dangerous without asking
  --sms-text TEXT            (at) text to send when the module prompts with "> "
  --trace                    print raw bytes to stderr

Nothing has been tested on real modules yet. Module data comes from vendor
documents; see docs in the repository.
`)
}

func main() {
	if len(os.Args) < 2 {
		usage()
		os.Exit(2)
	}
	cmd, args := os.Args[1], os.Args[2:]
	var err error
	switch cmd {
	case "list", "ls":
		err = cmdList(args)
	case "at":
		err = cmdAT(args)
	case "term", "terminal":
		err = cmdTerm(args)
	case "version", "--version", "-v":
		fmt.Printf("modemist %s (%s, %s/%s, libusb %s)\n", version, runtime.Version(), runtime.GOOS, runtime.GOARCH, usb.Version())
	case "help", "-h", "--help":
		usage()
	default:
		fmt.Fprintf(os.Stderr, "unknown command %q\n\n", cmd)
		usage()
		os.Exit(2)
	}
	if err != nil {
		var ee exitError
		if errors.As(err, &ee) {
			if ee.msg != "" {
				fmt.Fprintln(os.Stderr, "modemist:", ee.msg)
			}
			os.Exit(ee.code)
		}
		fmt.Fprintln(os.Stderr, "modemist:", err)
		os.Exit(1)
	}
}

type exitError struct {
	code int
	msg  string
}

func (e exitError) Error() string { return e.msg }

// ---------------------------------------------------------------- list

func cmdList(args []string) error {
	fs := flag.NewFlagSet("list", flag.ExitOnError)
	all := fs.Bool("all", false, "show every USB device, not just cellular modules")
	probe := fs.Bool("probe", false, "send AT to each candidate interface to find the AT port")
	timeout := fs.Duration("timeout", 1500*time.Millisecond, "probe timeout per interface")
	fs.Parse(args)

	ctx, err := usb.NewContext()
	if err != nil {
		return err
	}
	defer ctx.Close()
	devs, err := ctx.List(func(vid, pid uint16) bool { return modem.IsCellularVendor(vid) })
	if err != nil {
		return err
	}
	shown := 0
	for _, d := range devs {
		cell := modem.IsCellularVendor(d.VID)
		if !cell && !*all {
			continue
		}
		shown++
		printDevice(d, cell)
		if *probe && cell {
			cands := modem.ATCandidates(d)
			if len(cands) == 0 {
				fmt.Println("    probe: no vendor-specific serial interface to probe")
			}
			for _, iface := range cands {
				r := modem.Probe(ctx, d, iface, *timeout)
				switch {
				case r.OK:
					fmt.Printf("    probe #%d: OK  ← AT port\n", iface)
				case r.Final != "":
					fmt.Printf("    probe #%d: answered %s\n", iface, r.Final)
				case errors.Is(r.Err, at.ErrTimeout):
					fmt.Printf("    probe #%d: no answer\n", iface)
				default:
					fmt.Printf("    probe #%d: %v\n", iface, r.Err)
				}
			}
		}
		fmt.Println()
	}
	if shown == 0 {
		others := len(devs)
		fmt.Printf("No cellular module found (%d other USB devices; --all shows them).\n", others)
		fmt.Println("A module's USB appears about 25 s after it powers on. If the vendor is not")
		fmt.Println("in the built-in list, use --all and then --dev VID:PID.")
	}
	return nil
}

func printDevice(d usb.Device, cell bool) {
	name := ""
	if m, ok := modem.Lookup(d.VID, d.PID); ok {
		name = m.Name
	} else if v, ok := modem.Vendors[d.VID]; ok {
		name = v + " (unknown model)"
	}
	strs := strings.TrimSpace(strings.Join(nonEmpty(d.Manufacturer, d.Product), " / "))
	fmt.Printf("%s  %04x:%04x  %s\n", d.Key(), d.VID, d.PID, name)
	if strs != "" {
		fmt.Printf("    usb strings: %s\n", strs)
	}
	path := ""
	for i, p := range d.Ports {
		if i > 0 {
			path += "."
		}
		path += strconv.Itoa(p)
	}
	fmt.Printf("    speed: %s   port path: %s\n", d.SpeedName(), path)
	if !cell {
		return
	}
	m, known := modem.Lookup(d.VID, d.PID)
	if known {
		fmt.Printf("    mode: %s\n", m.Mode)
		switch {
		case m.Download:
			fmt.Println("    note: flashing mode — no AT port")
		case m.NoAT:
			fmt.Println("    note: this USB mode has no dedicated AT port")
		}
	}
	cands := map[int]int{}
	for i, c := range modem.ATCandidates(d) {
		cands[c] = i + 1
	}
	for _, itf := range d.Interfaces {
		note := ""
		if known && itf.Number == m.ATInterface {
			note = "  ← AT (documented)"
		} else if rank, ok := cands[itf.Number]; ok {
			note = fmt.Sprintf("  (AT candidate %d)", rank)
		}
		eps := ""
		if in, out, ok := itf.BulkPair(); ok {
			eps = fmt.Sprintf("  bulk in 0x%02x out 0x%02x", in.Address, out.Address)
		}
		fmt.Printf("    #%-2d %02x/%02x/%02x  %-26s%s%s\n", itf.Number, itf.Class, itf.SubClass, itf.Protocol, modem.Role(itf), eps, note)
	}
	if modem.HasACM(d) {
		fmt.Println("    has a CDC ACM interface: the OS exposes it as /dev/cu.usbmodem* (macOS) or /dev/ttyACM* (Linux); use --tty")
	}
}

func nonEmpty(ss ...string) []string {
	var out []string
	for _, s := range ss {
		if strings.TrimSpace(s) != "" {
			out = append(out, s)
		}
	}
	return out
}

// ---------------------------------------------------------------- opening

type connOpts struct {
	dev     string
	iface   int
	tty     string
	timeout time.Duration
	force   bool
	trace   bool
}

func addConnFlags(fs *flag.FlagSet, o *connOpts) {
	fs.StringVar(&o.dev, "dev", "", "device: VID:PID or BUS.ADDR")
	fs.IntVar(&o.iface, "if", -1, "USB interface number of the AT port")
	fs.StringVar(&o.tty, "tty", "", "serial device path instead of USB")
	fs.DurationVar(&o.timeout, "timeout", 10*time.Second, "time to wait for a final result")
	fs.BoolVar(&o.force, "force", false, "send dangerous commands without asking")
	fs.BoolVar(&o.trace, "trace", false, "print raw bytes to stderr")
}

// open returns a ready session and a cleanup function.
func open(o connOpts) (*at.Session, func(), error) {
	s, closeFn, err := openRaw(o)
	if err != nil {
		return nil, nil, err
	}
	// Sync: lets the session learn whether the module echoes, and absorbs a
	// final result left over from a previous program.
	if _, err := s.Exec(context.Background(), "AT", 2*time.Second); err != nil {
		fmt.Fprintf(os.Stderr, "warning: module did not answer AT (%v); continuing\n", err)
	}
	return s, closeFn, nil
}

func openRaw(o connOpts) (*at.Session, func(), error) {
	var opts []at.Option
	if o.trace {
		var mu sync.Mutex
		opts = append(opts, at.WithTrace(func(dir string, data []byte) {
			mu.Lock()
			defer mu.Unlock()
			fmt.Fprintf(os.Stderr, "%s %q\n", dir, data)
		}))
	}
	if o.tty != "" {
		p, err := port.OpenTTY(o.tty)
		if err != nil {
			return nil, nil, err
		}
		s := at.NewSession(p, opts...)
		return s, func() { s.Close() }, nil
	}

	ctx, err := usb.NewContext()
	if err != nil {
		return nil, nil, err
	}
	devs, err := ctx.List(func(vid, pid uint16) bool { return modem.IsCellularVendor(vid) })
	if err != nil {
		ctx.Close()
		return nil, nil, err
	}
	dev, err := pickDevice(devs, o.dev)
	if err != nil {
		ctx.Close()
		return nil, nil, err
	}
	var p *port.USBPort
	iface := o.iface
	if iface >= 0 {
		p, err = port.OpenUSB(ctx, dev, iface)
	} else {
		var results []modem.ProbeResult
		p, iface, results, err = modem.FindAT(ctx, dev, 1500*time.Millisecond)
		if err != nil {
			for _, r := range results {
				fmt.Fprintf(os.Stderr, "  probe #%d: final=%q err=%v\n", r.Interface, r.Final, r.Err)
			}
		}
	}
	if err != nil {
		ctx.Close()
		return nil, nil, err
	}
	fmt.Fprintf(os.Stderr, "using %s\n", p.Name())
	s := at.NewSession(p, opts...)
	return s, func() { s.Close(); ctx.Close() }, nil
}

func pickDevice(devs []usb.Device, sel string) (usb.Device, error) {
	if sel != "" {
		var matches []usb.Device
		for _, d := range devs {
			if d.Key() == sel || fmt.Sprintf("%d.%d", d.Bus, d.Address) == sel ||
				strings.EqualFold(fmt.Sprintf("%04x:%04x", d.VID, d.PID), sel) {
				matches = append(matches, d)
			}
		}
		switch len(matches) {
		case 0:
			return usb.Device{}, fmt.Errorf("no USB device matches %q (see `modemist list --all`)", sel)
		case 1:
			return matches[0], nil
		}
		return usb.Device{}, fmt.Errorf("%d devices match %q; use BUS.ADDR from `modemist list`", len(matches), sel)
	}
	var cell []usb.Device
	for _, d := range devs {
		if modem.IsCellularVendor(d.VID) {
			cell = append(cell, d)
		}
	}
	switch len(cell) {
	case 0:
		return usb.Device{}, errors.New("no cellular module found (USB shows up ~25 s after power-on; unknown vendor? use --dev VID:PID)")
	case 1:
		return cell[0], nil
	}
	var keys []string
	for _, d := range cell {
		keys = append(keys, fmt.Sprintf("%s (%04x:%04x)", d.Key(), d.VID, d.PID))
	}
	return usb.Device{}, fmt.Errorf("several modules found: %s; pick one with --dev", strings.Join(keys, ", "))
}

// ---------------------------------------------------------------- at

func cmdAT(args []string) error {
	fs := flag.NewFlagSet("at", flag.ExitOnError)
	var o connOpts
	addConnFlags(fs, &o)
	smsText := fs.String("sms-text", "", "text to send when the module prompts with \"> \"")
	fs.Parse(args)
	cmds := fs.Args()
	if len(cmds) == 0 {
		return exitError{2, "at: no command given, e.g. modemist at ATI 'AT+CSQ'"}
	}
	for _, c := range cmds {
		f := guard.Check(c)
		if f.Level == guard.Block {
			return exitError{2, fmt.Sprintf("refusing %q: %s", c, f.Reason)}
		}
		if f.Level >= guard.Warn && !o.force {
			return exitError{2, fmt.Sprintf("%s: %q: %s\n  add --force to send it anyway", f.Level, c, f.Reason)}
		}
	}

	s, closeFn, err := open(o)
	if err != nil {
		return err
	}
	defer closeFn()

	code := 0
	for _, c := range cmds {
		var onPrompt at.PromptFunc
		if *smsText != "" {
			onPrompt = func() (string, bool) { return *smsText, false }
		}
		r, err := s.ExecPrompt(context.Background(), c, o.timeout, onPrompt)
		printResponse(os.Stdout, r, err)
		switch {
		case err != nil:
			code = 3
		case !r.OK() && code == 0:
			code = 1
		}
		if err != nil && !errors.Is(err, at.ErrTimeout) {
			break
		}
	}
	if code != 0 {
		return exitError{code, ""}
	}
	return nil
}

func printResponse(w io.Writer, r at.Response, err error) {
	fmt.Fprintf(w, "› %s\n", r.Command)
	for _, l := range r.Lines {
		fmt.Fprintln(w, l)
	}
	if r.Prompted {
		fmt.Fprintln(w, "(module asked for text with \"> \")")
	}
	switch {
	case err != nil:
		fmt.Fprintf(w, "✗ %v (after %s)\n", err, r.Elapsed.Round(time.Millisecond))
	default:
		fmt.Fprintf(w, "%s  · %s\n", r.Final, r.Elapsed.Round(time.Millisecond))
	}
}

// ---------------------------------------------------------------- term

func cmdTerm(args []string) error {
	fs := flag.NewFlagSet("term", flag.ExitOnError)
	var o connOpts
	addConnFlags(fs, &o)
	fs.Parse(args)

	s, closeFn, err := open(o)
	if err != nil {
		return err
	}
	defer closeFn()

	var outMu sync.Mutex
	say := func(format string, a ...any) {
		outMu.Lock()
		defer outMu.Unlock()
		fmt.Printf(format, a...)
	}

	go func() {
		for u := range s.URCs() {
			say("« %s  [%s]\n", u, time.Now().Format("15:04:05"))
		}
	}()
	sig := make(chan os.Signal, 1)
	signal.Notify(sig, os.Interrupt, syscall.SIGTERM)
	go func() {
		<-sig
		say("\nclosing\n")
		closeFn()
		os.Exit(130)
	}()
	go func() {
		<-s.Done()
		if err := s.Err(); err != nil {
			say("\nport closed: %v\n", err)
			os.Exit(1)
		}
	}()

	say("Type AT commands. :help for help, :q to quit. Unsolicited lines show as «.\n")
	in := bufio.NewScanner(os.Stdin)
	in.Buffer(make([]byte, 64*1024), 64*1024)
	timeout := o.timeout
	for {
		say("AT> ")
		if !in.Scan() {
			say("\n")
			return nil
		}
		line := strings.TrimSpace(in.Text())
		switch {
		case line == "":
			continue
		case line == ":q" || line == ":quit" || line == "exit":
			return nil
		case line == ":help":
			say("  any line starting with AT is sent as is\n  :timeout 30s   change the wait for a final result (now %s)\n  :q             quit\n  SMS: after AT+CMGS the module prompts \"> \"; type the text (Enter sends, empty line cancels)\n", timeout)
			continue
		case strings.HasPrefix(line, ":timeout"):
			d, err := time.ParseDuration(strings.TrimSpace(strings.TrimPrefix(line, ":timeout")))
			if err != nil {
				say("bad duration: %v\n", err)
				continue
			}
			timeout = d
			say("timeout %s\n", timeout)
			continue
		case !strings.HasPrefix(strings.ToUpper(line), "AT"):
			say("not an AT command (starts with AT); :help for help\n")
			continue
		}
		f := guard.Check(line)
		if f.Level == guard.Block {
			say("refused: %s\n", f.Reason)
			continue
		}
		if f.Level >= guard.Warn && !o.force {
			say("%s: %s\ntype yes to send: ", f.Level, f.Reason)
			if !in.Scan() || strings.TrimSpace(in.Text()) != "yes" {
				say("not sent\n")
				continue
			}
		}
		r, err := s.ExecPrompt(context.Background(), line, timeout, func() (string, bool) {
			say("> (text; Enter sends, empty line cancels) ")
			if !in.Scan() {
				return "", true
			}
			t := in.Text()
			return t, strings.TrimSpace(t) == ""
		})
		outMu.Lock()
		printResponse(os.Stdout, r, err)
		outMu.Unlock()
	}
}
