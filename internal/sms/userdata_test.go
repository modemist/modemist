package sms

import (
	"errors"
	"reflect"
	"testing"
)

func TestGSM7UserDataWithConcatenationHeaderRoundTrip(t *testing.T) {
	header, err := concatenationHeader(0x7a, false, 2, 1)
	if err != nil {
		t.Fatal(err)
	}
	udl, encoded, err := encodeTextUserData("header offset {}", AlphabetGSM7, &header)
	if err != nil {
		t.Fatal(err)
	}
	cursor := &pduCursor{data: encoded}
	decoded, err := decodeUserData(cursor, AlphabetGSM7, true, udl)
	if err != nil {
		t.Fatal(err)
	}
	if decoded.text != "header offset {}" || !reflect.DeepEqual(decoded.header, &header) || cursor.remaining() != 0 {
		t.Fatalf("decoded=%#v remaining=%d", decoded, cursor.remaining())
	}
}

func TestUCS2UserDataRoundTrip(t *testing.T) {
	udl, encoded, err := encodeTextUserData("中文🙂", AlphabetUCS2, nil)
	if err != nil {
		t.Fatal(err)
	}
	cursor := &pduCursor{data: encoded}
	decoded, err := decodeUserData(cursor, AlphabetUCS2, false, udl)
	if err != nil || decoded.text != "中文🙂" || cursor.remaining() != 0 {
		t.Fatalf("decoded=%#v remaining=%d err=%v", decoded, cursor.remaining(), err)
	}
}

func TestBinaryUserDataDecode(t *testing.T) {
	value := []byte{0x00, 0xff, 0x7a}
	cursor := &pduCursor{data: value}
	decoded, err := decodeUserData(cursor, Alphabet8Bit, false, byte(len(value)))
	if err != nil || !reflect.DeepEqual(decoded.binary, value) {
		t.Fatalf("decoded=%#v err=%v", decoded, err)
	}
	value[0] = 0xaa
	if decoded.binary[0] != 0x00 {
		t.Fatal("decoded binary aliases source storage")
	}
}

func TestUserDataToleratesPaddingAndInvalidUCS2(t *testing.T) {
	if r, err := decodeUserData(&pduCursor{data: []byte{0xc1}}, AlphabetGSM7, false, 1); err != nil || r.text != "A" { // fill bits set: tolerated
		t.Fatalf("padding error=%v", err)
	}
	if r, err := decodeUserData(&pduCursor{data: []byte{0xd8, 0x00}}, AlphabetUCS2, false, 2); err != nil || r.text != "\uFFFD" { // lone surrogate: replaced
		t.Fatalf("surrogate error=%v", err)
	}
	if _, err := decodeUserData(&pduCursor{data: make([]byte, 141)}, Alphabet8Bit, false, 141); !errors.Is(err, ErrPDUUserDataLength) {
		t.Fatalf("oversized error=%v", err)
	}
}
