package sms

import (
	"errors"
	"strings"
	"testing"
)

func TestReassembleSubmitPartsInAnyOrder(t *testing.T) {
	text := strings.Repeat("part{}", 40)
	encoded, err := EncodeSubmit(SubmitOptions{Destination: "+12345678901", Text: text, ConcatReference: 0x42})
	if err != nil {
		t.Fatal(err)
	}
	if len(encoded) < 2 {
		t.Fatalf("part count=%d", len(encoded))
	}
	messages := make([]Message, len(encoded))
	for index, part := range encoded {
		messages[index], err = DecodePDU(part.PDU)
		if err != nil {
			t.Fatal(err)
		}
	}
	for left, right := 0, len(messages)-1; left < right; left, right = left+1, right-1 {
		messages[left], messages[right] = messages[right], messages[left]
	}
	reassembled, err := Reassemble(messages)
	if err != nil {
		t.Fatal(err)
	}
	if reassembled.Message.Text != text || reassembled.Reference != 0x42 || reassembled.SixteenBit ||
		reassembled.OriginalParts != len(messages) || reassembled.Message.Header != nil {
		t.Fatalf("reassembled=%#v", reassembled)
	}
}

func TestReassembleBinaryParts(t *testing.T) {
	header1, err := concatenationHeader(0x1234, true, 2, 1)
	if err != nil {
		t.Fatal(err)
	}
	header2, err := concatenationHeader(0x1234, true, 2, 2)
	if err != nil {
		t.Fatal(err)
	}
	parts := []Message{
		{Type: MessageDeliver, Peer: Address{Value: "10086", TypeOfAddress: 0x81}, Alphabet: Alphabet8Bit, DataCodingScheme: 0x04, Binary: []byte{1, 2}, Header: &header1},
		{Type: MessageDeliver, Peer: Address{Value: "10086", TypeOfAddress: 0x81}, Alphabet: Alphabet8Bit, DataCodingScheme: 0x04, Binary: []byte{3, 4}, Header: &header2},
	}
	got, err := Reassemble(parts)
	if err != nil {
		t.Fatal(err)
	}
	if string(got.Message.Binary) != string([]byte{1, 2, 3, 4}) || got.Reference != 0x1234 || !got.SixteenBit {
		t.Fatalf("reassembled=%#v", got)
	}
}

func TestReassembleRejectsIncompleteDuplicateAndMismatch(t *testing.T) {
	encoded, err := EncodeSubmit(SubmitOptions{Destination: "10086", Text: strings.Repeat("A", 161), ConcatReference: 7})
	if err != nil {
		t.Fatal(err)
	}
	first, err := DecodePDU(encoded[0].PDU)
	if err != nil {
		t.Fatal(err)
	}
	second, err := DecodePDU(encoded[1].PDU)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := Reassemble([]Message{first}); !errors.Is(err, ErrReassemblyIncomplete) {
		t.Fatalf("incomplete error=%v", err)
	}
	if _, err := Reassemble([]Message{first, first}); !errors.Is(err, ErrReassemblyDuplicatePart) {
		t.Fatalf("duplicate error=%v", err)
	}
	second.Peer.Value = "10010"
	if _, err := Reassemble([]Message{first, second}); !errors.Is(err, ErrReassemblyMismatch) {
		t.Fatalf("mismatch error=%v", err)
	}
	if _, err := Reassemble(nil); !errors.Is(err, ErrReassemblyNoParts) {
		t.Fatalf("empty error=%v", err)
	}
	if _, err := Reassemble([]Message{{Type: MessageDeliver}}); !errors.Is(err, ErrReassemblyNotConcatenated) {
		t.Fatalf("non-concat error=%v", err)
	}
}
