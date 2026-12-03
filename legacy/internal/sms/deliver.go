package sms

import (
	"encoding/hex"
	"strings"
	"time"
)

// DeliverOptions describes an incoming message to build as SMS-DELIVER PDUs.
// Real modules never need this; it lets tests and the fake modem produce
// incoming messages, including long and Chinese ones.
type DeliverOptions struct {
	ServiceCenter   string
	Sender          string // numeric, e.g. "10086" or "+8613800138000"
	Text            string
	Time            time.Time
	ConcatReference uint16
}

// EncodeDeliver returns the hex PDUs (with service-center prefix) of the
// message, one per part.
func EncodeDeliver(o DeliverOptions) ([]string, error) {
	if o.Text == "" {
		return nil, ErrSubmitEmptyText
	}
	alphabet := AlphabetGSM7
	if _, err := EncodeGSM7(o.Text); err != nil {
		alphabet = AlphabetUCS2
	}
	segments, err := splitSubmitText(o.Text, alphabet, false)
	if err != nil {
		return nil, err
	}
	smsc, err := encodeServiceCenter(o.ServiceCenter)
	if err != nil {
		return nil, err
	}
	oa, err := encodeTPAddress(o.Sender)
	if err != nil {
		return nil, err
	}
	dcs := byte(0x00)
	if alphabet == AlphabetUCS2 {
		dcs = 0x08
	}
	var out []string
	for i, seg := range segments {
		var header *UserDataHeader
		first := byte(0x04) // SMS-DELIVER, no more messages waiting
		if len(segments) > 1 {
			h, err := concatenationHeader(o.ConcatReference, false, len(segments), i+1)
			if err != nil {
				return nil, err
			}
			header = &h
			first |= 0x40
		}
		udl, ud, err := encodeTextUserData(seg, alphabet, header)
		if err != nil {
			return nil, err
		}
		pdu := append([]byte(nil), smsc...)
		pdu = append(pdu, first)
		pdu = append(pdu, oa...)
		pdu = append(pdu, 0x00, dcs)
		pdu = append(pdu, encodeTimestamp(o.Time)...)
		pdu = append(pdu, udl)
		pdu = append(pdu, ud...)
		out = append(out, strings.ToUpper(hex.EncodeToString(pdu)))
	}
	return out, nil
}

// encodeTimestamp is the inverse of decodeTimestamp (swapped BCD, time zone
// in quarter hours with the sign in bit 3).
func encodeTimestamp(t time.Time) []byte {
	sw := func(n int) byte { return byte((n%10)<<4 | (n/10)%10) }
	_, off := t.Zone()
	quarters := off / 60 / 15
	neg := quarters < 0
	if neg {
		quarters = -quarters
	}
	b := []byte{sw(t.Year() % 100), sw(int(t.Month())), sw(t.Day()), sw(t.Hour()), sw(t.Minute()), sw(t.Second()), sw(quarters)}
	if neg {
		b[6] |= 0x08
	}
	return b
}
