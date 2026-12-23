// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded, strict JSON reader and deterministic writer.
//!
//! The reader accepts the RFC 8259 grammar only: no comments, no trailing
//! commas, no `NaN`/`Infinity`, UTF-8 input only. One leading UTF-8 byte order
//! mark is skipped, as RFC 8259 section 8.1 permits, because editors on other
//! systems write one ahead of an otherwise valid document. Every document is
//! read under explicit byte, depth, value-count and string-size limits so a
//! malformed or hostile file cannot make the process allocate without bound.
//!
//! The writer emits objects with sorted keys, two-space indentation, `\n` line
//! endings, ASCII escapes for control characters and a trailing newline, so two
//! runs over the same value produce byte-identical output.

use std::collections::BTreeMap;
use std::fmt;

/// Largest document accepted for a per-game or global `config.json`.
pub const MAX_CONFIG_BYTES: usize = 1024 * 1024;
/// Largest document accepted for `achievements.json`.
pub const MAX_ACHIEVEMENTS_BYTES: usize = 8 * 1024 * 1024;
/// Largest token-request body the achievement observer may parse.
pub const MAX_TOKEN_BODY_BYTES: usize = 64 * 1024;
/// Maximum nesting of arrays and objects.
pub const MAX_DEPTH: usize = 32;
/// Maximum number of values in one document.
pub const MAX_VALUES: usize = 65_536;
/// Maximum decoded length of one string.
pub const MAX_STRING_BYTES: usize = 64 * 1024;

/// A JSON number kept in its source spelling.
///
/// Keeping the spelling lets an integer field refuse `1.0` or `1e3` instead of
/// silently truncating them, while a fractional field can still read the same
/// document.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Number {
    raw: String,
}

impl Number {
    pub fn from_i64(value: i64) -> Self {
        Self {
            raw: value.to_string(),
        }
    }

    /// The exact source spelling.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The value as an integer, or `None` for a fraction or exponent form.
    pub fn as_i64(&self) -> Option<i64> {
        if self.raw.contains(['.', 'e', 'E']) {
            return None;
        }
        self.raw.parse().ok()
    }

    pub fn as_f64(&self) -> Option<f64> {
        self.raw.parse().ok()
    }
}

/// One JSON value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

impl Value {
    pub fn from_i64(value: i64) -> Self {
        Self::Number(Number::from_i64(value))
    }

    pub fn string(value: &str) -> Self {
        Self::String(value.to_owned())
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(number) => number.as_i64(),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(number) => number.as_f64(),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn object(entries: impl IntoIterator<Item = (impl Into<String>, Value)>) -> Self {
        Self::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }
}

/// What the reader does with a duplicate object key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateKeys {
    /// Reject the document. Used for configuration and achievement files.
    Error,
    /// Keep the first value. Used for token-request bodies.
    FirstWins,
}

/// Why a document was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    TooLarge { bytes: usize, max: usize },
    TooDeep { max: usize },
    TooManyValues { max: usize },
    StringTooLong { max: usize },
    DuplicateKey(String),
    InvalidUtf8,
    UnexpectedEnd,
    UnexpectedByte(u8),
    TrailingData,
    InvalidEscape,
    InvalidSurrogate,
    InvalidNumber,
}

/// A parse error with the byte offset where it was detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub offset: usize,
    pub kind: ErrorKind,
}

