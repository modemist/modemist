package main

import (
	"flag"
	"fmt"
	"strconv"
	"time"

	"github.com/modemist/modemist/internal/device"
	"github.com/modemist/modemist/internal/fakemodem"
	"github.com/modemist/modemist/internal/fakeusb"
	"github.com/modemist/modemist/internal/hostnet"
	"github.com/modemist/modemist/internal/setup"
	"github.com/modemist/modemist/internal/usb"
)

// deviceFlags are the options serve and setup share for finding modules.
type deviceFlags struct {
	dev   *string
	iface *int
	tty   *string
	fake  *int
	host  *string
}

func addDeviceFlags(fs *flag.FlagSet) deviceFlags {
	return deviceFlags{
		dev:   fs.String("dev", "", "only this device: VID:PID or BUS.ADDR (default: every module plugged in)"),
		iface: fs.Int("if", -1, "USB interface number of the AT port (default: probe)"),
		tty:   fs.String("tty", "", "serial device path instead of USB"),
		fake:  fs.Int("fake", 0, "development: N fake modules instead of USB (no hardware needed)"),
		host:  fs.String("host", "", "set up for this kind of computer instead of this one: "+fmt.Sprint(setup.HostKinds())),
	}
}

// scanner builds what the hub scans; close releases USB.
func (f deviceFlags) scanner(logf func(string, ...any)) (sc device.Scanner, closeFn func(), err error) {
	switch {
	case *f.fake > 0:
		bus := fakeusb.New()
		for i := 1; i <= *f.fake; i++ {
			imei := fmt.Sprintf("8600000000000%02d", i)
			m := fakeusb.WithIMEI(imei)
			if i == 2 {
				m = fakemodem.NewFresh() // the second one is fresh from the shop
				m.Set("AT+CGSN", imei, "OK")
				m.SetICCID(fmt.Sprintf("8986000000000000%04d", i))
			}
			bus.RebootOnCommand(m, 3*time.Second)
			bus.Plug(m)
		}
		logf("development mode: %d fake modules", *f.fake)
		return bus, func() {}, nil
	case *f.tty != "":
		return device.TTYScanner{Path: *f.tty}, func() {}, nil
	}
	ctx, err := usb.NewContext()
	if err != nil {
		return nil, nil, err
	}
	return &device.USBScanner{Ctx: ctx, Dev: *f.dev, Iface: *f.iface, ProbeTimeout: 1500 * time.Millisecond}, ctx.Close, nil
}

// setupOptions: the host to set up for, and whether a flag pins one device.
func (f deviceFlags) setupOptions() (setup.Options, error) {
	opt := setup.Options{Host: setup.DetectHost()}
	if *f.host != "" {
		h, ok := setup.HostByKind(*f.host)
		if !ok {
			return opt, exitError{2, fmt.Sprintf("--host %q: use one of %v", *f.host, setup.HostKinds())}
		}
		opt.Host = h
	}
	if *f.fake > 0 {
		// Fake modules: keep "don't show again" in memory, and there is no
		// real interface to look for.
		opt.Dismiss = &setup.MemStore{}
		opt.NICs = func(device.Info) ([]hostnet.NIC, error) { return nil, setup.ErrNotUSB }
	} else {
		path, err := setup.DefaultStorePath()
		if err != nil {
			return opt, err
		}
		opt.Dismiss = setup.NewFileStore(path)
	}
	switch {
	case *f.dev != "":
		opt.Pinned = "--dev " + *f.dev
	case *f.iface >= 0:
		opt.Pinned = "--if " + strconv.Itoa(*f.iface)
	case *f.tty != "":
		opt.Pinned = "--tty " + *f.tty
	}
	return opt, nil
}
