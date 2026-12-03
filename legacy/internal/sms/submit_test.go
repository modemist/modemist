package sms

import (
	"errors"
	"strings"
	"testing"
)

func TestEncodeKnownSMSSubmitPDU(t *testing.T) {
	parts, err := EncodeSubmit(SubmitOptions{Destination: "+12345678901", Text: "hellohello"})
	if err != nil {
		t.Fatal(err)
	}
	if len(parts) != 1 || parts[0].Hex != "0001000B912143658709F100000AE8329BFD4697D9EC37" || parts[0].TPDULength != 22 {
		t.Fatalf("parts=%#v", parts)
	}
	decoded, err := DecodePDU(parts[0].PDU)
	if err != nil || decoded.Type != MessageSubmit || decoded.Peer.Value != "+12345678901" || decoded.Text != "hellohello" {
		t.Fatalf("decoded=%#v err=%v", decoded, err)
	}
}

func TestSubmitSegmentationBoundaries(t *testing.T) {
	tests := []struct {
		name      string
		text      string
		alphabet  Alphabet
		partCount int
	}{
		{name: "gsm single", text: strings.Repeat("A", 160), alphabet: AlphabetGSM7, partCount: 1},
		{name: "gsm multipart", text: strings.Repeat("A", 161), alphabet: AlphabetGSM7, partCount: 2},
		{name: "gsm extension single", text: strings.Repeat("{", 80), alphabet: AlphabetGSM7, partCount: 1},
		{name: "gsm extension multipart", text: strings.Repeat("{", 81), alphabet: AlphabetGSM7, partCount: 2},
		{name: "ucs2 single", text: strings.Repeat("中", 70), alphabet: AlphabetUCS2, partCount: 1},
		{name: "ucs2 multipart", text: strings.Repeat("中", 71), alphabet: AlphabetUCS2, partCount: 2},
		{name: "surrogate single", text: strings.Repeat("🙂", 35), alphabet: AlphabetUCS2, partCount: 1},
		{name: "surrogate multipart", text: strings.Repeat("🙂", 36), alphabet: AlphabetUCS2, partCount: 2},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			parts, err := EncodeSubmit(SubmitOptions{Destination: "10086", Text: test.text, ConcatReference: 0x7a})
			if err != nil {
				t.Fatal(err)
			}
			if len(parts) != test.partCount {
				t.Fatalf("part count=%d want=%d", len(parts), test.partCount)
			}
			var decodedText strings.Builder
			for index, part := range parts {
				if part.Sequence != index+1 || part.Total != len(parts) || part.Alphabet != test.alphabet {
					t.Fatalf("part[%d]=%#v", index, part)
				}
				decoded, err := DecodePDU(part.PDU)
				if err != nil {
					t.Fatal(err)
				}
				decodedText.WriteString(decoded.Text)
				if len(parts) > 1 && (decoded.Header == nil || decoded.Header.Concatenation == nil ||
					decoded.Header.Concatenation.Reference != 0x7a || decoded.Header.Concatenation.Sequence != index+1) {
					t.Fatalf("part[%d] header=%#v", index, decoded.Header)
				}
			}
			if decodedText.String() != test.text {
				t.Fatal("decoded segments differ from input")
			}
		})
	}
}

func TestSubmitUses16BitReferenceAndStatusRequest(t *testing.T) {
	parts, err := EncodeSubmit(SubmitOptions{
		Destination: "+8613800138000", Text: strings.Repeat("A", 161),
		ConcatReference: 0x7abc, Use16BitReference: true, RequestStatusReport: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(parts) != 2 {
		t.Fatalf("part count=%d", len(parts))
	}
	for _, part := range parts {
		decoded, err := DecodePDU(part.PDU)
		if err != nil {
			t.Fatal(err)
		}
		if !decoded.StatusReportRequest || decoded.Header == nil || decoded.Header.Concatenation == nil ||
			!decoded.Header.Concatenation.SixteenBit || decoded.Header.Concatenation.Reference != 0x7abc {
			t.Fatalf("decoded=%#v", decoded)
		}
	}
}

func TestSubmitRejectsInvalidInputs(t *testing.T) {
	if _, err := EncodeSubmit(SubmitOptions{Destination: "10086"}); !errors.Is(err, ErrSubmitEmptyText) {
		t.Fatalf("empty error=%v", err)
	}
	if _, err := EncodeSubmit(SubmitOptions{Destination: "bad", Text: "x"}); !errors.Is(err, ErrPDUAddress) {
		t.Fatalf("address error=%v", err)
	}
	if _, err := EncodeSubmit(SubmitOptions{Destination: "10086", Text: "中文", ForceAlphabet: AlphabetGSM7}); !errors.Is(err, ErrSubmitInvalidAlphabet) {
		t.Fatalf("alphabet error=%v", err)
	}
}