impl Error {
    fn new(offset: usize, kind: ErrorKind) -> Self {
        Self { offset, kind }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON error at byte {}: ", self.offset)?;
        match &self.kind {
            ErrorKind::TooLarge { bytes, max } => {
                write!(f, "document is {bytes} bytes, limit is {max}")
            }
            ErrorKind::TooDeep { max } => write!(f, "nesting deeper than {max} levels"),
            ErrorKind::TooManyValues { max } => write!(f, "more than {max} values"),
            ErrorKind::StringTooLong { max } => write!(f, "string longer than {max} bytes"),
            ErrorKind::DuplicateKey(key) => write!(f, "duplicate object key {key:?}"),
            ErrorKind::InvalidUtf8 => f.write_str("invalid UTF-8"),
            ErrorKind::UnexpectedEnd => f.write_str("unexpected end of input"),
            ErrorKind::UnexpectedByte(byte) => write!(f, "unexpected byte 0x{byte:02x}"),
            ErrorKind::TrailingData => f.write_str("trailing data after the document"),
            ErrorKind::InvalidEscape => f.write_str("invalid escape sequence"),
            ErrorKind::InvalidSurrogate => f.write_str("unpaired UTF-16 surrogate"),
            ErrorKind::InvalidNumber => f.write_str("invalid number"),
        }
    }
}

impl std::error::Error for Error {}

/// Parse one complete JSON document.
pub fn parse(input: &str, max_bytes: usize, duplicate_keys: DuplicateKeys) -> Result<Value, Error> {
    if input.len() > max_bytes {
        return Err(Error::new(
            0,
            ErrorKind::TooLarge {
                bytes: input.len(),
                max: max_bytes,
            },
        ));
    }
    // Skip one leading byte order mark but keep every later offset measured
    // from the start of the original input: the mark is a valid UTF-8 scalar
    // (three bytes) and RFC 8259 section 8.1 lets a reader ignore it. A mark
    // anywhere else, or inside a string, stays an ordinary character.
    let position = if input.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let mut parser = Parser {
        input,
        bytes: input.as_bytes(),
        position,
        depth: 0,
        values: 0,
        duplicate_keys,
    };
    parser.skip_whitespace();
    let value = parser.parse_value()?;
    parser.skip_whitespace();
    if parser.position != parser.bytes.len() {
        return Err(Error::new(parser.position, ErrorKind::TrailingData));
    }
    Ok(value)
}

/// Parse with the default limits and duplicate-key policy [`DuplicateKeys::Error`].
pub fn parse_strict(input: &str, max_bytes: usize) -> Result<Value, Error> {
    parse(input, max_bytes, DuplicateKeys::Error)
}

