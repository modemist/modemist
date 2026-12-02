package sms

import (
	"errors"
	"reflect"
	"testing"
)

func TestConcatenationHeaderRoundTrip(t *testing.T) {
	for _, test := range []struct {
		reference  uint16
		sixteenBit bool
	}{
		{reference: 0x7a},
		{reference: 0x7abc, sixteenBit: true},
	} {
		header, err := concatenationHeader(test.reference, test.sixteenBit, 3, 2)
		if err != nil {
			t.Fatal(err)
		}
		encoded, err := encodeUserDataHeader(header)
		if err != nil {
			t.Fatal(err)
		}
		decoded, consumed, err := parseUserDataHeader(encoded)
		if err != nil {
			t.Fatal(err)
		}
		if consumed != len(encoded) || !reflect.DeepEqual(decoded, header) {
			t.Fatalf("decoded=%#v consumed=%d header=%#v", decoded, consumed, header)
		}
	}
}

func TestUserDataHeaderRejectsMalformedAndDuplicateConcat(t *testing.T) {
	for _, value := range [][]byte{
		nil,
		{0},
		{5, 0, 3, 1},
		{5, 0, 3, 1, 1, 2},
		{4, 8, 2, 1, 2},
		{5, 0, 3, 1, 1, 2, 0},
	} {
		if _, _, err := parseUserDataHeader(value); err == nil {
			t.Fatalf("malformed header accepted: %x", value)
		}
	}
	duplicate := []byte{10, 0, 3, 1, 2, 1, 0, 3, 2, 2, 1}
	if _, _, err := parseUserDataHeader(duplicate); !errors.Is(err, ErrUDHDuplicateConcat) {
		t.Fatalf("duplicate error = %v", err)
	}
	if _, err := concatenationHeader(1, false, 1, 1); !errors.Is(err, ErrUDHInvalidConcatenation) {
		t.Fatalf("invalid concatenation error = %v", err)
	}
	for _, identifier := range []byte{0x24, 0x25} {
		if _, _, err := parseUserDataHeader([]byte{3, identifier, 1, 1}); !errors.Is(err, ErrUDHUnsupportedLanguage) {
			t.Fatalf("language IE 0x%02x error = %v", identifier, err)
		}
		if _, err := encodeUserDataHeader(UserDataHeader{Elements: []InformationElement{{Identifier: identifier, Data: []byte{1}}}}); !errors.Is(err, ErrUDHUnsupportedLanguage) {
			t.Fatalf("encode language IE 0x%02x error = %v", identifier, err)
		}
	}
}
