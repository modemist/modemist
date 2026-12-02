// Package sms encodes and decodes SMS PDUs (3GPP TS 23.040): SMS-DELIVER,
// SMS-SUBMIT and SMS-STATUS-REPORT, GSM 7-bit and UCS2 text, user data
// headers and concatenated (long) messages.
//
// Adapted from the same author's SimHolder project; decoding was made more
// lenient here because Modemist talks to many different modules.
package sms

import (
	"errors"
	"fmt"
	"strings"
	"time"
)

var (
	ErrPDUTruncated           = errors.New("SMS PDU is truncated")
	ErrPDUAddress             = errors.New("SMS PDU address is invalid")
	ErrPDUTimestamp           = errors.New("SMS PDU timestamp is invalid")
	ErrPDUUnsupportedDCS      = errors.New("SMS PDU data coding scheme is unsupported")
	ErrPDUCompressedData      = errors.New("compressed SMS user data is unsupported")
	ErrPDUNonCanonicalPadding = errors.New("SMS PDU contains non-zero fill bits")
)

type pduCursor struct {
	data   []byte
	offset int
}

func (cursor *pduCursor) byte() (byte, error) {
	if cursor.offset >= len(cursor.data) {
		return 0, ErrPDUTruncated
	}
	value := cursor.data[cursor.offset]
	cursor.offset++
	return value, nil
}

func (cursor *pduCursor) take(count int) ([]byte, error) {
	if count < 0 || count > len(cursor.data)-cursor.offset {
		return nil, ErrPDUTruncated
	}
	value := cursor.data[cursor.offset : cursor.offset+count]
	cursor.offset += count
	return value, nil
}

func (cursor *pduCursor) remaining() int { return len(cursor.data) - cursor.offset }

func decodeServiceCenter(cursor *pduCursor) (Address, error) {
	length, err := cursor.byte()
	if err != nil {
		return Address{}, err
	}
	if length == 0 {
		return Address{}, nil
	}
	if length < 2 || length > 11 {
		return Address{}, ErrPDUAddress
	}
	value, err := cursor.take(int(length))
	if err != nil {
		return Address{}, err
	}
	toa := value[0]
	if toa&0x80 == 0 || (toa>>4)&0x07 == 5 {
		return Address{}, ErrPDUAddress
	}
	digits, err := decodeSemiOctets(value[1:], -1)
	if err != nil {
		return Address{}, err
	}
	return Address{Value: decorateAddress(digits, toa), TypeOfAddress: toa}, nil
}

func encodeServiceCenter(value string) ([]byte, error) {
	if value == "" {
		return []byte{0}, nil
	}
	toa, digits, err := normalizeNumericAddress(value)
	if err != nil {
		return nil, err
	}
	bcd, err := encodeSemiOctets(digits)
	if err != nil || len(bcd)+1 > 11 {
		return nil, ErrPDUAddress
	}
	result := []byte{byte(len(bcd) + 1), toa}
	return append(result, bcd...), nil
}

func decodeTPAddress(cursor *pduCursor) (Address, error) {
	length, err := cursor.byte()
	if err != nil {
		return Address{}, err
	}
	toa, err := cursor.byte()
	if err != nil {
		return Address{}, err
	}
	if toa&0x80 == 0 {
		return Address{}, ErrPDUAddress
	}
	if (toa>>4)&0x07 == 5 {
		byteCount := (int(length) + 1) / 2
		if byteCount == 0 || byteCount > 10 {
			return Address{}, ErrPDUAddress
		}
		packed, err := cursor.take(byteCount)
		if err != nil {
			return Address{}, err
		}
		septetCount := int(length) * 4 / 7
		septets, err := unpackSeptets(packed, septetCount, 0)
		if err != nil {
			return Address{}, fmt.Errorf("decode alphanumeric address: %w", err)
		}
		text, err := DecodeGSM7(septets)
		if err != nil || text == "" {
			return Address{}, fmt.Errorf("%w: alphanumeric value", ErrPDUAddress)
		}
		for _, character := range text {
			if character < 0x20 || character == 0x7f {
				return Address{}, fmt.Errorf("%w: alphanumeric control character", ErrPDUAddress)
			}
		}
		return Address{Value: text, TypeOfAddress: toa, Alphanumeric: true}, nil
	}
	if length == 0 || length > 20 {
		return Address{}, ErrPDUAddress
	}
	packed, err := cursor.take((int(length) + 1) / 2)
	if err != nil {
		return Address{}, err
	}
	digits, err := decodeSemiOctets(packed, int(length))
	if err != nil {
		return Address{}, err
	}
	return Address{Value: decorateAddress(digits, toa), TypeOfAddress: toa}, nil
}

func encodeTPAddress(value string) ([]byte, error) {
	toa, digits, err := normalizeNumericAddress(value)
	if err != nil {
		return nil, err
	}
	if len(digits) > 20 {
		return nil, ErrPDUAddress
	}
	bcd, err := encodeSemiOctets(digits)
	if err != nil {
		return nil, err
	}
	result := []byte{byte(len(digits)), toa}
	return append(result, bcd...), nil
}

