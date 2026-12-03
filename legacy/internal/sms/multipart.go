package sms

import (
	"bytes"
	"errors"
	"fmt"
)

var (
	ErrReassemblyNoParts         = errors.New("SMS reassembly has no parts")
	ErrReassemblyNotConcatenated = errors.New("SMS reassembly part has no concatenation header")
	ErrReassemblyMismatch        = errors.New("SMS reassembly parts do not belong to one message")
	ErrReassemblyDuplicatePart   = errors.New("SMS reassembly contains a duplicate sequence")
	ErrReassemblyIncomplete      = errors.New("SMS reassembly is incomplete")
)

// Reassemble validates and joins one complete concatenated SMS. It accepts
// decoded SMS-DELIVER or SMS-SUBMIT messages in any order, but never guesses
// across missing, duplicate, or inconsistent parts.
func Reassemble(parts []Message) (ReassembledMessage, error) {
	if len(parts) == 0 {
		return ReassembledMessage{}, ErrReassemblyNoParts
	}
	firstConcat, firstElements, err := reassemblyHeader(parts[0])
	if err != nil {
		return ReassembledMessage{}, fmt.Errorf("part 1: %w", err)
	}
	if firstConcat.Total != len(parts) {
		return ReassembledMessage{}, ErrReassemblyIncomplete
	}
	ordered := make([]*Message, firstConcat.Total)
	for index := range parts {
		part := &parts[index]
		concat, elements, err := reassemblyHeader(*part)
		if err != nil {
			return ReassembledMessage{}, fmt.Errorf("part %d: %w", index+1, err)
		}
		if !sameConcatenation(firstConcat, concat) || !sameReassemblyEnvelope(parts[0], *part) ||
			!sameInformationElements(firstElements, elements) {
			return ReassembledMessage{}, fmt.Errorf("part %d: %w", index+1, ErrReassemblyMismatch)
		}
		if ordered[concat.Sequence-1] != nil {
			return ReassembledMessage{}, fmt.Errorf("sequence %d: %w", concat.Sequence, ErrReassemblyDuplicatePart)
		}
		ordered[concat.Sequence-1] = part
	}
	for sequence, part := range ordered {
		if part == nil {
			return ReassembledMessage{}, fmt.Errorf("sequence %d: %w", sequence+1, ErrReassemblyIncomplete)
		}
	}

	message := cloneMessage(*ordered[0])
	message.Header = headerWithoutConcatenation(firstElements)
	message.Text = ""
	message.Binary = nil
	for _, part := range ordered {
		if message.Alphabet == Alphabet8Bit {
			if part.Text != "" {
				return ReassembledMessage{}, ErrReassemblyMismatch
			}
			message.Binary = append(message.Binary, part.Binary...)
			continue
		}
		if len(part.Binary) != 0 {
			return ReassembledMessage{}, ErrReassemblyMismatch
		}
		message.Text += part.Text
	}
	return ReassembledMessage{
		Message: message, Reference: firstConcat.Reference,
		SixteenBit: firstConcat.SixteenBit, OriginalParts: len(parts),
	}, nil
}

func reassemblyHeader(message Message) (Concatenation, []InformationElement, error) {
	if message.Type != MessageDeliver && message.Type != MessageSubmit {
		return Concatenation{}, nil, ErrReassemblyMismatch
	}
	if message.Header == nil || message.Header.Concatenation == nil {
		return Concatenation{}, nil, ErrReassemblyNotConcatenated
	}
	// Re-encoding applies the same duplicate, length, and structured-vs-IE
	// consistency checks as the wire decoder.
	if _, err := encodeUserDataHeader(*message.Header); err != nil {
		return Concatenation{}, nil, errors.Join(ErrReassemblyMismatch, err)
	}
	elements := make([]InformationElement, 0, len(message.Header.Elements)-1)
	for _, element := range message.Header.Elements {
		if element.Identifier == 0x00 || element.Identifier == 0x08 {
			continue
		}
		elements = append(elements, InformationElement{
			Identifier: element.Identifier,
			Data:       append([]byte(nil), element.Data...),
		})
	}
	return *message.Header.Concatenation, elements, nil
}

func sameConcatenation(left, right Concatenation) bool {
	return left.Reference == right.Reference && left.SixteenBit == right.SixteenBit && left.Total == right.Total
}

func sameReassemblyEnvelope(left, right Message) bool {
	if left.Type != right.Type || left.Peer != right.Peer || left.ProtocolIdentifier != right.ProtocolIdentifier ||
		left.DataCodingScheme != right.DataCodingScheme || left.Alphabet != right.Alphabet {
		return false
	}
	if left.Type == MessageSubmit && (left.MessageReference != right.MessageReference ||
		left.StatusReportRequest != right.StatusReportRequest) {
		return false
	}
	return true
}

func sameInformationElements(left, right []InformationElement) bool {
	if len(left) != len(right) {
		return false
	}
	for index := range left {
		if left[index].Identifier != right[index].Identifier || !bytes.Equal(left[index].Data, right[index].Data) {
			return false
		}
	}
	return true
}

func headerWithoutConcatenation(elements []InformationElement) *UserDataHeader {
	if len(elements) == 0 {
		return nil
	}
	return &UserDataHeader{Elements: elements}
}

func cloneMessage(message Message) Message {
	message.Binary = append([]byte(nil), message.Binary...)
	if message.Header != nil {
		header := &UserDataHeader{Elements: make([]InformationElement, len(message.Header.Elements))}
		for index, element := range message.Header.Elements {
			header.Elements[index] = InformationElement{Identifier: element.Identifier, Data: append([]byte(nil), element.Data...)}
		}
		if message.Header.Concatenation != nil {
			concat := *message.Header.Concatenation
			header.Concatenation = &concat
		}
		message.Header = header
	}
	if message.ServiceCenterTime != nil {
		value := *message.ServiceCenterTime
		message.ServiceCenterTime = &value
	}
	if message.DischargeTime != nil {
		value := *message.DischargeTime
		message.DischargeTime = &value
	}
	if message.Status != nil {
		value := *message.Status
		message.Status = &value
	}
	return message
}
