// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Xenora wire values for future local COM remoting.
//!
//! This is deliberately not Microsoft NDR and does not represent COM object
//! references, interface pointers, OBJREFs or ORPC state. It is a small typed
//! value codec for scalar and structured method arguments carried by Xenora's
//! local transport. Host pointers have no representation in these types.
//!
//! Parameter-set format version 1:
//!
//! - bytes 0-3: `XWIR`
//! - bytes 4-5: little-endian version 1
//! - byte 6: zero flags
//! - byte 7: zero reserved byte
//! - bytes 8-9: little-endian parameter count
//! - bytes 10-11: zero reserved bytes
//! - then, for each parameter, a direction byte, type byte, two zero reserved
//!   bytes, a little-endian payload byte length, and the payload
//!
//! Integers and HRESULT bit patterns are little-endian. GUIDs are the 16 raw
//! Windows in-memory bytes. Strings are UTF-16LE without a mandatory terminal
//! NUL. Structured data is represented as an ordered parameter sequence; each
//! future interface contract must define the meaning and order of its fields.

use std::fmt;

/// Maximum encoded parameter-set size accepted by this codec.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// Maximum number of directional parameters in one structured call record.
pub const MAX_PARAMETERS: usize = 64;
/// Maximum byte length of one array payload.
pub const MAX_ARRAY_BYTES: usize = 64 * 1024;
/// Maximum byte length of one UTF-16LE string payload.
pub const MAX_STRING_BYTES: usize = 64 * 1024;

const MAGIC: [u8; 4] = *b"XWIR";
const VERSION: u16 = 1;
const HEADER_LEN: usize = 12;
const ENTRY_HEADER_LEN: usize = 8;

const DIRECTION_INPUT: u8 = 1;
const DIRECTION_OUTPUT: u8 = 2;
const DIRECTION_INPUT_OUTPUT: u8 = 3;

const TYPE_HRESULT: u8 = 1;
const TYPE_U32: u8 = 2;
const TYPE_U64: u8 = 3;
const TYPE_GUID: u8 = 4;
const TYPE_BYTE_ARRAY: u8 = 5;
const TYPE_WIDE_STRING: u8 = 6;
const TYPE_U32_ARRAY: u8 = 7;
const TYPE_U64_ARRAY: u8 = 8;
const TYPE_I32: u8 = 9;
const TYPE_I64: u8 = 10;

/// Result type used by the wire value codec.
pub type WireCodecResult<T> = Result<T, WireCodecError>;

/// Codec validation failure. These errors describe malformed or unsupported
/// wire bytes, not COM HRESULTs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireCodecError {
    /// The encoded parameter set exceeds the protocol bound.
    MessageTooLarge,
    /// The parameter count exceeds the protocol bound.
    TooManyParameters,
    /// One array or string exceeds its type-specific bound.
    ValueTooLarge(&'static str),
    /// Lengths, tags, reserved fields or integer representations are invalid.
    Malformed(&'static str),
    /// A UTF-16LE string is not well-formed Unicode.
    InvalidUtf16,
    /// Bytes remain after the final parameter.
    TrailingBytes,
}

impl fmt::Display for WireCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MessageTooLarge => write!(f, "wire parameter set exceeds 1 MiB"),
            Self::TooManyParameters => write!(f, "wire parameter count exceeds 64"),
            Self::ValueTooLarge(kind) => write!(f, "wire {kind} value exceeds its bound"),
            Self::Malformed(message) => write!(f, "malformed wire parameter set: {message}"),
            Self::InvalidUtf16 => write!(f, "wire string is not well-formed UTF-16"),
            Self::TrailingBytes => write!(f, "wire parameter set has trailing bytes"),
        }
    }
}

impl std::error::Error for WireCodecError {}

/// Direction of one method parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireDirection {
    /// Input from caller to server.
    Input,
    /// Output from server to caller. A request uses the interface-defined
    /// zero or empty placeholder of the same type.
    Output,
    /// Input copied to the server and output copied back to the caller.
    InputOutput,
}

