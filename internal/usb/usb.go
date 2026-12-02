// Package usb is a deliberately small cgo wrapper around libusb-1.0.
//
// It only covers what Modemist needs to talk to a cellular module's AT port:
// enumerate devices and their interfaces, open a device, claim one interface,
// and do bulk / control transfers on it. It never sets the device
// configuration and never detaches kernel drivers, so interfaces that the
// operating system already uses (ECM / NCM network) are left alone.
package usb

/*
#cgo darwin CFLAGS: -I/opt/homebrew/include/libusb-1.0 -I/usr/local/include/libusb-1.0
#cgo darwin LDFLAGS: -L/opt/homebrew/lib -L/usr/local/lib -lusb-1.0
#cgo linux pkg-config: libusb-1.0
#include <libusb.h>
#include <stdlib.h>

static const struct libusb_interface_descriptor *mm_altsetting(const struct libusb_config_descriptor *c, int i, int a) {
	return &c->interface[i].altsetting[a];
}
static int mm_num_altsetting(const struct libusb_config_descriptor *c, int i) {
	return c->interface[i].num_altsetting;
}
static const struct libusb_endpoint_descriptor *mm_endpoint(const struct libusb_interface_descriptor *d, int e) {
	return &d->endpoint[e];
}
*/
import "C"

import (
	"errors"
	"fmt"
	"time"
	"unsafe"
)

// ErrTimeout is returned (wrapped) when a transfer times out.
var ErrTimeout = errors.New("usb: timeout")

// ErrNoDevice is returned (wrapped) when the device has gone away.
var ErrNoDevice = errors.New("usb: no device (unplugged?)")

// Error is a libusb error code.
type Error struct {
	Op   string
	Code int
}

func (e *Error) Error() string {
	name := C.GoString(C.libusb_error_name(C.int(e.Code)))
	return fmt.Sprintf("usb: %s: %s (%d)", e.Op, name, e.Code)
}

func (e *Error) Is(target error) bool {
	switch target {
	case ErrTimeout:
		return e.Code == C.LIBUSB_ERROR_TIMEOUT
	case ErrNoDevice:
		return e.Code == C.LIBUSB_ERROR_NO_DEVICE
	}
	return false
}

func check(op string, rc C.int) error {
	if rc < 0 {
		return &Error{Op: op, Code: int(rc)}
	}
	return nil
}

// Endpoint transfer types.
const (
	TransferControl     = 0
	TransferIsochronous = 1
	TransferBulk        = 2
	TransferInterrupt   = 3
)

// Endpoint describes one endpoint of an interface.
type Endpoint struct {
	Address       uint8 // bit 7 set = IN
	Type          int   // TransferBulk, TransferInterrupt, ...
	MaxPacketSize int
}

// IsIn reports whether the endpoint is device-to-host.
func (e Endpoint) IsIn() bool { return e.Address&0x80 != 0 }

// Interface describes one interface (alternate setting 0 unless noted).
type Interface struct {
	Number    int
	Alt       int
	Class     uint8
	SubClass  uint8
	Protocol  uint8
	Endpoints []Endpoint
}

// BulkPair returns the first bulk IN and bulk OUT endpoints, if both exist.
func (i Interface) BulkPair() (in, out Endpoint, ok bool) {
	var haveIn, haveOut bool
	for _, e := range i.Endpoints {
		if e.Type != TransferBulk {
			continue
		}
		if e.IsIn() && !haveIn {
			in, haveIn = e, true
		}
		if !e.IsIn() && !haveOut {
			out, haveOut = e, true
		}
	}
	return in, out, haveIn && haveOut
}

// Device describes one USB device as seen by libusb.
type Device struct {
	Bus          int
	Address      int
	Ports        []int // port path from the root hub
	VID          uint16
	PID          uint16
	Class        uint8
	Speed        int // libusb_speed value
	Manufacturer string
	Product      string
	Serial       string
	Interfaces   []Interface
}

// Key identifies a device for the lifetime of its connection.
func (d Device) Key() string { return fmt.Sprintf("%03d.%03d", d.Bus, d.Address) }

