package sms

import "time"

type MessageType string

const (
	MessageDeliver      MessageType = "deliver"
	MessageSubmit       MessageType = "submit"
	MessageStatusReport MessageType = "status_report"
)

type Alphabet string

const (
	AlphabetGSM7 Alphabet = "gsm7"
	Alphabet8Bit Alphabet = "8bit"
	AlphabetUCS2 Alphabet = "ucs2"
)

type Address struct {
	Value         string `json:"value"`
	TypeOfAddress byte   `json:"type_of_address"`
	Alphanumeric  bool   `json:"alphanumeric"`
}

type Timestamp struct {
	Time          time.Time `json:"time"`
	OffsetMinutes int       `json:"offset_minutes"`
}

type InformationElement struct {
	Identifier byte   `json:"identifier"`
	Data       []byte `json:"data"`
}

type Concatenation struct {
	Reference  uint16 `json:"reference"`
	SixteenBit bool   `json:"sixteen_bit"`
	Total      int    `json:"total"`
	Sequence   int    `json:"sequence"`
}

type UserDataHeader struct {
	Elements      []InformationElement `json:"elements"`
	Concatenation *Concatenation       `json:"concatenation,omitempty"`
}

type Message struct {
	Type                MessageType     `json:"type"`
	ServiceCenter       Address         `json:"service_center"`
	Peer                Address         `json:"peer"`
	ProtocolIdentifier  byte            `json:"protocol_identifier"`
	DataCodingScheme    byte            `json:"data_coding_scheme"`
	Alphabet            Alphabet        `json:"alphabet"`
	Text                string          `json:"text,omitempty"`
	Binary              []byte          `json:"binary,omitempty"`
	Header              *UserDataHeader `json:"header,omitempty"`
	ServiceCenterTime   *Timestamp      `json:"service_center_time,omitempty"`
	DischargeTime       *Timestamp      `json:"discharge_time,omitempty"`
	MessageReference    byte            `json:"message_reference"`
	Status              *byte           `json:"status,omitempty"`
	StatusReportRequest bool            `json:"status_report_request"`
	MoreMessages        bool            `json:"more_messages"`
}

type SubmitOptions struct {
	ServiceCenter       string
	Destination         string
	Text                string
	ForceAlphabet       Alphabet
	RequestStatusReport bool
	ConcatReference     uint16
	Use16BitReference   bool
}

type SubmitPart struct {
	Sequence   int      `json:"sequence"`
	Total      int      `json:"total"`
	Alphabet   Alphabet `json:"alphabet"`
	PDU        []byte   `json:"pdu"`
	Hex        string   `json:"hex"`
	TPDULength int      `json:"tpdu_length"`
}

type ReassembledMessage struct {
	Message       Message `json:"message"`
	Reference     uint16  `json:"reference"`
	SixteenBit    bool    `json:"sixteen_bit"`
	OriginalParts int     `json:"original_parts"`
}
