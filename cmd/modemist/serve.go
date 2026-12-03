package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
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
	"github.com/modemist/modemist/internal/hub"
	"github.com/modemist/modemist/internal/server"
	"github.com/modemist/modemist/internal/store"
)

func cmdServe(args []string) error {
	fs := flag.NewFlagSet("serve", flag.ExitOnError)
	listen := fs.String("listen", "127.0.0.1:7280", "address to listen on (loopback only)")
	df := addDeviceFlags(fs)
	poll := fs.Duration("poll", 5*time.Second, "status refresh interval")
	openUI := fs.Bool("open", false, "open the web UI in the browser")
	profDir := fs.String("profiles", "", "your own module profiles (default: <config dir>/Modemist/profiles)")
	keep := fs.Bool("keep-in-module", false, "keep received messages in the module (by default they are removed once safely in the archive; never with --db :memory:)")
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
	opt, err := df.setupOptions()
	if err != nil {
		return err
	}
	scanner, closeScan, err := df.scanner(logger.Printf)
	if err != nil {
		return err
	}
	defer closeScan()
	logger.Printf("setup checks are for %s", opt.Host.Name)
	h := hub.New(hub.Config{
		Scanner: scanner,
		Manager: device.Config{PollInterval: *poll, Store: smsStore, Profiles: reg, KeepInModule: *keep},
		Setup:   opt,
		Logf:    logger.Printf,
	})

	runCtx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	runDone := make(chan struct{})
	go func() { h.Run(runCtx); close(runDone) }()
	// Before USB and the archive are closed (deferred above): stop and wait
	// until every module's port is closed.
	defer func() { stop(); <-runDone }()

	ln, err := net.Listen("tcp", *listen)
	if err != nil {
		return err
	}
	srv := &http.Server{Handler: server.New(server.FromHub(h), devui.FS()), ReadHeaderTimeout: 10 * time.Second}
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