// SpeedName is a human readable USB speed.
func (d Device) SpeedName() string {
	switch d.Speed {
	case C.LIBUSB_SPEED_LOW:
		return "1.5 Mbps"
	case C.LIBUSB_SPEED_FULL:
		return "12 Mbps"
	case C.LIBUSB_SPEED_HIGH:
		return "480 Mbps"
	case C.LIBUSB_SPEED_SUPER:
		return "5 Gbps"
	case C.LIBUSB_SPEED_SUPER_PLUS:
		return "10 Gbps"
	}
	return "unknown"
}

// Context is a libusb context.
type Context struct {
	c *C.libusb_context
}

// NewContext initialises libusb.
func NewContext() (*Context, error) {
	var c *C.libusb_context
	if err := check("init", C.libusb_init(&c)); err != nil {
		return nil, err
	}
	return &Context{c: c}, nil
}

// Close releases the libusb context. Close all handles first.
func (ctx *Context) Close() {
	if ctx.c != nil {
		C.libusb_exit(ctx.c)
		ctx.c = nil
	}
}

// List enumerates all USB devices. If wantStrings returns true for a device,
// List opens it briefly to read the manufacturer / product / serial strings.
func (ctx *Context) List(wantStrings func(vid, pid uint16) bool) ([]Device, error) {
	var list **C.libusb_device
	n := C.libusb_get_device_list(ctx.c, &list)
	if n < 0 {
		return nil, check("get_device_list", C.int(n))
	}
	defer C.libusb_free_device_list(list, 1)

	devs := unsafe.Slice(list, int(n))
	out := make([]Device, 0, len(devs))
	for _, dev := range devs {
		d, err := describe(dev)
		if err != nil {
			continue
		}
		if wantStrings != nil && wantStrings(d.VID, d.PID) {
			readStrings(dev, &d)
		}
		out = append(out, d)
	}
	return out, nil
}

func describe(dev *C.libusb_device) (Device, error) {
	var desc C.struct_libusb_device_descriptor
	if err := check("get_device_descriptor", C.libusb_get_device_descriptor(dev, &desc)); err != nil {
		return Device{}, err
	}
	d := Device{
		Bus:     int(C.libusb_get_bus_number(dev)),
		Address: int(C.libusb_get_device_address(dev)),
		VID:     uint16(desc.idVendor),
		PID:     uint16(desc.idProduct),
		Class:   uint8(desc.bDeviceClass),
		Speed:   int(C.libusb_get_device_speed(dev)),
	}
	var ports [8]C.uint8_t
	if np := C.libusb_get_port_numbers(dev, &ports[0], C.int(len(ports))); np > 0 {
		for i := 0; i < int(np); i++ {
			d.Ports = append(d.Ports, int(ports[i]))
		}
	}

	var cfg *C.struct_libusb_config_descriptor
	if C.libusb_get_active_config_descriptor(dev, &cfg) == 0 && cfg != nil {
		defer C.libusb_free_config_descriptor(cfg)
		for i := 0; i < int(cfg.bNumInterfaces); i++ {
			if C.mm_num_altsetting(cfg, C.int(i)) < 1 {
				continue
			}
			alt := C.mm_altsetting(cfg, C.int(i), 0)
			itf := Interface{
				Number:   int(alt.bInterfaceNumber),
				Alt:      int(alt.bAlternateSetting),
				Class:    uint8(alt.bInterfaceClass),
				SubClass: uint8(alt.bInterfaceSubClass),
				Protocol: uint8(alt.bInterfaceProtocol),
			}
			for e := 0; e < int(alt.bNumEndpoints); e++ {
				ep := C.mm_endpoint(alt, C.int(e))
				itf.Endpoints = append(itf.Endpoints, Endpoint{
					Address:       uint8(ep.bEndpointAddress),
					Type:          int(ep.bmAttributes & 0x3),
					MaxPacketSize: int(ep.wMaxPacketSize & 0x7ff),
				})
			}
			d.Interfaces = append(d.Interfaces, itf)
		}
	}
	return d, nil
}