struct Parser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    position: usize,
    depth: usize,
    values: usize,
    duplicate_keys: DuplicateKeys,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.position += 1;
        Some(byte)
    }

    fn expect(&mut self, byte: u8) -> Result<(), Error> {
        if self.peek() == Some(byte) {
            self.position += 1;
            Ok(())
        } else if self.peek().is_none() {
            Err(Error::new(self.position, ErrorKind::UnexpectedEnd))
        } else {
            Err(Error::new(
                self.position,
                ErrorKind::UnexpectedByte(self.peek().unwrap_or(0)),
            ))
        }
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.position += 1;
        }
    }

    fn count_value(&mut self) -> Result<(), Error> {
        self.values += 1;
        if self.values > MAX_VALUES {
            return Err(Error::new(
                self.position,
                ErrorKind::TooManyValues { max: MAX_VALUES },
            ));
        }
        Ok(())
    }

    fn enter(&mut self) -> Result<(), Error> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Error::new(
                self.position,
                ErrorKind::TooDeep { max: MAX_DEPTH },
            ));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    fn parse_value(&mut self) -> Result<Value, Error> {
        self.count_value()?;
        match self.peek() {
            None => Err(Error::new(self.position, ErrorKind::UnexpectedEnd)),
            Some(b'n') => {
                self.literal(b"null")?;
                Ok(Value::Null)
            }
            Some(b't') => {
                self.literal(b"true")?;
                Ok(Value::Bool(true))
            }
            Some(b'f') => {
                self.literal(b"false")?;
                Ok(Value::Bool(false))
            }
            Some(b'"') => Ok(Value::String(self.parse_string()?)),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(byte) => Err(Error::new(self.position, ErrorKind::UnexpectedByte(byte))),
        }
    }

    fn literal(&mut self, expected: &[u8]) -> Result<(), Error> {
        for &byte in expected {
            if self.bump() != Some(byte) {
                return Err(Error::new(
                    self.position.saturating_sub(1),
                    ErrorKind::UnexpectedByte(byte),
                ));
            }
        }
        Ok(())
    }

    fn parse_string(&mut self) -> Result<String, Error> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let byte = self
                .bump()
                .ok_or(Error::new(self.position, ErrorKind::UnexpectedEnd))?;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let escape = self
                        .bump()
                        .ok_or(Error::new(self.position, ErrorKind::UnexpectedEnd))?;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let scalar = self.parse_unicode_escape()?;
                            out.push(scalar);
                        }
                        _ => {
                            return Err(Error::new(
                                self.position.saturating_sub(1),
                                ErrorKind::InvalidEscape,
                            ));
                        }
                    }
                }
                0x00..=0x1f => {
                    return Err(Error::new(
                        self.position.saturating_sub(1),
                        ErrorKind::UnexpectedByte(byte),
                    ));
                }
                0x20..=0x7f => out.push(byte as char),
                _ => {
                    // The input is a &str, so the remaining bytes always start
                    // a valid scalar value and the delimiter we stopped on was
                    // ASCII.
                    let start = self.position - 1;
                    let rest = &self.input[start..];
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or(Error::new(start, ErrorKind::InvalidUtf8))?;
                    out.push(ch);
                    self.position = start + ch.len_utf8();
                }
            }
            if out.len() > MAX_STRING_BYTES {
                return Err(Error::new(
                    self.position,
                    ErrorKind::StringTooLong {
                        max: MAX_STRING_BYTES,
                    },
                ));
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, Error> {
        let mut value: u16 = 0;
        for _ in 0..4 {
            let byte = self
                .bump()
                .ok_or(Error::new(self.position, ErrorKind::UnexpectedEnd))?;
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => {
                    return Err(Error::new(
                        self.position.saturating_sub(1),
                        ErrorKind::InvalidEscape,
                    ));
                }
            };
            value = value * 16 + u16::from(digit);
        }
        Ok(value)
    }

    fn parse_unicode_escape(&mut self) -> Result<char, Error> {
        let first = self.parse_hex4()?;
        let scalar = if (0xd800..=0xdbff).contains(&first) {
            if self.bump() != Some(b'\\') || self.bump() != Some(b'u') {
                return Err(Error::new(self.position, ErrorKind::InvalidSurrogate));
            }
            let second = self.parse_hex4()?;
            if !(0xdc00..=0xdfff).contains(&second) {
                return Err(Error::new(self.position, ErrorKind::InvalidSurrogate));
            }
            0x10000 + ((u32::from(first) - 0xd800) << 10) + (u32::from(second) - 0xdc00)
        } else if (0xdc00..=0xdfff).contains(&first) {
            return Err(Error::new(self.position, ErrorKind::InvalidSurrogate));
        } else {
            u32::from(first)
        };
        char::from_u32(scalar).ok_or(Error::new(self.position, ErrorKind::InvalidSurrogate))
    }

    fn parse_array(&mut self) -> Result<Value, Error> {
        self.expect(b'[')?;
        self.enter()?;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.position += 1;
            self.leave();
            return Ok(Value::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.parse_value()?);
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => continue,
                Some(b']') => break,
                Some(byte) => {
                    return Err(Error::new(
                        self.position - 1,
                        ErrorKind::UnexpectedByte(byte),
                    ));
                }
                None => return Err(Error::new(self.position, ErrorKind::UnexpectedEnd)),
            }
        }
        self.leave();
        Ok(Value::Array(items))
    }

    fn parse_object(&mut self) -> Result<Value, Error> {
        self.expect(b'{')?;
        self.enter()?;
        let mut map = BTreeMap::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.position += 1;
            self.leave();
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(match self.peek() {
                    Some(byte) => Error::new(self.position, ErrorKind::UnexpectedByte(byte)),
                    None => Error::new(self.position, ErrorKind::UnexpectedEnd),
                });
            }
            let key = self.parse_string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            self.skip_whitespace();
            let value = self.parse_value()?;
            match map.entry(key) {
                std::collections::btree_map::Entry::Occupied(entry) => match self.duplicate_keys {
                    DuplicateKeys::Error => {
                        return Err(Error::new(
                            self.position,
                            ErrorKind::DuplicateKey(entry.key().clone()),
                        ));
                    }
                    DuplicateKeys::FirstWins => {}
                },
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(value);
                }
            }
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => continue,
                Some(b'}') => break,
                Some(byte) => {
                    return Err(Error::new(
                        self.position - 1,
                        ErrorKind::UnexpectedByte(byte),
                    ));
                }
                None => return Err(Error::new(self.position, ErrorKind::UnexpectedEnd)),
            }
        }
        self.leave();
        Ok(Value::Object(map))
    }

    fn parse_number(&mut self) -> Result<Value, Error> {
        let start = self.position;
        if self.peek() == Some(b'-') {
            self.position += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.position += 1;
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.position += 1;
                }
            }
            _ => return Err(Error::new(start, ErrorKind::InvalidNumber)),
        }
        if self.peek() == Some(b'.') {
            self.position += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(Error::new(start, ErrorKind::InvalidNumber));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.position += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(Error::new(start, ErrorKind::InvalidNumber));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
        }
        Ok(Value::Number(Number {
            raw: self.input[start..self.position].to_owned(),
        }))
    }
}