func normalizeNumericAddress(value string) (byte, string, error) {
	if value == "" || strings.ContainsAny(value, "\x00\r\n") {
		return 0, "", ErrPDUAddress
	}
	toa := byte(0x81)
	digits := value
	if strings.HasPrefix(digits, "+") {
		toa = 0x91
		digits = digits[1:]
	}
	if digits == "" || len(digits) > 20 {
		return 0, "", ErrPDUAddress
	}
	for _, value := range []byte(digits) {
		if value < '0' || value > '9' {
			return 0, "", ErrPDUAddress
		}
	}
	return toa, digits, nil
}

func decorateAddress(value string, toa byte) string {
	if value != "" && (toa>>4)&0x07 == 1 {
		return "+" + value
	}
	return value
}

func encodeSemiOctets(value string) ([]byte, error) {
	if value == "" {
		return nil, ErrPDUAddress
	}
	result := make([]byte, (len(value)+1)/2)
	for index := range result {
		low, ok := addressNibble(value[index*2])
		if !ok {
			return nil, ErrPDUAddress
		}
		high := byte(0x0f)
		if index*2+1 < len(value) {
			high, ok = addressNibble(value[index*2+1])
			if !ok {
				return nil, ErrPDUAddress
			}
		}
		result[index] = low | high<<4
	}
	return result, nil
}

func decodeSemiOctets(value []byte, digitCount int) (string, error) {
	if len(value) == 0 || digitCount > len(value)*2 || digitCount == 0 {
		return "", ErrPDUAddress
	}
	maximum := len(value) * 2
	if digitCount < 0 {
		digitCount = maximum
		if value[len(value)-1]>>4 == 0x0f {
			digitCount--
		}
	}
	result := make([]byte, 0, digitCount)
	for index, octet := range value {
		for position, nibble := range []byte{octet & 0x0f, octet >> 4} {
			absolute := index*2 + position
			if absolute == digitCount {
				if position != 1 || nibble != 0x0f || digitCount%2 == 0 {
					return "", ErrPDUAddress
				}
				continue
			}
			if absolute > digitCount {
				return "", ErrPDUAddress
			}
			character, ok := nibbleAddress(nibble)
			if !ok {
				return "", ErrPDUAddress
			}
			result = append(result, character)
		}
	}
	if len(result) != digitCount {
		return "", ErrPDUAddress
	}
	return string(result), nil
}

func addressNibble(value byte) (byte, bool) {
	switch {
	case value >= '0' && value <= '9':
		return value - '0', true
	case value == '*':
		return 0x0a, true
	case value == '#':
		return 0x0b, true
	case value >= 'a' && value <= 'c':
		return value - 'a' + 0x0c, true
	default:
		return 0, false
	}
}

func nibbleAddress(value byte) (byte, bool) {
	switch {
	case value <= 9:
		return '0' + value, true
	case value == 0x0a:
		return '*', true
	case value == 0x0b:
		return '#', true
	case value >= 0x0c && value <= 0x0e:
		return 'a' + value - 0x0c, true
	default:
		return 0, false
	}
}

func decodeTimestamp(cursor *pduCursor) (Timestamp, error) {
	value, err := cursor.take(7)
	if err != nil {
		return Timestamp{}, err
	}
	parts := make([]int, 6)
	for index := range parts {
		parts[index], err = swappedDecimal(value[index])
		if err != nil {
			return Timestamp{}, ErrPDUTimestamp
		}
	}
	timezone := value[6]
	negative := timezone&0x08 != 0
	timezone &^= 0x08
	quarters, err := swappedDecimal(timezone)
	if err != nil || quarters > 96 {
		return Timestamp{}, ErrPDUTimestamp
	}
	offset := quarters * 15
	if negative {
		offset = -offset
	}
	year := 2000 + parts[0]
	if parts[0] >= 70 {
		year = 1900 + parts[0]
	}
	location := time.FixedZone("SMS", offset*60)
	parsed := time.Date(year, time.Month(parts[1]), parts[2], parts[3], parts[4], parts[5], 0, location)
	if parsed.Year() != year || int(parsed.Month()) != parts[1] || parsed.Day() != parts[2] ||
		parsed.Hour() != parts[3] || parsed.Minute() != parts[4] || parsed.Second() != parts[5] {
		return Timestamp{}, ErrPDUTimestamp
	}
	return Timestamp{Time: parsed, OffsetMinutes: offset}, nil
}

func swappedDecimal(value byte) (int, error) {
	low, high := int(value&0x0f), int(value>>4)
	if low > 9 || high > 9 {
		return 0, ErrPDUTimestamp
	}
	return low*10 + high, nil
}

func alphabetFromDCS(value byte) (Alphabet, error) {
	switch value & 0xf0 {
	case 0xc0, 0xd0:
		return AlphabetGSM7, nil
	case 0xe0:
		return AlphabetUCS2, nil
	case 0xf0:
		if value&0x04 != 0 {
			return Alphabet8Bit, nil
		}
		return AlphabetGSM7, nil
	}
	if value&0xc0 != 0 {
		return "", ErrPDUUnsupportedDCS
	}
	if value&0x20 != 0 {
		return "", ErrPDUCompressedData
	}
	switch (value >> 2) & 0x03 {
	case 0:
		return AlphabetGSM7, nil
	case 1:
		return Alphabet8Bit, nil
	case 2:
		return AlphabetUCS2, nil
	default:
		return "", ErrPDUUnsupportedDCS
	}
}
