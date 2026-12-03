package hostnet

import (
	"regexp"
	"strconv"
	"strings"
)

// ioNode is one "+-o" object of `ioreg -l` output.
type ioNode struct {
	depth    int
	class    string
	props    map[string]string
	children []*ioNode
}

var (
	ioNodeRE = regexp.MustCompile(`\+-o .*?<class ([A-Za-z0-9_]+)`)
	ioPropRE = regexp.MustCompile(`"([^"]+)" = (.*)$`)
)

// parseIOReg finds the USB device at bus / addr (libusb on macOS numbers
// the bus by the top byte of locationID and uses "USB Address") and
// returns the BSD names of the network interfaces below it.
func parseIOReg(text string, bus, addr int, vid, pid uint16) []string {
	names, _ := findIOReg(text, bus, addr, vid, pid)
	return names
}

// findIOReg is parseIOReg that also says whether the device was found.
func findIOReg(text string, bus, addr int, vid, pid uint16) ([]string, bool) {
	var roots, stack []*ioNode
	var cur *ioNode
	for _, line := range strings.Split(text, "\n") {
		if i := strings.Index(line, "+-o "); i >= 0 {
			m := ioNodeRE.FindStringSubmatch(line)
			n := &ioNode{depth: i, props: map[string]string{}}
			if m != nil {
				n.class = m[1]
			}
			for len(stack) > 0 && stack[len(stack)-1].depth >= i {
				stack = stack[:len(stack)-1]
			}
			if len(stack) == 0 {
				roots = append(roots, n)
			} else {
				p := stack[len(stack)-1]
				p.children = append(p.children, n)
			}
			stack = append(stack, n)
			cur = n
			continue
		}
		if cur == nil {
			continue
		}
		if m := ioPropRE.FindStringSubmatch(strings.TrimSpace(strings.TrimLeft(line, " |"))); m != nil {
			if _, seen := cur.props[m[1]]; !seen {
				cur.props[m[1]] = strings.Trim(m[2], `"`)
			}
		}
	}
	num := func(n *ioNode, k string) int {
		v, err := strconv.Atoi(n.props[k])
		if err != nil {
			return -1
		}
		return v
	}
	var found []string
	var walk func(n *ioNode) bool
	walk = func(n *ioNode) bool {
		if n.class == "IOUSBHostDevice" && num(n, "idVendor") == int(vid) && num(n, "idProduct") == int(pid) &&
			num(n, "USB Address") == addr && num(n, "locationID")>>24 == bus {
			found = netNames(n, true)
			return true
		}
		for _, c := range n.children {
			if walk(c) {
				return true
			}
		}
		return false
	}
	for _, r := range roots {
		if walk(r) {
			return found, true
		}
	}
	return nil, false
}

// netNames collects "BSD Name"s below a device, not crossing into other
// USB devices (a hub's children are their own devices).
func netNames(n *ioNode, top bool) []string {
	var out []string
	if !top && n.class == "IOUSBHostDevice" {
		return nil
	}
	if b := n.props["BSD Name"]; b != "" && isNetName(b) {
		out = append(out, b)
	}
	for _, c := range n.children {
		out = append(out, netNames(c, false)...)
	}
	return out
}
