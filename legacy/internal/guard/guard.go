// Package guard flags AT commands that can make a module unreachable, drop
// service, or that Modemist refuses to send at all.
//
// The list comes from vendor manuals and community reports collected while
// planning the project; none of it has been reproduced on hardware yet.
package guard

import (
	"regexp"
	"strings"
)

// Level says how careful the caller must be.
type Level int

const (
	// None: nothing known against this command.
	None Level = iota
	// Warn: may disconnect, reboot or wear flash; confirm before sending.
	Warn
	// Danger: may leave the module unreachable from this computer.
	Danger
	// Block: Modemist never sends this (e.g. changing the IMEI).
	Block
)

func (l Level) String() string {
	switch l {
	case Warn:
		return "warning"
	case Danger:
		return "danger"
	case Block:
		return "blocked"
	}
	return "ok"
}

// Finding explains why a command was flagged.
type Finding struct {
	Level  Level
	Reason string
}

type rule struct {
	re     *regexp.Regexp
	level  Level
	reason string
}

// Patterns match the command with spaces removed, upper-cased.
var rules = []rule{
	// --- never sent ---
	{re(`^AT\+EGMR=1,7`), Block, "writes the IMEI (illegal in many countries)"},
	{re(`^AT\+EGMR=1,10`), Block, "writes the IMEI of SIM slot 2 (illegal in many countries)"},
	{re(`^AT\+GTSN=`), Block, "Fibocom serial/IMEI write"},
	{re(`^AT\+SPIMEI=`), Block, "UNISOC IMEI write"},
	{re(`^AT\+QSIMLOCK=`), Block, "SIM lock configuration"},

	// --- can leave the module unreachable ---
	{re(`^AT\+QCFG="USBCFG",`), Danger, "changes the USB VID/PID and interface set; a wrong value means the computer can no longer see the module. Read the current value first and change one field only"},
	{re(`^AT\+QCFG="USBMODE",.*HOST`), Danger, "switches the module's USB to host mode; the device port disappears and only USB_BOOT recovery helps (RM500U)"},
	{re(`^AT\+GTUSBMODE=(20|24|28|31)$`), Danger, "this Fibocom USB mode has no dedicated AT port; you may not be able to switch back from the computer"},
	{re(`^AT\+QCFG="DATA_INTERFACE",1`), Danger, "moves the data interface to PCIe; the USB network interface goes away after reboot"},
	{re(`^AT\+QCFG="PCIE[/-]MODE",`), Danger, "changes the PCIe mode; on RM500U, EP mode without a host driver can boot-loop"},
	{re(`^AT\+SPENGMD=0,1,0`), Danger, "puts the AT port into continuous engineering output until reboot (UNISOC)"},

	// --- may drop service, reboot, or wear flash ---
	{re(`^AT\+QCFG="USBNET",3`), Warn, "RNDIS; on RM500Q some users could not find a working AT port afterwards"},
	{re(`^AT\+QCFG="USBNET",`), Warn, "changes the USB network mode; takes effect after reboot and the computer will see a different network interface"},
	{re(`^AT\+GTUSBMODE=\d+`), Warn, "changes the USB mode; takes effect after reboot. Check that the new mode still has an AT port"},
	{re(`^AT\+QNWLOCK=`), Warn, "cell lock; a wrong cell means no service (Quectel says it is for testing)"},
	{re(`^AT\+QNWLOCKFREQ=`), Warn, "frequency lock; a wrong value means no service"},
	{re(`^AT\+GTCELLLOCK=1`), Warn, "cell / frequency lock; a wrong value means no service"},
	{re(`^AT\+CCELLCFG=1|^AT\+C5GCELLCFG=`), Warn, "cell lock; a wrong value means no service"},
	{re(`^AT\+QNWCFG="(LTE|NR5G)_EARFCN_LOCK"`), Warn, "frequency lock; locking an unsupported band can crash the module"},
	{re(`^AT\+QMBNCFG="AUTOSEL",1`), Warn, "automatic MBN selection; the module may reboot by itself"},
	{re(`^AT\+QMAP="IPPT_NAT",`), Warn, "changing IP passthrough NAT drops all data calls"},
	{re(`^AT\+QMAP="MPDN_RULE",0,`), Warn, "changing rule 0 may reboot the module if its VLAN changes"},
	{re(`^AT\+QCFG="USBSPEED",`), Warn, "changes the USB speed limit after reboot"},
	{re(`^AT\+QFOTADL=|^AT\+QFIREHOSE`), Warn, "firmware update; do not unplug until it finishes"},
	{re(`^AT\+QUIMSLOT=`), Warn, "switches SIM slot; fine occasionally, but frequent switching wears flash"},
	{re(`^AT\+QPOWD|^AT\+CPWROFF|^AT\+CPOF`), Warn, "powers the module off; it stays off until power is cycled"},
}

func re(s string) *regexp.Regexp { return regexp.MustCompile(s) }

// Check returns the most severe finding for cmd, or Level None.
func Check(cmd string) Finding {
	c := strings.ToUpper(strings.Join(strings.Fields(cmd), ""))
	best := Finding{Level: None}
	for _, r := range rules {
		if r.level > best.Level && r.re.MatchString(c) {
			best = Finding{Level: r.level, Reason: r.reason}
		}
	}
	return best
}

// Rule is an extra check, e.g. from a module profile.
type Rule struct {
	Pattern *regexp.Regexp // matched against the command with spaces removed, upper-cased
	Level   Level
	Reason  string
}

// ParseLevel turns "warn" / "danger" / "block" into a Level.
func ParseLevel(s string) (Level, bool) {
	switch s {
	case "warn":
		return Warn, true
	case "danger":
		return Danger, true
	case "block":
		return Block, true
	case "":
		return None, true
	}
	return None, false
}

// CheckWith is Check plus extra rules; the most severe finding wins. Extra
// rules can add risks but never lower the built-in ones.
func CheckWith(cmd string, extra []Rule) Finding {
	best := Check(cmd)
	c := strings.ToUpper(strings.Join(strings.Fields(cmd), ""))
	for _, r := range extra {
		if r.Level > best.Level && r.Pattern.MatchString(c) {
			best = Finding{Level: r.Level, Reason: r.Reason}
		}
	}
	return best
}
