package sms

import (
	"encoding/hex"
	"errors"
	"reflect"
	"testing"
)

func TestGSM7KnownPackingVector(t *testing.T) {
	septets, err := EncodeGSM7("hellohello")
	if err != nil {
		t.Fatal(err)
	}
	packed, err := packSeptets(septets, 0)
	if err != nil {
		t.Fatal(err)
	}
	if got := hex.EncodeToString(packed); got != "e8329bfd4697d9ec37" {
		t.Fatalf("packed = %s", got)
	}
	unpacked, err := unpackSeptets(packed, len(septets), 0)
	if err != nil {
		t.Fatal(err)
	}
	decoded, err := DecodeGSM7(unpacked)
	if err != nil || decoded != "hellohello" {
		t.Fatalf("decoded=%q err=%v", decoded, err)
	}
}

func TestGSM7DefaultAndExtensionRoundTrip(t *testing.T) {
	text := "@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞÆæßÉ {}[]^~\\|€"
	septets, err := EncodeGSM7(text)
	if err != nil {
		t.Fatal(err)
	}
	decoded, err := DecodeGSM7(septets)
	if err != nil || decoded != text {
		t.Fatalf("decoded=%q err=%v", decoded, err)
	}
	if _, err := EncodeGSM7("中文"); !errors.Is(err, ErrGSM7Unencodable) {
		t.Fatalf("unencodable error = %v", err)
	}
	if _, err := DecodeGSM7([]byte{0x1b}); !errors.Is(err, ErrGSM7InvalidEscape) {
		t.Fatalf("dangling escape error = %v", err)
	}
}

func TestGSM7PackingAtHeaderOffset(t *testing.T) {
	septets, err := EncodeGSM7("offset test")
	if err != nil {
		t.Fatal(err)
	}
	const bitOffset = 49
	packed, err := packSeptets(septets, bitOffset)
	if err != nil {
		t.Fatal(err)
	}
	for index := 0; index < bitOffset/8; index++ {
		packed[index] = byte(index + 1)
	}
	unpacked, err := unpackSeptets(packed, len(septets), bitOffset)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(unpacked, septets) {
		t.Fatalf("unpacked=%x want=%x", unpacked, septets)
	}
	if _, err := unpackSeptets(packed[:len(packed)-1], len(septets), bitOffset); !errors.Is(err, ErrGSM7PackedTooShort) {
		t.Fatalf("short packed error = %v", err)
	}
}