impl WireDirection {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            DIRECTION_INPUT => Some(Self::Input),
            DIRECTION_OUTPUT => Some(Self::Output),
            DIRECTION_INPUT_OUTPUT => Some(Self::InputOutput),
            _ => None,
        }
    }

    const fn byte(self) -> u8 {
        match self {
            Self::Input => DIRECTION_INPUT,
            Self::Output => DIRECTION_OUTPUT,
            Self::InputOutput => DIRECTION_INPUT_OUTPUT,
        }
    }
}

/// A representable scalar, array or string value.
///
/// The absence of raw pointers, host references and object references is part
/// of the type design. Interface references require separate ownership and
/// identity work and cannot be encoded through this enum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireValue {
    /// An HRESULT stored as its exact 32-bit bit pattern.
    HResult(i32),
    /// Signed 32-bit integer.
    I32(i32),
    /// Unsigned 32-bit integer.
    U32(u32),
    /// Signed 64-bit integer.
    I64(i64),
    /// Unsigned 64-bit integer.
    U64(u64),
    /// Raw 16-byte Windows in-memory GUID representation.
    Guid([u8; 16]),
    /// Bounded opaque byte array.
    ByteArray(Vec<u8>),
    /// Unicode string encoded as UTF-16LE. Embedded NUL characters are data;
    /// no terminal NUL is implied.
    WideString(String),
    /// Bounded array of unsigned 32-bit integers.
    U32Array(Vec<u32>),
    /// Bounded array of unsigned 64-bit integers.
    U64Array(Vec<u64>),
}

impl WireValue {
    const fn type_byte(&self) -> u8 {
        match self {
            Self::HResult(_) => TYPE_HRESULT,
            Self::I32(_) => TYPE_I32,
            Self::U32(_) => TYPE_U32,
            Self::I64(_) => TYPE_I64,
            Self::U64(_) => TYPE_U64,
            Self::Guid(_) => TYPE_GUID,
            Self::ByteArray(_) => TYPE_BYTE_ARRAY,
            Self::WideString(_) => TYPE_WIDE_STRING,
            Self::U32Array(_) => TYPE_U32_ARRAY,
            Self::U64Array(_) => TYPE_U64_ARRAY,
        }
    }

