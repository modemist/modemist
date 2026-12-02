package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"runtime"
	"syscall"
	"time"

	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/devui"
	"github.com/modemist/modemist/internal/server"
	"github.com/modemist/modemist/internal/store"
	"github.com/modemist/modemist/internal/usb"
)

func cmdServe(args []string) error {
	fs := flag.NewFlagSet("serve", flag.ExitOnError)
	listen := fs.String("listen", "127.0.0.1:7280", "address to listen on (loopback only)")
	dev := fs.String("dev", "", "device: VID:PID or BUS.ADDR")
	iface := fs.Int("if", -1, "USB interface number of the AT port")
	tty := fs.String("tty", "", "serial device path instead of USB")
	poll := fs.Duration("poll", 5*time.Second, "status refresh interval")
	openUI := fs.Bool("open", false, "open the web UI in the browser")
	profDir := fs.String("profiles", "", "your own module profiles (default: <config dir>/Modemist/profiles)")
	dbPath := fs.String("db", "", "message archive file (default: <config dir>/Modemist/modemist.db; \":memory:\" keeps nothing)")
	fs.Parse(args)

	host, _, err := net.SplitHostPort(*listen)
	if err != nil {
		return err
	}
	if ip := net.ParseIP(host); host != "localhost" && (ip == nil || !ip.IsLoopback()) {
		return exitError{2, "serve: only loopback addresses are allowed for now (no login yet)"}
	}

	logger := log.New(os.Stderr, "", log.LstdFlags)
	reg, pdir, err := loadProfiles(*profDir)
	if err != nil {
		return fmt.Errorf("profiles (%s): %w", pdir, err)
	}
	logger.Printf("profiles: built-in + %s", pdir)
	var smsStore device.SMSStore
	if *dbPath != ":memory:" {
		path := *dbPath
		if path == "" {
			if path, err = store.DefaultPath(); err != nil {
				return err
			}
		}
		st, err := store.Open(path)
		if err != nil {
			if errors.Is(err, store.ErrInUse) {
				return exitError{1, "serve: " + err.Error() + " (is another modemist serve running?)"}
			}
			return err
		}
		defer st.Close()
		smsStore = st
		logger.Printf("message archive: %s", st.Path())
	} else {
		logger.Printf("message archive: in memory only")
	}
	var ctx *usb.Context
	if *tty == "" {
		if ctx, err = usb.NewContext(); err != nil {
			return err
		}
		defer ctx.Close()
	}
	target := device.Target{TTY: *tty, Dev: *dev, Iface: *iface}
	m := device.NewManager(device.Config{
		Open: func() (io.ReadWriteCloser, device.Info, error) {
			return device.Open(ctx, target, 1500*time.Millisecond)
		},
		PollInterval: *poll,
		Store:        smsStore,
		Profiles:     reg,
		Logf:         logger.Printf,
	})

	runCtx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	go m.Run(runCtx)

	ln, err := net.Listen("tcp", *listen)
	if err != nil {
		return err
	}
	srv := &http.Server{Handler: server.New(m, devui.FS()), ReadHeaderTimeout: 10 * time.Second}
	url := "http://" + ln.Addr().String() + "/"
	logger.Printf("modemist %s serving %s", version, url)
	if *openUI {
		openBrowser(url)
	}
	go func() {
		<-runCtx.Done()
		sctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		srv.Shutdown(sctx)
	}()
	if err := srv.Serve(ln); err != nil && !errors.Is(err, http.ErrServerClosed) {
		return err
	}
	return nil
}

func openBrowser(url string) {
	var cmd *exec.Cmd
	switch runtime.GOOS {
	case "darwin":
		cmd = exec.Command("open", url)
	case "windows":
		cmd = exec.Command("rundll32", "url.dll,FileProtocolHandler", url)
	default:
		cmd = exec.Command("xdg-open", url)
	}
	if err := cmd.Start(); err != nil {
		fmt.Fprintln(os.Stderr, "could not open browser:", err)
	}
}
