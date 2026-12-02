package sms

import (
	"errors"
	"testing"
	"time"
)

func TestNumericAddressRoundTrip(t *testing.T) {
	for _, value := range []string{"+12345678901", "1234567890"} {
		encoded, err := encodeTPAddress(value)
		if err != nil {
			t.Fatal(err)
		}
		cursor := &pduCursor{data: encoded}
		decoded, err := decodeTPAddress(cursor)
		if err != nil {
			t.Fatal(err)
		}
		if decoded.Value != value || cursor.remaining() != 0 {
			t.Fatalf("decoded=%#v remaining=%d", decoded, cursor.remaining())
		}
	}
}

func TestAlphanumericAddressDecode(t *testing.T) {
	septets, err := EncodeGSM7("INFO")
	if err != nil {
		t.Fatal(err)
	}
	packed, err := packSeptets(septets, 0)
	if err != nil {
		t.Fatal(err)
	}
	// Four septets occupy seven useful semi-octets in TP address length.
	cursor := &pduCursor{data: append([]byte{7, 0xd0}, packed...)}
	decoded, err := decodeTPAddress(cursor)
	if err != nil {
		t.Fatal(err)
	}
	if decoded.Value != "INFO" || !decoded.Alphanumeric || decoded.TypeOfAddress != 0xd0 || cursor.remaining() != 0 {
		t.Fatalf("decoded=%#v remaining=%d", decoded, cursor.remaining())
	}
}

func TestAlphanumericAddressRejectsControlCharacters(t *testing.T) {
	septets, err := EncodeGSM7("A\nB")
	if err != nil {
		t.Fatal(err)
	}
	packed, err := packSeptets(septets, 0)
	if err != nil {
		t.Fatal(err)
	}
	cursor := &pduCursor{data: append([]byte{6, 0xd0}, packed...)}
	if _, err := decodeTPAddress(cursor); !errors.Is(err, ErrPDUAddress) {
		t.Fatalf("control-character address error=%v", err)
	}
}

func TestTimestampDecode(t *testing.T) {
	// 2024-08-26 12:34:56, GMT+08:00. Decimal digits are semi-octet swapped.
	cursor := &pduCursor{data: []byte{0x42, 0x80, 0x62, 0x21, 0x43, 0x65, 0x23}}
	decoded, err := decodeTimestamp(cursor)
	if err != nil {
		t.Fatal(err)
	}
	if decoded.OffsetMinutes != 480 || decoded.Time.Format(time.RFC3339) != "2024-08-26T12:34:56+08:00" {
		t.Fatalf("timestamp=%#v", decoded)
	}

	negative := &pduCursor{data: []byte{0x42, 0x80, 0x62, 0x21, 0x43, 0x65, 0x2b}}
	decoded, err = decodeTimestamp(negative)
	if err != nil || decoded.OffsetMinutes != -480 {
		t.Fatalf("negative timestamp=%#v err=%v", decoded, err)
	}
	invalid := &pduCursor{data: []byte{0x42, 0x31, 0x62, 0x21, 0x43, 0x65, 0x23}}
	if _, err := decodeTimestamp(invalid); !errors.Is(err, ErrPDUTimestamp) {
		t.Fatalf("invalid timestamp error=%v", err)
	}
}

func TestDataCodingSchemeClassification(t *testing.T) {
	tests := []struct {
		dcs      byte
		alphabet Alphabet
	}{
		{0x00, AlphabetGSM7}, {0x04, Alphabet8Bit}, {0x08, AlphabetUCS2},
		{0xc8, AlphabetGSM7}, {0xd0, AlphabetGSM7}, {0xe8, AlphabetUCS2},
		{0xf0, AlphabetGSM7}, {0xf4, Alphabet8Bit},
	}
	for _, test := range tests {
		got, err := alphabetFromDCS(test.dcs)
		if err != nil || got != test.alphabet {
			t.Fatalf("DCS 0x%02x alphabet=%q err=%v", test.dcs, got, err)
		}
	}
	if _, err := alphabetFromDCS(0x20); !errors.Is(err, ErrPDUCompressedData) {
		t.Fatalf("compressed DCS error=%v", err)
	}
	if _, err := alphabetFromDCS(0x40); !errors.Is(err, ErrPDUUnsupportedDCS) {
		t.Fatalf("reserved DCS error=%v", err)
	}
}
