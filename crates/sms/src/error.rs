use std::fmt;

/// What went wrong. Match on it the way Go code used `errors.Is` with the
/// package's `Err…` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    PduEmpty,
    PduTooLarge,
    PduUnsupportedType,
    PduTrailingData,
    PduValidityPeriod,
    PduTruncated,
    PduAddress,
    PduTimestamp,
    PduUnsupportedDcs,
    PduCompressedData,
    /// Kept from Go; decoding tolerates set fill bits, so it is not returned.
    PduNonCanonicalPadding,
    /// The PDU text is not hexadecimal.
    PduHex,
    StatusReportParameter,
    PduUserDataLength,
    /// Kept from Go (invalid UTF-8 text); Rust strings cannot be invalid.
    PduInvalidUcs2,
    PduUserDataTooLong,
    Gsm7Unencodable,
    Gsm7InvalidSeptet,
    Gsm7InvalidEscape,
    Gsm7PackedTooShort,
    UdhMalformed,
    UdhDuplicateConcat,
    UdhInvalidConcatenation,
    UdhUnsupportedLanguage,
    SubmitEmptyText,
    SubmitTooManyParts,
    SubmitInvalidAlphabet,
    /// Outbound text was asked for in the 8-bit alphabet.
    OutboundAlphabet,
    ReassemblyNoParts,
    ReassemblyNotConcatenated,
    ReassemblyMismatch,
    ReassemblyDuplicatePart,
    ReassemblyIncomplete,
}

impl ErrorKind {
    /// The bare message (the text of the Go error value).
    pub fn as_str(self) -> &'static str {
        use ErrorKind::*;
        match self {
            PduEmpty => "SMS PDU is empty",
            PduTooLarge => "SMS PDU exceeds 512 octets",
            PduUnsupportedType => "SMS TPDU message type is unsupported",
            PduTrailingData => "SMS PDU contains trailing data",
            PduValidityPeriod => "SMS-SUBMIT validity-period format is invalid",
            PduTruncated => "SMS PDU is truncated",
            PduAddress => "SMS PDU address is invalid",
            PduTimestamp => "SMS PDU timestamp is invalid",
            PduUnsupportedDcs => "SMS PDU data coding scheme is unsupported",
            PduCompressedData => "compressed SMS user data is unsupported",
            PduNonCanonicalPadding => "SMS PDU contains non-zero fill bits",
            PduHex => "encoding/hex: invalid byte",
            StatusReportParameter => "SMS-STATUS-REPORT parameter indicator is unsupported",
            PduUserDataLength => "SMS user-data length is invalid",
            PduInvalidUcs2 => "SMS UCS2 user data is invalid",
            PduUserDataTooLong => "SMS user data exceeds 140 octets or 160 septets",
            Gsm7Unencodable => {
                "text contains a rune outside the GSM 7-bit default and extension alphabets"
            }
            Gsm7InvalidSeptet => "GSM 7-bit data contains an invalid septet",
            Gsm7InvalidEscape => "GSM 7-bit data contains an invalid extension escape",
            Gsm7PackedTooShort => "packed GSM 7-bit data is shorter than its declared septet count",
            UdhMalformed => "SMS user-data header is malformed",
            UdhDuplicateConcat => {
                "SMS user-data header contains duplicate concatenation information"
            }
            UdhInvalidConcatenation => "SMS concatenation information is invalid",
            UdhUnsupportedLanguage => "SMS national language shift table is unsupported",
            SubmitEmptyText => "SMS-SUBMIT text is empty",
            SubmitTooManyParts => "SMS-SUBMIT requires more than 255 concatenated parts",
            SubmitInvalidAlphabet => "SMS-SUBMIT forced alphabet is invalid for text",
            OutboundAlphabet => "outbound text supports only GSM7 or UCS2",
            ReassemblyNoParts => "SMS reassembly has no parts",
            ReassemblyNotConcatenated => "SMS reassembly part has no concatenation header",
            ReassemblyMismatch => "SMS reassembly parts do not belong to one message",
            ReassemblyDuplicatePart => "SMS reassembly contains a duplicate sequence",
            ReassemblyIncomplete => "SMS reassembly is incomplete",
        }
    }
}

/// An SMS error: a [`ErrorKind`] to match on, and the message Go would print
/// (with its context, e.g. "decode SMS service center: SMS PDU is truncated").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    text: Option<String>,
}

impl Error {
    /// What went wrong.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// `kind: detail`, like Go's `fmt.Errorf("%w: …", Err…)`.
    pub(crate) fn detail(kind: ErrorKind, detail: impl fmt::Display) -> Error {
        Error {
            kind,
            text: Some(format!("{}: {detail}", kind.as_str())),
        }
    }

    /// `prefix: self`, like Go's `fmt.Errorf("prefix: %w", err)`.
    pub(crate) fn context(self, prefix: impl fmt::Display) -> Error {
        Error {
            kind: self.kind,
            text: Some(format!("{prefix}: {self}")),
        }
    }

    /// `kind`, then `cause` on the next line, like Go's `errors.Join`.
    pub(crate) fn join(kind: ErrorKind, cause: Error) -> Error {
        Error {
            kind,
            text: Some(format!("{}\n{cause}", kind.as_str())),
        }
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Error {
        Error { kind, text: None }
    }
}

impl PartialEq<ErrorKind> for Error {
    fn eq(&self, kind: &ErrorKind) -> bool {
        self.kind == *kind
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text.as_deref().unwrap_or(self.kind.as_str()))
    }
}

impl std::error::Error for Error {}
