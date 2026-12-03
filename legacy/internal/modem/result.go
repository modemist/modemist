package modem

// ProbeResult is what happened when we sent "AT" to one interface.
type ProbeResult struct {
	Interface int
	OK        bool
	Final     string // final result code, if any
	Err       error
}
