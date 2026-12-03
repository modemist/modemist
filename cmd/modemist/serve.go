package main

import (
	"context"
	"crypto/tls"
	"errors"
	"flag"
	"fmt"
	"github.com/modemist/modemist/internal/certs"
	"log"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"runtime"
	"syscall"
	"time"

	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/devui"
	"github.com/modemist/modemist/internal/hub"
	"github.com/modemist/modemist/internal/media"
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
	inModule := fs.Bool("in-module", false, "this copy runs inside the module: --listen may be the module's USB network address (e.g. 192.168.225.1:7280), which the iPad or computer it is plugged into reaches; call sound uses that address too")
	soundStream := fs.String("sound-stream", "", "call sound as raw 8 kHz 16-bit samples from tcp://host:port or a file (inside a module: what taps the call sound)")
	moduleBackend := fs.String("module-backend", "", "on a computer: the address of the Modemist inside the module (default: looked for on the module's network interface)")
	tlsDir := fs.String("tls-dir", "", "with --in-module: where the module's own certificates are kept (default: <config dir>/Modemist/tls)")
	fs.Parse(args)

	host, _, err := net.SplitHostPort(*listen)
	if err != nil {
		return err
	}
	listenIP := net.ParseIP(host)
	switch {
	case host == "localhost" || (listenIP != nil && listenIP.IsLoopback()):
	case *inModule && listenIP != nil && !listenIP.IsUnspecified():
		// inside a module: its own USB network address only
	case *inModule:
		return exitError{2, "serve --in-module: --listen must be the module's own address (e.g. 192.168.225.1:7280), not every address"}
	default:
		return exitError{2, "serve: only loopback addresses are allowed (no login yet); inside a module use --in-module"}
	}
	mcfg := device.Config{PollInterval: *poll, KeepInModule: *keep, SoundSource: df.soundSource(), ModuleBackend: *moduleBackend}
	var serverHosts []string
	if *inModule {
		mcfg.NoSoundRelay = true
		if listenIP != nil && !listenIP.IsLoopback() {
			mcfg.SoundIPs = []net.IP{listenIP}
			serverHosts = []string{listenIP.String()}
		}
	}
	if *soundStream != "" {
		src, err := media.StreamAt(*soundStream)
		if err != nil {
			return exitError{2, "serve: " + err.Error()}
		}
		mcfg.SoundSource = src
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
	mcfg.Store, mcfg.Profiles = smsStore, reg
	h := hub.New(hub.Config{
		Scanner: scanner,
		Manager: mcfg,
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
	sopt := server.Options{Hosts: serverHosts}
	var store *certs.Store
	if len(serverHosts) > 0 { // inside a module, on its network address: HTTPS too
		dir := *tlsDir
		if dir == "" {
			cfg, err := os.UserConfigDir()
			if err != nil {
				return exitError{2, "serve --in-module: set --tls-dir (no config directory here)"}
			}
			dir = filepath.Join(cfg, "Modemist", "tls")
		}
		if store, err = certs.Open(dir, listenIP); err != nil {
			return fmt.Errorf("certificates (%s): %w", dir, err)
		}
		sopt.Certs = store
	}
	handler := server.NewWith(server.FromHub(h), devui.FS(), sopt)
	servers := []*http.Server{{Handler: handler, ReadHeaderTimeout: 10 * time.Second}}
	url := "http://" + ln.Addr().String() + "/"
	if store != nil {
		servers = append(servers, &http.Server{Handler: handler, ReadHeaderTimeout: 10 * time.Second, TLSConfig: store.TLSConfig()})
		logger.Printf("certificate: install it from %scert (fingerprint %s), then open https://%s/", url, store.Fingerprint(), ln.Addr())
	}
	logger.Printf("modemist %s serving %s", version, url)
	if *openUI {
		openBrowser(url)
	}
	go func() {
		<-runCtx.Done()
		sctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		for _, s := range servers {
			s.Shutdown(sctx)
		}
	}()
	if store == nil {
		if err := servers[0].Serve(ln); err != nil && !errors.Is(err, http.ErrServerClosed) {
			return err
		}
		return nil
	}
	tlsLn, plainLn := server.Split(ln)
	errs := make(chan error, 2)
	go func() { errs <- servers[0].Serve(plainLn) }()
	go func() { errs <- servers[1].Serve(tls.NewListener(tlsLn, servers[1].TLSConfig)) }()
	if err := <-errs; err != nil && !errors.Is(err, http.ErrServerClosed) && !errors.Is(err, net.ErrClosed) {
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
