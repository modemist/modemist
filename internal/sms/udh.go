package sms

import (
	"errors"
	"fmt"
)

var (
	ErrUDHMalformed            = errors.New("SMS user-data header is malformed")
	ErrUDHDuplicateConcat      = errors.New("SMS user-data header contains duplicate concatenation information")
	ErrUDHInvalidConcatenation = errors.New("SMS concatenation information is invalid")
	ErrUDHUnsupportedLanguage  = errors.New("SMS national language shift table is unsupported")
)

func parseUserDataHeader(data []byte) (UserDataHeader, int, error) {
	if len(data) == 0 {
		return UserDataHeader{}, 0, ErrUDHMalformed
	}
	headerBytes := int(data[0]) + 1
	if headerBytes > len(data) || headerBytes == 1 {
		return UserDataHeader{}, 0, ErrUDHMalformed
	}
	result := UserDataHeader{}
	for offset := 1; offset < headerBytes; {
		if headerBytes-offset < 2 {
			return UserDataHeader{}, 0, ErrUDHMalformed
		}
		identifier, length := data[offset], int(data[offset+1])
		offset += 2
		if length > headerBytes-offset {
			return UserDataHeader{}, 0, ErrUDHMalformed
		}
		value := append([]byte(nil), data[offset:offset+length]...)
		offset += length
		result.Elements = append(result.Elements, InformationElement{Identifier: identifier, Data: value})
		var concatenation *Concatenation
		switch identifier {
		case 0x00:
			if length != 3 {
				return UserDataHeader{}, 0, ErrUDHInvalidConcatenation
			}
			concatenation = &Concatenation{Reference: uint16(value[0]), Total: int(value[1]), Sequence: int(value[2])}
		case 0x08:
			if length != 4 {
				return UserDataHeader{}, 0, ErrUDHInvalidConcatenation
			}
			concatenation = &Concatenation{
				Reference: uint16(value[0])<<8 | uint16(value[1]), SixteenBit: true,
				Total: int(value[2]), Sequence: int(value[3]),
			}
		case 0x24, 0x25:
			// Decoding these IEs with the default alphabet would silently
			// corrupt text. Support is deliberately closed until the 23.038
			// national locking/single-shift tables are implemented.
			return UserDataHeader{}, 0, ErrUDHUnsupportedLanguage
		}
		if concatenation != nil {
			if result.Concatenation != nil {
				return UserDataHeader{}, 0, ErrUDHDuplicateConcat
			}
			if concatenation.Total < 2 || concatenation.Total > 255 || concatenation.Sequence < 1 || concatenation.Sequence > concatenation.Total {
				return UserDataHeader{}, 0, ErrUDHInvalidConcatenation
			}
			result.Concatenation = concatenation
		}
	}
	return result, headerBytes, nil
}

func encodeUserDataHeader(header UserDataHeader) ([]byte, error) {
	if len(header.Elements) == 0 {
		return nil, ErrUDHMalformed
	}
	encoded := []byte{0}
	var parsedConcat *Concatenation
	for _, element := range header.Elements {
		if len(element.Data) > 255 {
			return nil, ErrUDHMalformed
		}
		if element.Identifier == 0x24 || element.Identifier == 0x25 {
			return nil, ErrUDHUnsupportedLanguage
		}
		encoded = append(encoded, element.Identifier, byte(len(element.Data)))
		encoded = append(encoded, element.Data...)
		if len(encoded)-1 > 255 {
			return nil, ErrUDHMalformed
		}
		if element.Identifier == 0x00 || element.Identifier == 0x08 {
			if parsedConcat != nil {
				return nil, ErrUDHDuplicateConcat
			}
			parsed, _, err := parseUserDataHeader(append([]byte{byte(2 + len(element.Data))}, append([]byte{element.Identifier, byte(len(element.Data))}, element.Data...)...))
			if err != nil {
				return nil, err
			}
			parsedConcat = parsed.Concatenation
		}
	}
	encoded[0] = byte(len(encoded) - 1)
	if header.Concatenation != nil {
		if parsedConcat == nil || *parsedConcat != *header.Concatenation {
			return nil, fmt.Errorf("%w: structured concatenation differs from its IE", ErrUDHInvalidConcatenation)
		}
	} else if parsedConcat != nil {
		return nil, fmt.Errorf("%w: structured concatenation is missing", ErrUDHInvalidConcatenation)
	}
	return encoded, nil
}

func concatenationHeader(reference uint16, sixteenBit bool, total, sequence int) (UserDataHeader, error) {
	if total < 2 || total > 255 || sequence < 1 || sequence > total {
		return UserDataHeader{}, ErrUDHInvalidConcatenation
	}
	value := Concatenation{Reference: reference, SixteenBit: sixteenBit, Total: total, Sequence: sequence}
	element := InformationElement{Identifier: 0x00, Data: []byte{byte(reference), byte(total), byte(sequence)}}
	if sixteenBit {
		element = InformationElement{Identifier: 0x08, Data: []byte{byte(reference >> 8), byte(reference), byte(total), byte(sequence)}}
	}
	return UserDataHeader{Elements: []InformationElement{element}, Concatenation: &value}, nil
}