/// Serialize one value as a complete document with a trailing newline.
pub fn to_document(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, 0, &mut out);
    out.push('\n');
    out
}

fn write_value(value: &Value, indent: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(number.as_str()),
        Value::String(text) => write_string(text, out),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                indent_by(indent + 1, out);
                write_value(item, indent + 1, out);
                if index + 1 != items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            indent_by(indent, out);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (index, (key, item)) in map.iter().enumerate() {
                indent_by(indent + 1, out);
                write_string(key, out);
                out.push_str(": ");
                write_value(item, indent + 1, out);
                if index + 1 != map.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            indent_by(indent, out);
            out.push('}');
        }
    }
}

fn indent_by(level: usize, out: &mut String) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(text: &str) -> Value {
        parse_strict(text, MAX_CONFIG_BYTES).expect("document should parse")
    }

    #[test]
    fn parses_scalars_arrays_and_objects() {
        assert_eq!(parse_ok("null"), Value::Null);
        assert_eq!(parse_ok("true"), Value::Bool(true));
        assert_eq!(parse_ok("-12"), Value::from_i64(-12));
        assert_eq!(parse_ok("\"a\\u00e9\""), Value::string("aé"));
        assert_eq!(parse_ok("[]"), Value::Array(Vec::new()));
        assert_eq!(
            parse_ok("{\"b\":1,\"a\":[2,3]}"),
            Value::object([
                (
                    "a",
                    Value::Array(vec![Value::from_i64(2), Value::from_i64(3)])
                ),
                ("b", Value::from_i64(1)),
            ])
        );
    }

    #[test]
    fn skips_one_leading_bom_and_keeps_offsets_absolute() {
        // A document written by a Windows editor with a UTF-8 BOM parses to
        // the same value as the document without it.
        assert_eq!(
            parse_ok("\u{feff}{\"a\":[1,true]}"),
            parse_ok("{\"a\":[1,true]}")
        );
        // Errors after the mark report the offset in the original input, not
        // in the text left after skipping it.
        let error = parse_strict("\u{feff}x", MAX_CONFIG_BYTES).unwrap_err();
        assert_eq!(error.offset, 3);
        assert_eq!(error.kind, ErrorKind::UnexpectedByte(b'x'));
        // A mark on its own leaves no value.
        assert!(matches!(
            parse_strict("\u{feff}", MAX_CONFIG_BYTES).unwrap_err().kind,
            ErrorKind::UnexpectedEnd
        ));
        // Only a leading mark is skipped: after whitespace it is an ordinary
        // character, and inside a string it is ordinary text.
        assert!(parse_strict(" \u{feff}{}", MAX_CONFIG_BYTES).is_err());
        assert_eq!(parse_ok("\"\u{feff}\""), Value::string("\u{feff}"));
        // Two leading marks: the second is not skipped either.
        assert!(parse_strict("\u{feff}\u{feff}{}", MAX_CONFIG_BYTES).is_err());
    }

    #[test]
    fn rejects_malformed_documents() {
        for text in [
            "",
            " ",
            "nul",
            "01",
            "1.",
            ".5",
            "1e",
            "1e+",
            "[1,]",
            "{\"a\":1,}",
            "{a:1}",
            "{\"a\" 1}",
            "\"unterminated",
            "\"\\x\"",
            "\"\\ud800\"",
            "\"\\udc00\"",
            "\"\\ud800\\u0041\"",
            "{\"a\":1} x",
            "// comment\n1",
            "NaN",
            "Infinity",
            "\"raw\ncontrol\"",
            "tru",
            "truex",
        ] {
            assert!(
                parse_strict(text, MAX_CONFIG_BYTES).is_err(),
                "{text:?} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_duplicate_keys_unless_first_wins() {
        let text = "{\"a\":1,\"a\":2}";
        assert!(matches!(
            parse_strict(text, MAX_CONFIG_BYTES).unwrap_err().kind,
            ErrorKind::DuplicateKey(key) if key == "a"
        ));
        let value = parse(text, MAX_CONFIG_BYTES, DuplicateKeys::FirstWins).unwrap();
        assert_eq!(value.as_object().unwrap()["a"], Value::from_i64(1));
    }

    #[test]
    fn enforces_byte_depth_value_and_string_limits() {
        assert!(matches!(
            parse("1234", 3, DuplicateKeys::Error).unwrap_err().kind,
            ErrorKind::TooLarge { bytes: 4, max: 3 }
        ));
        let deep = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert!(matches!(
            parse_strict(&deep, MAX_CONFIG_BYTES).unwrap_err().kind,
            ErrorKind::TooDeep { .. }
        ));
        let many = format!("[{}]", "0,".repeat(MAX_VALUES) + "0");
        assert!(matches!(
            parse_strict(&many, MAX_ACHIEVEMENTS_BYTES)
                .unwrap_err()
                .kind,
            ErrorKind::TooManyValues { .. }
        ));
        let long = format!("\"{}\"", "a".repeat(MAX_STRING_BYTES + 1));
        assert!(matches!(
            parse_strict(&long, MAX_ACHIEVEMENTS_BYTES)
                .unwrap_err()
                .kind,
            ErrorKind::StringTooLong { .. }
        ));
    }

    #[test]
    fn integer_fields_refuse_fraction_and_exponent_forms() {
        for text in ["1.0", "1e3", "1E3", "10.5"] {
            let value = parse_ok(text);
            assert_eq!(value.as_i64(), None, "{text}");
            assert!(value.as_f64().is_some(), "{text}");
        }
        assert_eq!(parse_ok("100").as_i64(), Some(100));
        assert_eq!(parse_ok("-7").as_i64(), Some(-7));
    }

    #[test]
    fn writer_is_sorted_indented_and_deterministic() {
        let value = Value::object([
            ("z", Value::Bool(true)),
            ("a", Value::Array(vec![Value::from_i64(1), Value::Null])),
            ("m", Value::object([("k", Value::string("line\nbreak"))])),
        ]);
        let first = to_document(&value);
        let second = to_document(&value);
        assert_eq!(first, second);
        assert_eq!(
            first,
            "{\n  \"a\": [\n    1,\n    null\n  ],\n  \"m\": {\n    \"k\": \"line\\nbreak\"\n  },\n  \"z\": true\n}\n"
        );
        assert_eq!(parse_strict(&first, MAX_CONFIG_BYTES).unwrap(), value);
    }

    #[test]
    fn writer_escapes_control_characters_as_ascii() {
        assert_eq!(
            to_document(&Value::string("a\u{0001}b\u{001f}")),
            "\"a\\u0001b\\u001f\"\n"
        );
    }
}
