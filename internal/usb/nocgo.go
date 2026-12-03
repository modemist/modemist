//go:build !cgo

package usb

// Context stands in for the libusb context.
type Context struct{}

// NewContext fails: there is no libusb in this build.
func NewContext() (*Context, error) { return nil, ErrNoLibUSB }

// Close does nothing.
func (ctx *Context) Close() {}

// List fails: there is no libusb in this build.
func (ctx *Context) List(wantStrings func(vid, pid uint16) bool) ([]Device, error) {
	return nil, ErrNoLibUSB
}

// SpeedName is not known without libusb.
func (d Device) SpeedName() string { return "unknown" }

// Version says there is no libusb.
func Version() string { return "none" }
