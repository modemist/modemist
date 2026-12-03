package sms

import (
	"errors"
	"testing"
	"time"
)

func TestDecodeKnownSMSDeliverPDU(t *testing.T) {
	// SMSC absent; +12345678901; GSM7 "hellohello"; 2024-08-26 12:34:56 +08:00.
	message, err := DecodeHexPDU("00040B912143658709F10000428062214365230AE8329BFD4697D9EC37")
	if err != nil {
		t.Fatal(err)
	}
	if message.Type != MessageDeliver || message.Peer.Value != "+12345678901" || message.Text != "hellohello" ||
		message.Alphabet != AlphabetGSM7 || message.ServiceCenterTime == nil ||
		message.ServiceCenterTime.Time.Format(time.RFC3339) != "2024-08-26T12:34:56+08:00" {
		t.Fatalf("message=%#v", message)
	}
}

func TestDecodeKnownStatusReportPDU(t *testing.T) {
	message, err := DecodeHexPDU("00027A0B912143658709F1428062214365234280622153652300")
	if err != nil {
		t.Fatal(err)
	}
	if message.Type != MessageStatusReport || message.MessageReference != 0x7a || message.Peer.Value != "+12345678901" ||
		message.Status == nil || *message.Status != 0 || message.DischargeTime == nil ||
		message.DischargeTime.Time.Format(time.RFC3339) != "2024-08-26T12:35:56+08:00" {
		t.Fatalf("message=%#v", message)
	}
}

func TestPDURejectsMalformedEnvelope(t *testing.T) {
	for _, value := range []string{"", "0", " 00", "GG"} {
		if _, err := DecodeHexPDU(value); err == nil {
			t.Fatalf("malformed hex accepted: %q", value)
		}
	}
	valid := "00040B912143658709F10000428062214365230AE8329BFD4697D9EC37"
	if _, err := DecodeHexPDU(valid + "00"); !errors.Is(err, ErrPDUTrailingData) {
		t.Fatalf("trailing-data error=%v", err)
	}
	if _, err := DecodePDU(make([]byte, 513)); !errors.Is(err, ErrPDUTooLarge) {
		t.Fatalf("oversized error=%v", err)
	}
}
