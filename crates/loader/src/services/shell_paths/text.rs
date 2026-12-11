// SPDX-License-Identifier: GPL-3.0-or-later

//! Text units shared by the narrow and wide shell-path services.
//!
//! Every helper is bounded: a string is read unit by unit up to a caller-given
//! limit and a string without a terminating null inside that bound is not a
//! string these services can process. The narrow forms treat bytes as the
//! system code page, which Xenora fixes to UTF-8 with ASCII identity; the wide
//! forms work on UTF-16 units without a surrogate pair table, so case folding
//! is ASCII-only and documented as a compatibility limit.

use crate::memory::{GuestMemory, MemoryError};

/// One encoding's character unit: a byte for the narrow forms, a UTF-16 unit
/// for the wide forms.
pub(crate) trait Unit: Copy + PartialEq {
    /// Bytes per unit in guest memory.
    const SIZE: u64;
    /// The terminating unit.
    const ZERO: Self;

    fn read(memory: &GuestMemory, address: u64) -> Result<Self, MemoryError>;
    fn write(memory: &mut GuestMemory, address: u64, value: Self) -> Result<(), MemoryError>;
    fn from_byte(byte: u8) -> Self;
    /// The byte value of an ASCII unit; `None` for a wide unit outside ASCII.
    fn as_byte(self) -> Option<u8>;
    /// The scalar value a comparison sees; unpaired surrogates become the
    /// replacement character, which never equals a different spelling.
    fn as_char(self) -> char;
    /// The comparison unit the `WORD` match argument of `StrChr` names.
    fn from_match(word: u32) -> Self;
}

impl Unit for u8 {
    const SIZE: u64 = 1;
    const ZERO: Self = 0;

    fn read(memory: &GuestMemory, address: u64) -> Result<Self, MemoryError> {
        memory.read_u8(address)
    }

    fn write(memory: &mut GuestMemory, address: u64, value: Self) -> Result<(), MemoryError> {
        memory.write_u8(address, value)
    }

    fn from_byte(byte: u8) -> Self {
        byte
    }

    fn as_byte(self) -> Option<u8> {
        Some(self)
    }

    fn as_char(self) -> char {
        char::from(self)
    }

    fn from_match(word: u32) -> Self {
        word as u8
    }
}

impl Unit for u16 {
    const SIZE: u64 = 2;
    const ZERO: Self = 0;

    fn read(memory: &GuestMemory, address: u64) -> Result<Self, MemoryError> {
        memory.read_u16(address)
    }

    fn write(memory: &mut GuestMemory, address: u64, value: Self) -> Result<(), MemoryError> {
        memory.write_u16(address, value)
    }

    fn from_byte(byte: u8) -> Self {
        u16::from(byte)
    }

    fn as_byte(self) -> Option<u8> {
        u8::try_from(self).ok()
    }

    fn as_char(self) -> char {
        char::from_u32(u32::from(self)).unwrap_or(char::REPLACEMENT_CHARACTER)
    }

    fn from_match(word: u32) -> Self {
        word as u16
    }
}

/// The result of reading a guest string.
pub(super) enum Text<U> {
    /// A terminated string of at most the requested number of units.
    Units(Vec<U>),
    /// A null pointer.
    Null,
    /// A nonzero pointer whose string does not terminate inside the bound.
    TooLong,
}

/// Reads a guest string of at most `max_units` units. The bound excludes the
/// terminating null, so a string of exactly `max_units` units reads as text.
pub(super) fn read_text<U: Unit>(
    memory: &GuestMemory,
    address: u64,
    max_units: usize,
) -> Result<Text<U>, MemoryError> {
    if address == 0 {
        return Ok(Text::Null);
    }
    let mut units = Vec::new();
    for index in 0..=max_units as u64 {
        let slot = address
            .checked_add(index * U::SIZE)
            .ok_or(MemoryError::UnmappedAddress(address))?;
        let unit = U::read(memory, slot)?;
        if unit == U::ZERO {
            return Ok(Text::Units(units));
        }
        if index == max_units as u64 {
            return Ok(Text::TooLong);
        }
        units.push(unit);
    }
    Ok(Text::TooLong)
}

/// Writes `units` and its terminating null.
pub(super) fn write_text<U: Unit>(
    memory: &mut GuestMemory,
    address: u64,
    units: &[U],
) -> Result<(), MemoryError> {
    for (index, unit) in units.iter().enumerate() {
        U::write(memory, address + index as u64 * U::SIZE, *unit)?;
    }
    U::write(memory, address + units.len() as u64 * U::SIZE, U::ZERO)
}

/// The guest address of unit `index` in the string at `address`.
pub(super) fn unit_address<U: Unit>(address: u64, index: usize) -> u64 {
    address + index as u64 * U::SIZE
}

/// Folds one ASCII letter to lower case; every other unit is unchanged.
pub(super) fn ascii_lower<U: Unit>(unit: U) -> U {
    match unit.as_byte() {
        Some(byte) if byte.is_ascii_uppercase() => U::from_byte(byte.to_ascii_lowercase()),
        _ => unit,
    }
}

/// Case-insensitive equality of one unit pair under the ASCII folding above.
pub(super) fn eq_ignore_case<U: Unit>(left: U, right: U) -> bool {
    ascii_lower(left) == ascii_lower(right)
}

/// Whether `units` starts with the ASCII text `prefix`, ignoring case.
pub(super) fn starts_with_ascii<U: Unit>(units: &[U], prefix: &str) -> bool {
    units.len() >= prefix.len()
        && units.iter().zip(prefix.bytes()).all(|(unit, byte)| {
            unit.as_byte()
                .is_some_and(|value| value.eq_ignore_ascii_case(&byte))
        })
}

/// Whether the unit is an ASCII whitespace character the integer parsers skip.
pub(super) fn is_space<U: Unit>(unit: U) -> bool {
    unit.as_byte()
        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
}

/// The value of one ASCII digit, or `None`.
pub(super) fn digit_value<U: Unit>(unit: U) -> Option<u32> {
    unit.as_byte()
        .and_then(|byte| (byte.is_ascii_digit()).then(|| u32::from(byte - b'0')))
}

/// The value of one ASCII hexadecimal digit, or `None`.
pub(super) fn hex_value<U: Unit>(unit: U) -> Option<u32> {
    match unit.as_byte() {
        Some(byte) if byte.is_ascii_digit() => Some(u32::from(byte - b'0')),
        Some(byte) if (b'a'..=b'f').contains(&byte) => Some(u32::from(byte - b'a' + 10)),
        Some(byte) if (b'A'..=b'F').contains(&byte) => Some(u32::from(byte - b'A' + 10)),
        _ => None,
    }
}

/// Builds a unit string from an ASCII byte slice.
pub(super) fn from_ascii<U: Unit>(text: &[u8]) -> Vec<U> {
    text.iter().map(|byte| U::from_byte(*byte)).collect()
}

/// The path text a guest string names. The synthetic drives only accept ASCII
/// names, so any non-ASCII unit becomes a character the drive rejects; the
/// conversion is lossy on purpose rather than pretending a code page.
pub(super) fn to_string<U: Unit>(units: &[U]) -> String {
    units.iter().map(|unit| unit.as_char()).collect()
}
