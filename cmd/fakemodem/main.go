//go:build darwin || linux

// Command fakemodem pretends to be a module's AT port on a pseudo-terminal,
// so the tools can be developed and tested without hardware:
//
//	go run ./cmd/fakemodem            # prints e.g. /dev/ttys012
//	modemist term --tty /dev/ttys012
//
// Answers imitate a Quectel RM520N-GL; values are made up. Type "urc" plus
// Enter in the fakemodem window to send an unsolicited +CMTI line.
package main

import (
	"bufio"
	"fmt"
	"os"
	"strings"

	"github.com/creack/pty"

	"github.com/modemist/modemist/internal/fakemodem"
	"github.com/modemist/modemist/internal/port"
)

func main() {
	master, slave, err := pty.Open()
	if err != nil {
		fmt.Fprintln(os.Stderr, "fakemodem:", err)
		os.Exit(1)
	}
	// Put the terminal side in raw mode before any client opens it, and keep
	// it open so the master does not see EOF between clients.
	raw, err := port.OpenTTY(slave.Name())
	if err != nil {
		fmt.Fprintln(os.Stderr, "fakemodem:", err)
		os.Exit(1)
	}
	defer raw.Close()
	defer slave.Close()

	m := fakemodem.New()
	fmt.Println(slave.Name())
	fmt.Fprintln(os.Stderr, "fakemodem: connect with  modemist term --tty", slave.Name())
	fmt.Fprintln(os.Stderr, "fakemodem: type urc, ring, sms (long Chinese) or sms-en + Enter here; Ctrl-C to stop")

	go func() {
		in := bufio.NewScanner(os.Stdin)
		for in.Scan() {
			switch strings.TrimSpace(in.Text()) {
			case "urc":
				m.Inject(`+CMTI: "ME",3`)
			case "ring":
				m.Inject("RING")
				m.Inject(`+CLIP: "10086",129`)
			case "sms":
				if err := m.DeliverSMS("10086", strings.Repeat("尊敬的客户，您本月套餐内通用流量已使用 80%。", 3)); err != nil {
					fmt.Fprintln(os.Stderr, "fakemodem:", err)
				}
			case "sms-en":
				if err := m.DeliverSMS("+8613800138000", "Your verification code is 482913."); err != nil {
					fmt.Fprintln(os.Stderr, "fakemodem:", err)
				}
			}
		}
	}()
	if err := m.Serve(master); err != nil {
		fmt.Fprintln(os.Stderr, "fakemodem:", err)
	}
}
