package sms

import (
	"errors"
	"fmt"
	"unicode/utf16"
	"unicode/utf8"
)

var (
	ErrPDUUserDataLength  = errors.New("SMS user-data length is invalid")
	ErrPDUInvalidUCS2     = errors.New("SMS UCS2 user data is invalid")
	ErrPDUUserDataTooLong = errors.New("SMS user data exceeds 140 octets or 160 septets")
)

type decodedUserData struct {
	text   string
	binary []byte
	header *UserDataHeader
}

func decodeUserData(cursor *pduCursor, alphabet Alphabet, udhi bool, length byte) (decodedUserData, error) {
	result := decodedUserData{}
	switch alphabet {
	case AlphabetGSM7:
		septetCount := int(length)
		if septetCount > 160 {
			return result, ErrPDUUserDataLength
		}
		octetCount := (septetCount*7 + 7) / 8
		packed, err := cursor.take(octetCount)
		if err != nil {
			return result, err
		}
		bitOffset, messageSeptets := 0, septetCount
		if udhi {
			header, headerBytes, err := parseUserDataHeader(packed)
			if err != nil {
				return result, err
			}
			headerSeptets := (headerBytes*8 + 6) / 7
			if headerSeptets > septetCount {
				return result, ErrPDUUserDataLength
			}
			bitOffset = headerSeptets * 7
			messageSeptets -= headerSeptets
			// Fill bits are ignored: some networks and modules leave them set.
			result.header = &header
		}
		septets, err := unpackSeptets(packed, messageSeptets, bitOffset)
		if err != nil {
			return result, err
		}
		result.text, err = DecodeGSM7(septets)
		if err != nil {
			return result, err
		}
		return result, nil
	case Alphabet8Bit, AlphabetUCS2:
		octetCount := int(length)
		if octetCount > 140 {
			return result, ErrPDUUserDataLength
		}
		value, err := cursor.take(octetCount)
		if err != nil {
			return result, err
		}
		if udhi {
			header, headerBytes, err := parseUserDataHeader(value)
			if err != nil {
				return result, err
			}
			result.header = &header
			value = value[headerBytes:]
		}
		if alphabet == Alphabet8Bit {
			result.binary = append([]byte(nil), value...)
			return result, nil
		}
		result.text, err = decodeUCS2(value)
		return result, err
	default:
		return result, ErrPDUUnsupportedDCS
	}
}

func encodeTextUserData(text string, alphabet Alphabet, header *UserDataHeader) (byte, []byte, error) {
	var headerBytes []byte
	var err error
	if header != nil {
		headerBytes, err = encodeUserDataHeader(*header)
		if err != nil {
			return 0, nil, err
		}
	}
	switch alphabet {
	case AlphabetGSM7:
		septets, err := EncodeGSM7(text)
		if err != nil {
			return 0, nil, err
		}
		headerSeptets := 0
		bitOffset := 0
		if len(headerBytes) != 0 {
			headerSeptets = (len(headerBytes)*8 + 6) / 7
			bitOffset = headerSeptets * 7
		}
		udl := headerSeptets + len(septets)
		if udl > 160 {
			return 0, nil, ErrPDUUserDataTooLong
		}
		packed, err := packSeptets(septets, bitOffset)
		if err != nil {
			return 0, nil, err
		}
		copy(packed, headerBytes)
		if len(packed) > 140 {
			return 0, nil, ErrPDUUserDataTooLong
		}
		return byte(udl), packed, nil
	case AlphabetUCS2:
		value, err := encodeUCS2(text)
		if err != nil {
			return 0, nil, err
		}
		value = append(append([]byte(nil), headerBytes...), value...)
		if len(value) > 140 {
			return 0, nil, ErrPDUUserDataTooLong
		}
		return byte(len(value)), value, nil
	default:
		return 0, nil, errors.New("outbound text supports only GSM7 or UCS2")
	}
}

func encodeUCS2(text string) ([]byte, error) {
	if !utf8.ValidString(text) {
		return nil, ErrPDUInvalidUCS2
	}
	units := utf16.Encode([]rune(text))
	result := make([]byte, len(units)*2)
	for index, value := range units {
		result[index*2] = byte(value >> 8)
		result[index*2+1] = byte(value)
	}
	return result, nil
}

// decodeUCS2 is lenient on purpose: a trailing odd byte is dropped and lone
// surrogates (an emoji split across concatenated parts) become U+FFFD, so a
// slightly broken message is still shown instead of being lost.
func decodeUCS2(value []byte) (string, error) {
	units := make([]uint16, len(value)/2)
	for index := range units {
		units[index] = uint16(value[index*2])<<8 | uint16(value[index*2+1])
	}
	return string(utf16.Decode(units)), nil
}

func validateEncodedUserData(length byte, value []byte, alphabet Alphabet) error {
	if alphabet == AlphabetGSM7 {
		if int(length) > 160 || len(value) != (int(length)*7+7)/8 {
			return fmt.Errorf("%w: GSM7", ErrPDUUserDataLength)
		}
		return nil
	}
	if int(length) > 140 || len(value) != int(length) {
		return fmt.Errorf("%w: octet alphabet", ErrPDUUserDataLength)
	}
	return nil
}
