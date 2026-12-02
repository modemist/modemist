package sms

import (
	"errors"
	"fmt"
)

var (
	ErrGSM7Unencodable    = errors.New("text contains a rune outside the GSM 7-bit default and extension alphabets")
	ErrGSM7InvalidSeptet  = errors.New("GSM 7-bit data contains an invalid septet")
	ErrGSM7InvalidEscape  = errors.New("GSM 7-bit data contains an invalid extension escape")
	ErrGSM7PackedTooShort = errors.New("packed GSM 7-bit data is shorter than its declared septet count")
)

var gsm7DefaultAlphabet = [128]rune{
	'@', '£', '$', '¥', 'è', 'é', 'ù', 'ì', 'ò', 'Ç', '\n', 'Ø', 'ø', '\r', 'Å', 'å',
	'Δ', '_', 'Φ', 'Γ', 'Λ', 'Ω', 'Π', 'Ψ', 'Σ', 'Θ', 'Ξ', 0, 'Æ', 'æ', 'ß', 'É',
	' ', '!', '"', '#', '¤', '%', '&', '\'', '(', ')', '*', '+', ',', '-', '.', '/',
	'0', '1', '2', '3', '4', '5', '6', '7', '8', '9', ':', ';', '<', '=', '>', '?',
	'¡', 'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O',
	'P', 'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'Ä', 'Ö', 'Ñ', 'Ü', '§',
	'¿', 'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o',
	'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', 'ä', 'ö', 'ñ', 'ü', 'à',
}

var gsm7ExtensionAlphabet = map[byte]rune{
	0x0a: '\f',
	0x14: '^',
	0x28: '{',
	0x29: '}',
	0x2f: '\\',
	0x3c: '[',
	0x3d: '~',
	0x3e: ']',
	0x40: '|',
	0x65: '€',
}

var gsm7DefaultEncoding map[rune]byte
var gsm7ExtensionEncoding map[rune]byte

func init() {
	gsm7DefaultEncoding = make(map[rune]byte, len(gsm7DefaultAlphabet)-1)
	for value, character := range gsm7DefaultAlphabet {
		if value == 0x1b {
			continue
		}
		gsm7DefaultEncoding[character] = byte(value)
	}
	gsm7ExtensionEncoding = make(map[rune]byte, len(gsm7ExtensionAlphabet))
	for value, character := range gsm7ExtensionAlphabet {
		gsm7ExtensionEncoding[character] = value
	}
}

// EncodeGSM7 converts Unicode text into unpacked GSM 7-bit septets. Extension
// table characters consume two septets (ESC plus extension value).
func EncodeGSM7(text string) ([]byte, error) {
	septets := make([]byte, 0, len(text))
	for _, character := range text {
		if value, ok := gsm7DefaultEncoding[character]; ok {
			septets = append(septets, value)
			continue
		}
		if value, ok := gsm7ExtensionEncoding[character]; ok {
			septets = append(septets, 0x1b, value)
			continue
		}
		return nil, fmt.Errorf("%w: U+%04X", ErrGSM7Unencodable, character)
	}
	return septets, nil
}

func DecodeGSM7(septets []byte) (string, error) {
	characters := make([]rune, 0, len(septets))
	for index := 0; index < len(septets); index++ {
		value := septets[index]
		if value > 0x7f {
			return "", fmt.Errorf("%w: 0x%02x", ErrGSM7InvalidSeptet, value)
		}
		if value != 0x1b {
			characters = append(characters, gsm7DefaultAlphabet[value])
			continue
		}
		index++
		if index == len(septets) {
			return "", ErrGSM7InvalidEscape
		}
		character, ok := gsm7ExtensionAlphabet[septets[index]]
		if !ok {
			return "", fmt.Errorf("%w: 0x%02x", ErrGSM7InvalidEscape, septets[index])
		}
		characters = append(characters, character)
	}
	return string(characters), nil
}

// packSeptets writes septets least-significant bit first beginning at the
// supplied bit offset. The returned slice is exactly large enough to contain
// the requested bit range.
func packSeptets(septets []byte, bitOffset int) ([]byte, error) {
	if bitOffset < 0 {
		return nil, errors.New("GSM 7-bit bit offset is negative")
	}
	for _, value := range septets {
		if value > 0x7f {
			return nil, ErrGSM7InvalidSeptet
		}
	}
	totalBits := bitOffset + len(septets)*7
	packed := make([]byte, (totalBits+7)/8)
	for index, value := range septets {
		start := bitOffset + index*7
		for bit := 0; bit < 7; bit++ {
			if value&(1<<bit) != 0 {
				position := start + bit
				packed[position/8] |= 1 << (position % 8)
			}
		}
	}
	return packed, nil
}

func unpackSeptets(packed []byte, count, bitOffset int) ([]byte, error) {
	if count < 0 || bitOffset < 0 {
		return nil, errors.New("GSM 7-bit septet count or bit offset is negative")
	}
	requiredBits := bitOffset + count*7
	if requiredBits > len(packed)*8 {
		return nil, ErrGSM7PackedTooShort
	}
	septets := make([]byte, count)
	for index := 0; index < count; index++ {
		start := bitOffset + index*7
		var value byte
		for bit := 0; bit < 7; bit++ {
			position := start + bit
			if packed[position/8]&(1<<(position%8)) != 0 {
				value |= 1 << bit
			}
		}
		septets[index] = value
	}
	return septets, nil
}
