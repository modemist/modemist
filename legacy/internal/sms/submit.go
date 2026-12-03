package sms

import (
	"encoding/hex"
	"errors"
	"fmt"
	"strings"
	"unicode/utf8"
)

var (
	ErrSubmitEmptyText       = errors.New("SMS-SUBMIT text is empty")
	ErrSubmitTooManyParts    = errors.New("SMS-SUBMIT requires more than 255 concatenated parts")
	ErrSubmitInvalidAlphabet = errors.New("SMS-SUBMIT forced alphabet is invalid for text")
)

func EncodeSubmit(options SubmitOptions) ([]SubmitPart, error) {
	if options.Text == "" {
		return nil, ErrSubmitEmptyText
	}
	if !utf8.ValidString(options.Text) {
		return nil, ErrPDUInvalidUCS2
	}
	if _, _, err := normalizeNumericAddress(options.Destination); err != nil {
		return nil, fmt.Errorf("SMS-SUBMIT destination: %w", err)
	}
	if options.ServiceCenter != "" {
		if _, _, err := normalizeNumericAddress(options.ServiceCenter); err != nil {
			return nil, fmt.Errorf("SMS-SUBMIT service center: %w", err)
		}
	}
	alphabet := options.ForceAlphabet
	if alphabet == "" {
		if _, err := EncodeGSM7(options.Text); err == nil {
			alphabet = AlphabetGSM7
		} else {
			alphabet = AlphabetUCS2
		}
	}
	if alphabet != AlphabetGSM7 && alphabet != AlphabetUCS2 {
		return nil, ErrSubmitInvalidAlphabet
	}
	if alphabet == AlphabetGSM7 {
		if _, err := EncodeGSM7(options.Text); err != nil {
			return nil, errors.Join(ErrSubmitInvalidAlphabet, err)
		}
	}

	segments, err := splitSubmitText(options.Text, alphabet, options.Use16BitReference)
	if err != nil {
		return nil, err
	}
	if len(segments) > 255 {
		return nil, ErrSubmitTooManyParts
	}
	parts := make([]SubmitPart, 0, len(segments))
	for index, segment := range segments {
		var header *UserDataHeader
		if len(segments) > 1 {
			value, err := concatenationHeader(options.ConcatReference, options.Use16BitReference, len(segments), index+1)
			if err != nil {
				return nil, err
			}
			header = &value
		}
		part, err := encodeSubmitPart(options, segment, alphabet, header, index+1, len(segments))
		if err != nil {
			return nil, fmt.Errorf("encode SMS-SUBMIT part %d: %w", index+1, err)
		}
		parts = append(parts, part)
	}
	return parts, nil
}

func encodeSubmitPart(options SubmitOptions, text string, alphabet Alphabet, header *UserDataHeader, sequence, total int) (SubmitPart, error) {
	smsc, err := encodeServiceCenter(options.ServiceCenter)
	if err != nil {
		return SubmitPart{}, err
	}
	destination, err := encodeTPAddress(options.Destination)
	if err != nil {
		return SubmitPart{}, err
	}
	first := byte(0x01)
	if options.RequestStatusReport {
		first |= 0x20
	}
	if header != nil {
		first |= 0x40
	}
	dcs := byte(0x00)
	if alphabet == AlphabetUCS2 {
		dcs = 0x08
	}
	udl, userData, err := encodeTextUserData(text, alphabet, header)
	if err != nil {
		return SubmitPart{}, err
	}
	if err := validateEncodedUserData(udl, userData, alphabet); err != nil {
		return SubmitPart{}, err
	}
	tpdu := []byte{first, 0x00}
	tpdu = append(tpdu, destination...)
	tpdu = append(tpdu, 0x00, dcs, udl)
	tpdu = append(tpdu, userData...)
	tpduLength := len(tpdu)
	pdu := append(append([]byte(nil), smsc...), tpdu...)
	return SubmitPart{
		Sequence: sequence, Total: total, Alphabet: alphabet, PDU: pdu,
		Hex: strings.ToUpper(hex.EncodeToString(pdu)), TPDULength: tpduLength,
	}, nil
}

func splitSubmitText(text string, alphabet Alphabet, sixteenBitReference bool) ([]string, error) {
	singleLimit := 160
	concatLimit := 153
	measure := func(character rune) (int, error) {
		value, err := EncodeGSM7(string(character))
		return len(value), err
	}
	if alphabet == AlphabetUCS2 {
		singleLimit = 70
		concatLimit = 67
		measure = func(character rune) (int, error) {
			if character > 0xffff {
				return 2, nil
			}
			return 1, nil
		}
	}
	if sixteenBitReference {
		if alphabet == AlphabetGSM7 {
			concatLimit = 152
		} else {
			concatLimit = 66
		}
	}
	totalUnits := 0
	for _, character := range text {
		units, err := measure(character)
		if err != nil {
			return nil, err
		}
		totalUnits += units
	}
	if totalUnits <= singleLimit {
		return []string{text}, nil
	}
	var segments []string
	var builder strings.Builder
	used := 0
	for _, character := range text {
		units, err := measure(character)
		if err != nil {
			return nil, err
		}
		if units > concatLimit {
			return nil, ErrPDUUserDataTooLong
		}
		if used != 0 && used+units > concatLimit {
			segments = append(segments, builder.String())
			builder.Reset()
			used = 0
		}
		builder.WriteRune(character)
		used += units
	}
	if builder.Len() != 0 {
		segments = append(segments, builder.String())
	}
	if len(segments) > 255 {
		return nil, ErrSubmitTooManyParts
	}
	return segments, nil
}
