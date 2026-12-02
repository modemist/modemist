package sms

import (
	"encoding/hex"
	"errors"
	"fmt"
	"strings"
)

var (
	ErrPDUEmpty           = errors.New("SMS PDU is empty")
	ErrPDUTooLarge        = errors.New("SMS PDU exceeds 512 octets")
	ErrPDUUnsupportedType = errors.New("SMS TPDU message type is unsupported")
	ErrPDUTrailingData    = errors.New("SMS PDU contains trailing data")
	ErrPDUValidityPeriod  = errors.New("SMS-SUBMIT validity-period format is invalid")
)

func DecodeHexPDU(value string) (Message, error) {
	if value == "" || len(value)%2 != 0 || strings.TrimSpace(value) != value {
		return Message{}, ErrPDUEmpty
	}
	decoded, err := hex.DecodeString(value)
	if err != nil {
		return Message{}, fmt.Errorf("decode SMS PDU hex: %w", err)
	}
	return DecodePDU(decoded)
}

func DecodePDU(value []byte) (Message, error) {
	if len(value) == 0 {
		return Message{}, ErrPDUEmpty
	}
	if len(value) > 512 {
		return Message{}, ErrPDUTooLarge
	}
	cursor := &pduCursor{data: value}
	serviceCenter, err := decodeServiceCenter(cursor)
	if err != nil {
		return Message{}, fmt.Errorf("decode SMS service center: %w", err)
	}
	first, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	var message Message
	switch first & 0x03 {
	case 0:
		message, err = decodeDeliver(cursor, first)
	case 1:
		message, err = decodeSubmit(cursor, first)
	case 2:
		message, err = decodeStatusReport(cursor, first)
	default:
		err = ErrPDUUnsupportedType
	}
	if err != nil {
		return Message{}, err
	}
	if cursor.remaining() != 0 {
		return Message{}, ErrPDUTrailingData
	}
	message.ServiceCenter = serviceCenter
	return message, nil
}

func decodeDeliver(cursor *pduCursor, first byte) (Message, error) {
	peer, err := decodeTPAddress(cursor)
	if err != nil {
		return Message{}, fmt.Errorf("decode SMS-DELIVER originator: %w", err)
	}
	pid, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	dcs, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	alphabet, err := alphabetFromDCS(dcs)
	if err != nil {
		return Message{}, err
	}
	timestamp, err := decodeTimestamp(cursor)
	if err != nil {
		return Message{}, err
	}
	udl, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	userData, err := decodeUserData(cursor, alphabet, first&0x40 != 0, udl)
	if err != nil {
		return Message{}, err
	}
	return Message{
		Type: MessageDeliver, Peer: peer, ProtocolIdentifier: pid, DataCodingScheme: dcs,
		Alphabet: alphabet, Text: userData.text, Binary: userData.binary, Header: userData.header,
		ServiceCenterTime: &timestamp, MoreMessages: first&0x04 == 0,
	}, nil
}

func decodeSubmit(cursor *pduCursor, first byte) (Message, error) {
	reference, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	peer, err := decodeTPAddress(cursor)
	if err != nil {
		return Message{}, fmt.Errorf("decode SMS-SUBMIT destination: %w", err)
	}
	pid, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	dcs, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	alphabet, err := alphabetFromDCS(dcs)
	if err != nil {
		return Message{}, err
	}
	switch (first >> 3) & 0x03 {
	case 0:
	case 1:
		if _, err := cursor.take(7); err != nil {
			return Message{}, ErrPDUValidityPeriod
		}
	case 2:
		if _, err := cursor.take(1); err != nil {
			return Message{}, ErrPDUValidityPeriod
		}
	case 3:
		if _, err := cursor.take(7); err != nil {
			return Message{}, ErrPDUValidityPeriod
		}
	}
	udl, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	userData, err := decodeUserData(cursor, alphabet, first&0x40 != 0, udl)
	if err != nil {
		return Message{}, err
	}
	return Message{
		Type: MessageSubmit, Peer: peer, ProtocolIdentifier: pid, DataCodingScheme: dcs,
		Alphabet: alphabet, Text: userData.text, Binary: userData.binary, Header: userData.header,
		MessageReference: reference, StatusReportRequest: first&0x20 != 0,
	}, nil
}

func decodeStatusReport(cursor *pduCursor, first byte) (Message, error) {
	reference, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	peer, err := decodeTPAddress(cursor)
	if err != nil {
		return Message{}, fmt.Errorf("decode SMS-STATUS-REPORT recipient: %w", err)
	}
	serviceCenterTime, err := decodeTimestamp(cursor)
	if err != nil {
		return Message{}, err
	}
	dischargeTime, err := decodeTimestamp(cursor)
	if err != nil {
		return Message{}, err
	}
	status, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	message := Message{
		Type: MessageStatusReport, Peer: peer, MessageReference: reference, Status: &status,
		ServiceCenterTime: &serviceCenterTime, DischargeTime: &dischargeTime, MoreMessages: first&0x04 == 0,
		Alphabet: AlphabetGSM7,
	}
	if cursor.remaining() == 0 {
		return message, nil
	}
	parameterIndicator, err := cursor.byte()
	if err != nil {
		return Message{}, err
	}
	if parameterIndicator&0x80 != 0 || parameterIndicator&0x78 != 0 {
		return Message{}, errors.New("SMS-STATUS-REPORT parameter indicator is unsupported")
	}
	if parameterIndicator&0x01 != 0 {
		message.ProtocolIdentifier, err = cursor.byte()
		if err != nil {
			return Message{}, err
		}
	}
	if parameterIndicator&0x02 != 0 {
		message.DataCodingScheme, err = cursor.byte()
		if err != nil {
			return Message{}, err
		}
		message.Alphabet, err = alphabetFromDCS(message.DataCodingScheme)
		if err != nil {
			return Message{}, err
		}
	}
	if parameterIndicator&0x04 != 0 {
		udl, err := cursor.byte()
		if err != nil {
			return Message{}, err
		}
		userData, err := decodeUserData(cursor, message.Alphabet, first&0x40 != 0, udl)
		if err != nil {
			return Message{}, err
		}
		message.Text, message.Binary, message.Header = userData.text, userData.binary, userData.header
	}
	return message, nil
}