    const fn type_name(&self) -> &'static str {
        match self {
            Self::HResult(_) => "HRESULT",
            Self::I32(_) => "i32",
            Self::U32(_) => "u32",
            Self::I64(_) => "i64",
            Self::U64(_) => "u64",
            Self::Guid(_) => "GUID",
            Self::ByteArray(_) => "byte array",
            Self::WideString(_) => "wide string",
            Self::U32Array(_) => "u32 array",
            Self::U64Array(_) => "u64 array",
        }
    }

    fn payload_len(&self) -> usize {
        match self {
            Self::HResult(_) | Self::I32(_) | Self::U32(_) => 4,
            Self::I64(_) | Self::U64(_) => 8,
            Self::Guid(_) => 16,
            Self::ByteArray(bytes) => bytes.len(),
            Self::WideString(text) => text.encode_utf16().count() * 2,
            Self::U32Array(values) => values.len() * 4,
            Self::U64Array(values) => values.len() * 8,
        }
    }

    fn validate_len(&self, len: usize) -> WireCodecResult<()> {
        let bounded = match self {
            Self::ByteArray(_) | Self::U32Array(_) | Self::U64Array(_) => MAX_ARRAY_BYTES,
            Self::WideString(_) => MAX_STRING_BYTES,
            _ => return Ok(()),
        };
        if len > bounded {
            return Err(WireCodecError::ValueTooLarge(self.type_name()));
        }
        Ok(())
    }

    fn write_payload(&self, output: &mut Vec<u8>) {
        match self {
            Self::HResult(value) => output.extend_from_slice(&value.to_le_bytes()),
            Self::I32(value) => output.extend_from_slice(&value.to_le_bytes()),
            Self::U32(value) => output.extend_from_slice(&value.to_le_bytes()),
            Self::I64(value) => output.extend_from_slice(&value.to_le_bytes()),
            Self::U64(value) => output.extend_from_slice(&value.to_le_bytes()),
            Self::Guid(bytes) => output.extend_from_slice(bytes),
            Self::ByteArray(bytes) => output.extend_from_slice(bytes),
            Self::WideString(text) => {
                for unit in text.encode_utf16() {
                    output.extend_from_slice(&unit.to_le_bytes());
                }
            }
            Self::U32Array(values) => {
                for value in values {
                    output.extend_from_slice(&value.to_le_bytes());
                }
            }
            Self::U64Array(values) => {
                for value in values {
                    output.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
}

/// One typed, directional method parameter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireParameter {
    /// Direction of the parameter copy.
    pub direction: WireDirection,
    /// Value carried for the input side, or the interface-defined placeholder
    /// for an output-only request parameter.
    pub value: WireValue,
}

impl WireParameter {
    /// Construct one parameter.
    pub const fn new(direction: WireDirection, value: WireValue) -> Self {
        Self { direction, value }
    }
}

fn encoded_len(parameters: &[WireParameter]) -> WireCodecResult<usize> {
    if parameters.len() > MAX_PARAMETERS {
        return Err(WireCodecError::TooManyParameters);
    }
    let mut total = HEADER_LEN;
    for parameter in parameters {
        let len = parameter.value.payload_len();
        parameter.value.validate_len(len)?;
        total = total
            .checked_add(ENTRY_HEADER_LEN)
            .and_then(|value| value.checked_add(len))
            .ok_or(WireCodecError::MessageTooLarge)?;
    }
    if total > MAX_MESSAGE_BYTES {
        return Err(WireCodecError::MessageTooLarge);
    }
    Ok(total)
}

/// Encode an ordered structured parameter sequence.
pub fn encode_parameters(parameters: &[WireParameter]) -> WireCodecResult<Vec<u8>> {
    let total = encoded_len(parameters)?;
    let mut output = Vec::with_capacity(total);
    output.extend_from_slice(&MAGIC);
    output.extend_from_slice(&VERSION.to_le_bytes());
    output.push(0);
    output.push(0);
    output.extend_from_slice(&(parameters.len() as u16).to_le_bytes());
    output.extend_from_slice(&[0, 0]);
    for parameter in parameters {
        let len = parameter.value.payload_len() as u32;
        output.push(parameter.direction.byte());
        output.push(parameter.value.type_byte());
        output.extend_from_slice(&[0, 0]);
        output.extend_from_slice(&len.to_le_bytes());
        parameter.value.write_payload(&mut output);
    }
    debug_assert_eq!(output.len(), total);
    Ok(output)
}

fn take<'a>(input: &'a [u8], position: &mut usize, len: usize) -> WireCodecResult<&'a [u8]> {
    let end = position
        .checked_add(len)
        .ok_or(WireCodecError::Malformed("length overflow"))?;
    if end > input.len() {
        return Err(WireCodecError::Malformed("truncated input"));
    }
    let bytes = &input[*position..end];
    *position = end;
    Ok(bytes)
}

fn u16_at(input: &[u8]) -> u16 {
    u16::from_le_bytes(input.try_into().expect("validated u16 field"))
}

fn u32_at(input: &[u8]) -> u32 {
    u32::from_le_bytes(input.try_into().expect("validated u32 field"))
}

fn u64_at(input: &[u8]) -> u64 {
    u64::from_le_bytes(input.try_into().expect("validated u64 field"))
}

fn validate_dynamic_len(type_byte: u8, len: usize) -> WireCodecResult<()> {
    match type_byte {
        TYPE_BYTE_ARRAY | TYPE_U32_ARRAY | TYPE_U64_ARRAY if len > MAX_ARRAY_BYTES => {
            Err(WireCodecError::ValueTooLarge("array"))
        }
        TYPE_WIDE_STRING if len > MAX_STRING_BYTES => {
            Err(WireCodecError::ValueTooLarge("wide string"))
        }
        _ => Ok(()),
    }
}