func readStrings(dev *C.libusb_device, d *Device) {
	var h *C.libusb_device_handle
	if C.libusb_open(dev, &h) != 0 {
		return
	}
	defer C.libusb_close(h)
	var desc C.struct_libusb_device_descriptor
	if C.libusb_get_device_descriptor(dev, &desc) != 0 {
		return
	}
	get := func(idx C.uint8_t) string {
		if idx == 0 {
			return ""
		}
		var buf [256]C.uchar
		n := C.libusb_get_string_descriptor_ascii(h, idx, &buf[0], C.int(len(buf)))
		if n <= 0 {
			return ""
		}
		return C.GoStringN((*C.char)(unsafe.Pointer(&buf[0])), n)
	}
	d.Manufacturer = get(desc.iManufacturer)
	d.Product = get(desc.iProduct)
	d.Serial = get(desc.iSerialNumber)
}

// Handle is an open device.
type Handle struct {
	h *C.libusb_device_handle
}

// Open opens the device at bus/address.
func (ctx *Context) Open(bus, address int) (*Handle, error) {
	var list **C.libusb_device
	n := C.libusb_get_device_list(ctx.c, &list)
	if n < 0 {
		return nil, check("get_device_list", C.int(n))
	}
	defer C.libusb_free_device_list(list, 1)
	for _, dev := range unsafe.Slice(list, int(n)) {
		if int(C.libusb_get_bus_number(dev)) != bus || int(C.libusb_get_device_address(dev)) != address {
			continue
		}
		var h *C.libusb_device_handle
		if err := check("open", C.libusb_open(dev, &h)); err != nil {
			return nil, err
		}
		return &Handle{h: h}, nil
	}
	return nil, fmt.Errorf("usb: device %03d.%03d: %w", bus, address, ErrNoDevice)
}

// Close closes the handle. Release claimed interfaces first.
func (h *Handle) Close() {
	if h.h != nil {
		C.libusb_close(h.h)
		h.h = nil
	}
}

// Claim claims an interface. It fails if the OS has a driver bound to it.
func (h *Handle) Claim(iface int) error {
	return check(fmt.Sprintf("claim_interface %d", iface), C.libusb_claim_interface(h.h, C.int(iface)))
}

// Release releases a claimed interface.
func (h *Handle) Release(iface int) error {
	return check(fmt.Sprintf("release_interface %d", iface), C.libusb_release_interface(h.h, C.int(iface)))
}

func ms(d time.Duration) C.uint {
	if d <= 0 {
		return 0 // libusb: 0 means no timeout
	}
	m := d.Milliseconds()
	if m == 0 {
		m = 1
	}
	return C.uint(m)
}

// Bulk does one bulk transfer. For IN endpoints buf receives data. On timeout
// it returns the bytes already transferred and an error that matches ErrTimeout.
func (h *Handle) Bulk(endpoint uint8, buf []byte, timeout time.Duration) (int, error) {
	if len(buf) == 0 {
		return 0, nil
	}
	var done C.int
	rc := C.libusb_bulk_transfer(h.h, C.uchar(endpoint),
		(*C.uchar)(unsafe.Pointer(&buf[0])), C.int(len(buf)), &done, ms(timeout))
	return int(done), check(fmt.Sprintf("bulk 0x%02x", endpoint), rc)
}

// Control does one control transfer.
func (h *Handle) Control(requestType, request uint8, value, index uint16, data []byte, timeout time.Duration) (int, error) {
	var p *C.uchar
	if len(data) > 0 {
		p = (*C.uchar)(unsafe.Pointer(&data[0]))
	}
	rc := C.libusb_control_transfer(h.h, C.uint8_t(requestType), C.uint8_t(request),
		C.uint16_t(value), C.uint16_t(index), p, C.uint16_t(len(data)), ms(timeout))
	if rc < 0 {
		return 0, check("control", rc)
	}
	return int(rc), nil
}

// Version is the libusb runtime version, e.g. "1.0.30".
func Version() string {
	v := C.libusb_get_version()
	return fmt.Sprintf("%d.%d.%d", v.major, v.minor, v.micro)
}