fn decode_value(type_byte: u8, payload: &[u8]) -> WireCodecResult<WireValue> {
    match type_byte {
        TYPE_HRESULT if payload.len() == 4 => Ok(WireValue::HResult(i32::from_le_bytes(
            payload.try_into().expect("validated HRESULT"),
        ))),
        TYPE_I32 if payload.len() == 4 => Ok(WireValue::I32(i32::from_le_bytes(
            payload.try_into().expect("validated i32"),
        ))),
        TYPE_U32 if payload.len() == 4 => Ok(WireValue::U32(u32_at(payload))),
        TYPE_I64 if payload.len() == 8 => Ok(WireValue::I64(i64::from_le_bytes(
            payload.try_into().expect("validated i64"),
        ))),
        TYPE_U64 if payload.len() == 8 => Ok(WireValue::U64(u64_at(payload))),
        TYPE_GUID if payload.len() == 16 => {
            Ok(WireValue::Guid(payload.try_into().expect("validated GUID")))
        }
        TYPE_BYTE_ARRAY => Ok(WireValue::ByteArray(payload.to_vec())),
        TYPE_WIDE_STRING => {
            if !payload.len().is_multiple_of(2) {
                return Err(WireCodecError::Malformed("odd UTF-16 byte length"));
            }
            let units = payload
                .as_chunks::<2>()
                .0
                .iter()
                .map(|bytes| u16::from_le_bytes(*bytes))
                .collect::<Vec<_>>();
            let text = String::from_utf16(&units).map_err(|_| WireCodecError::InvalidUtf16)?;
            Ok(WireValue::WideString(text))
        }
        TYPE_U32_ARRAY => {
            if !payload.len().is_multiple_of(4) {
                return Err(WireCodecError::Malformed(
                    "u32 array length is not a multiple of four",
                ));
            }
            Ok(WireValue::U32Array(
                payload
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|bytes| u32::from_le_bytes(*bytes))
                    .collect(),
            ))
        }
        TYPE_U64_ARRAY => {
            if !payload.len().is_multiple_of(8) {
                return Err(WireCodecError::Malformed(
                    "u64 array length is not a multiple of eight",
                ));
            }
            Ok(WireValue::U64Array(
                payload
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|bytes| u64::from_le_bytes(*bytes))
                    .collect(),
            ))
        }
        TYPE_HRESULT | TYPE_I32 | TYPE_U32 | TYPE_I64 | TYPE_U64 | TYPE_GUID => Err(
            WireCodecError::Malformed("fixed-width scalar length mismatch"),
        ),
        _ => Err(WireCodecError::Malformed("unknown value type")),
    }
}

/// Decode and fully validate one ordered structured parameter sequence.
pub fn decode_parameters(input: &[u8]) -> WireCodecResult<Vec<WireParameter>> {
    if input.len() > MAX_MESSAGE_BYTES {
        return Err(WireCodecError::MessageTooLarge);
    }
    if input.len() < HEADER_LEN {
        return Err(WireCodecError::Malformed("short header"));
    }
    if input[..4] != MAGIC {
        return Err(WireCodecError::Malformed("bad magic"));
    }
    if u16_at(&input[4..6]) != VERSION {
        return Err(WireCodecError::Malformed("unsupported version"));
    }
    if input[6] != 0 || input[7] != 0 || input[10] != 0 || input[11] != 0 {
        return Err(WireCodecError::Malformed("nonzero reserved field"));
    }
    let count = u16_at(&input[8..10]) as usize;
    if count > MAX_PARAMETERS {
        return Err(WireCodecError::TooManyParameters);
    }
    let mut position = HEADER_LEN;
    let mut parameters = Vec::with_capacity(count);
    for _ in 0..count {
        let entry = take(input, &mut position, ENTRY_HEADER_LEN)?;
        let Some(direction) = WireDirection::from_byte(entry[0]) else {
            return Err(WireCodecError::Malformed("unknown direction"));
        };
        let type_byte = entry[1];
        if entry[2] != 0 || entry[3] != 0 {
            return Err(WireCodecError::Malformed(
                "nonzero parameter reserved field",
            ));
        }
        let len = u32_at(&entry[4..8]) as usize;
        validate_dynamic_len(type_byte, len)?;
        let payload = take(input, &mut position, len)?;
        parameters.push(WireParameter {
            direction,
            value: decode_value(type_byte, payload)?,
        });
    }
    if position != input.len() {
        return Err(WireCodecError::TrailingBytes);
    }
    Ok(parameters)
}
