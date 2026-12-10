// SPDX-License-Identifier: GPL-3.0-or-later

//! Formatted input: the engine behind `sscanf`, `scanf` and `fscanf` (#605).
//!
//! A mingw-w64 program reaches the narrow `scanf` family through two entry
//! points of the Universal CRT: `__stdio_common_vsscanf` for a string and
//! `__stdio_common_vfscanf` for a stream (corecrt_stdio_config.h, stdio.h).
//! The rules here are those of ISO C 7.21.6.2 (C17), with the extensions
//! Microsoft documents in "scanf Width Specification" and "scanf Type Field
//! Characters":
//!
//! - A white-space directive reads input up to the first character that is
//!   not white space, which stays unread, and never fails. Any other
//!   ordinary character must be the next input character; a different one
//!   stays unread and the directive fails.
//! - A conversion skips white space first, except `[`, `c` and `n`. Its input
//!   item is "the longest sequence of input characters which does not exceed
//!   any specified field width and which is, or is a prefix of, a matching
//!   input sequence". The character after it stays unread. When the item is
//!   only a prefix, such as `0x` for `%x` or `1e` for `%f`, the directive
//!   fails and the item stays consumed: a stream has one character of
//!   push-back.
//! - An input item of length zero is a matching failure, unless the input
//!   ended, which is an input failure. The result is the number of items
//!   assigned, or EOF when an input failure comes before the first conversion
//!   has completed. A nonempty `%c` field shorter than its exact width is a
//!   matching failure and makes no assignment. `%n` stores the characters
//!   read so far, but "no argument is converted", so it is not counted and,
//!   like `%%`, does not end the window for EOF. A conversion with `*` does:
//!   ISO C's wording and Microsoft's ("found in the first attempt to read a
//!   character") both give the count, 0, when only suppressed conversions
//!   completed. The host C libraries Xenora was compared with return EOF there.
//!
//! Integers are those of `strtol` and `strtoul` in the base the type names:
//! `d` 10, `i` from the prefix, `o` 8, `u` 10, `x` 16 with an optional `0x`.
//! An `int` and a `long` are 32 bits, `long long`, `intmax_t`, `size_t` and
//! `ptrdiff_t` 64. A negative input of an unsigned conversion is negated in
//! the type `strtoul` or `strtoull` returns, as ISO C says. `p` takes
//! hexadecimal digits with an optional `0x`, as Microsoft's table says, and
//! no sign, which is Xenora's choice where ISO C leaves the form to the
//! implementation. Floating-point input is the subject sequence of `strtod`:
//! decimal, hexadecimal, an infinity or a NaN, rounded correctly to nearest,
//! ties to even, into a `float`, or a `double` for `l` and `L` (Microsoft:
//! "long double (same as double)").
//!
//! Where ISO C leaves the result undefined and Microsoft documents nothing,
//! the guest stops with the runtime-limit fault instead of receiving a
//! guessed value:
//!
//! - a converted integer the destination cannot represent;
//! - `%n` with `*` or a width, a width of zero, a size the type does not take,
//!   `I` and `I32`, an unknown type and an unterminated `[`;
//! - a `-` in a scanset right after a range, as in `[a-c-e]`;
//! - in the secure forms, a field that does not fit its buffer: Microsoft
//!   says only that "nothing is written to the buffer";
//! - non-ASCII bytes converted to a wide destination. The supported C-locale
//!   subset stores one 16-bit wide unit per ASCII input byte;
//! - an input item longer than 1 MiB.
//!
//! The NaN payload of `nan(...)` is not kept: the result is the default
//! quiet NaN with the input's sign, which is Xenora's choice where ISO C
//! leaves the meaning of the sequence to the implementation. A decimal or
//! hexadecimal number too large or too small for the type becomes the
//! correctly rounded infinity or zero, and `errno` is not set: ISO C does
//! not say that `scanf` sets it, and Microsoft's pages say nothing.
//!
//! None of this has been compared with Windows.

use super::crt_files::EINVAL;
use super::crt_float::{BINARY32, BINARY64, hexadecimal_bits};
use super::crt_streams::{Failed, Outcome, c_string};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};

/// The exit for a request the runtime does not model.
const RUNTIME_LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
/// The longest format string the services read, in bytes.
const MAX_FORMAT: u64 = 1 << 20;
/// Maximum bytes read by the modern string adapter, plus its terminator probe.
const MAX_STRING_INPUT: u64 = 1 << 20;
/// The longest input item, in characters.
const MAX_ITEM: u64 = 1 << 20;
/// `EOF` (stdio.h).
pub(super) const EOF: i32 = -1;

/// Option bits of `__stdio_common_vsscanf` and `__stdio_common_vfscanf`
/// (corecrt_stdio_config.h). mingw-w64 passes the legacy wide-specifier bit
/// from `sscanf`, `scanf` and `fscanf`, and the secure bit alone from
/// `sscanf_s` and `scanf_s`. The wide-specifier bit concerns what `%s` and
/// `%c` mean in the wide functions and changes nothing here. The merged
/// string adapter also accepts the legacy msvcrt compatibility bit. Its
/// distinctions are not modelled by this narrow scanner.
const SECURE_CRT: u64 = 0x1;
const LEGACY_WIDE_SPECIFIERS: u64 = 0x2;
const LEGACY_MSVCRT_COMPATIBILITY: u64 = 0x4;
const KNOWN_OPTIONS: u64 = SECURE_CRT | LEGACY_WIDE_SPECIFIERS | LEGACY_MSVCRT_COMPATIBILITY;

/// Where the engine reads input characters.
pub(super) trait Source {
    /// The next character, without taking it, or `None` at the end. Once it
    /// has returned `None` it returns `None` again.
    fn peek(&mut self) -> Result<Option<u8>, MemoryError>;
    /// Take the character `peek` returned.
    fn take(&mut self);
}

/// Where the engine finds its arguments and puts what it converts.
pub(super) trait Target {
    /// The next 8-byte slot of the guest's `va_list`.
    fn argument(&mut self) -> Result<u64, MemoryError>;
    /// Assign the bytes of one converted item to guest memory at `address`.
    fn store(&mut self, address: u64, bytes: Vec<u8>);
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ScanError {
    /// Not modelled, or undefined and undocumented: the guest stops.
    Unsupported,
    Memory(MemoryError),
}

impl From<MemoryError> for ScanError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

/// What one call did.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) struct Scanned {
    /// The function result: the number of items assigned, or `EOF`.
    pub(super) result: i32,
    /// How many input characters the call consumed. The rest stays unread.
    pub(super) consumed: u64,
    /// Whether a read met the end of the input, which sets a stream's
    /// end-of-file indicator.
    pub(super) met_end: bool,
}

/// Why a directive failed.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Failure {
    Input,
    Matching,
}

/// The C locale's `isspace`: blank, and tab through carriage return.
fn is_space(byte: u8) -> bool {
    byte == b' ' || (0x09..=0x0D).contains(&byte)
}

struct Reader<'s, S> {
    source: &'s mut S,
    consumed: u64,
    met_end: bool,
}

impl<'s, S: Source> Reader<'s, S> {
    fn peek(&mut self) -> Result<Option<u8>, ScanError> {
        let next = self.source.peek()?;
        if next.is_none() {
            self.met_end = true;
        }
        Ok(next)
    }

    fn take(&mut self) {
        self.source.take();
        self.consumed += 1;
    }

    fn skip_space(&mut self) -> Result<(), ScanError> {
        while let Some(byte) = self.peek()? {
            if !is_space(byte) {
                break;
            }
            self.take();
        }
        Ok(())
    }

    /// The input item of one conversion: at most `width` characters.
    fn field(&mut self, width: Option<u64>) -> Field<'_, 's, S> {
        Field {
            reader: self,
            left: width.unwrap_or(u64::MAX),
            length: 0,
        }
    }
}

struct Field<'r, 's, S> {
    reader: &'r mut Reader<'s, S>,
    left: u64,
    length: u64,
}

impl<S: Source> Field<'_, '_, S> {
    /// The next character of the field, or `None` at its width or at the
    /// end of the input.
    fn peek(&mut self) -> Result<Option<u8>, ScanError> {
        if self.left == 0 {
            Ok(None)
        } else {
            self.reader.peek()
        }
    }

    /// Take the next character when `accept` says it extends the item.
    fn take_if(&mut self, accept: impl Fn(u8) -> bool) -> Result<Option<u8>, ScanError> {
        match self.peek()? {
            Some(byte) if accept(byte) => {
                if self.length == MAX_ITEM {
                    return Err(ScanError::Unsupported);
                }
                self.reader.take();
                self.left -= 1;
                self.length += 1;
                Ok(Some(byte))
            }
            _ => Ok(None),
        }
    }

    /// Take the characters of `word`, in either case. False when the input
    /// stops matching it; the characters that matched stay consumed.
    fn word(&mut self, word: &[u8]) -> Result<bool, ScanError> {
        for expected in word {
            if self
                .take_if(|byte| byte.eq_ignore_ascii_case(expected))?
                .is_none()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The failure of an item that is not a matching sequence. A peek that
    /// met the end stays at the end, so an empty item with the end met is
    /// one the end prevented.
    fn failure(&self) -> Failure {
        if self.length == 0 && self.reader.met_end {
            Failure::Input
        } else {
            Failure::Matching
        }
    }
}

/// A length modifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Size {
    Default,
    /// `hh`
    Char,
    /// `h`
    Short,
    /// `l`
    Long,
    /// `ll`
    LongLong,
    /// `j`, `z`, `t` and `I64`: 64 bits on x64.
    Wide64,
    /// `L`
    LongDouble,
}

impl Size {
    /// The bytes of an integer destination, and the width in bits of the
    /// type `strtol` or `strtoul` returns for this size.
    fn integer(self) -> Result<(usize, u32), ScanError> {
        match self {
            Size::Char => Ok((1, 32)),
            Size::Short => Ok((2, 32)),
            Size::Default | Size::Long => Ok((4, 32)),
            Size::LongLong | Size::Wide64 => Ok((8, 64)),
            Size::LongDouble => Err(ScanError::Unsupported),
        }
    }
}

struct Spec {
    suppress: bool,
    width: Option<u64>,
    size: Size,
    kind: u8,
    /// The scanset of `[`: which bytes it accepts.
    set: Option<Box<[bool; 256]>>,
}

fn parse_spec(format: &[u8], at: &mut usize) -> Result<Spec, ScanError> {
    let next = |at: usize| format.get(at).copied();
    let suppress = next(*at) == Some(b'*');
    if suppress {
        *at += 1;
    }
    let mut width = None;
    while let Some(digit) = next(*at).filter(u8::is_ascii_digit) {
        let value: u64 = width.unwrap_or(0);
        width = Some(
            value
                .saturating_mul(10)
                .saturating_add(u64::from(digit - b'0')),
        );
        *at += 1;
    }
    if width == Some(0) {
        return Err(ScanError::Unsupported);
    }
    let size = match (next(*at), next(*at + 1), next(*at + 2)) {
        (Some(b'h'), Some(b'h'), _) => (Size::Char, 2),
        (Some(b'h'), ..) => (Size::Short, 1),
        (Some(b'l'), Some(b'l'), _) => (Size::LongLong, 2),
        (Some(b'l'), ..) => (Size::Long, 1),
        (Some(b'j' | b'z' | b't'), ..) => (Size::Wide64, 1),
        (Some(b'I'), Some(b'6'), Some(b'4')) => (Size::Wide64, 3),
        // `I` and `I32` are not on Microsoft's scanf pages.
        (Some(b'I'), ..) => return Err(ScanError::Unsupported),
        (Some(b'L'), ..) => (Size::LongDouble, 1),
        _ => (Size::Default, 0),
    };
    *at += size.1;
    let size = size.0;
    let kind = next(*at).ok_or(ScanError::Unsupported)?;
    *at += 1;
    let set = if kind == b'[' {
        Some(parse_scanset(format, at)?)
    } else {
        None
    };
    Ok(Spec {
        suppress,
        width,
        size,
        kind,
        set,
    })
}

/// The scanset after `[`, through its `]`. A `]` first, after an optional
/// `^`, is a member (ISO C). A `-` first or last is a member; between two
/// characters it is a range in either order: "Both %[a-z] and %[z-a] are
/// interpreted as equivalent" (Microsoft).
fn parse_scanset(format: &[u8], at: &mut usize) -> Result<Box<[bool; 256]>, ScanError> {
    let mut set = Box::new([false; 256]);
    let negate = format.get(*at) == Some(&b'^');
    if negate {
        *at += 1;
    }
    let mut first = true;
    // The last member, when it may start a range.
    let mut previous: Option<u8> = None;
    loop {
        let byte = *format.get(*at).ok_or(ScanError::Unsupported)?;
        if byte == b']' && !first {
            *at += 1;
            break;
        }
        let last = format.get(*at + 1) == Some(&b']');
        if byte == b'-' && !first && !last {
            let (Some(low), Some(&high)) = (previous, format.get(*at + 1)) else {
                // After a range, or before the end of the format: what that
                // means is not documented.
                return Err(ScanError::Unsupported);
            };
            let (low, high) = (low.min(high), low.max(high));
            for member in low..=high {
                set[usize::from(member)] = true;
            }
            previous = None;
            *at += 2;
        } else {
            set[usize::from(byte)] = true;
            previous = Some(byte);
            *at += 1;
        }
        first = false;
    }
    if negate {
        for member in set.iter_mut() {
            *member = !*member;
        }
    }
    Ok(set)
}

/// What a successful directive did.
struct Done {
    /// A conversion completed, which `%%` and `%n` are not.
    conversion: bool,
    /// It assigned an item that the result counts.
    counted: bool,
}

const CONVERTED: Done = Done {
    conversion: true,
    counted: true,
};
/// A conversion with `*`: it completes and assigns nothing.
const UNCOUNTED: Done = Done {
    conversion: true,
    counted: false,
};
/// `%%` and `%n`, which convert nothing.
const NO_CONVERSION: Done = Done {
    conversion: false,
    counted: false,
};

/// Run `format` over the input. Items are assigned through `target` as
/// their conversions complete.
fn scan_source<S: Source, T: Target>(
    format: &[u8],
    source: &mut S,
    target: &mut T,
    secure: bool,
) -> Result<Scanned, ScanError> {
    let mut reader = Reader {
        source,
        consumed: 0,
        met_end: false,
    };
    let mut assigned = 0i32;
    let mut converted = false;
    let mut at = 0;
    let failure = loop {
        let Some(&byte) = format.get(at) else {
            break None;
        };
        if is_space(byte) {
            while format.get(at).copied().is_some_and(is_space) {
                at += 1;
            }
            reader.skip_space()?;
            continue;
        }
        at += 1;
        if byte != b'%' {
            match reader.peek()? {
                None => break Some(Failure::Input),
                Some(next) if next == byte => reader.take(),
                Some(_) => break Some(Failure::Matching),
            }
            continue;
        }
        let spec = parse_spec(format, &mut at)?;
        match convert(&mut reader, target, &spec, secure)? {
            Ok(done) => {
                converted |= done.conversion;
                if done.counted {
                    assigned += 1;
                }
            }
            Err(failure) => break Some(failure),
        }
    };
    let result = match failure {
        Some(Failure::Input) if !converted => EOF,
        _ => assigned,
    };
    Ok(Scanned {
        result,
        consumed: reader.consumed,
        met_end: reader.met_end,
    })
}

/// The destination of a character conversion, and its size in the secure
/// forms, which follows the pointer as an `unsigned` ("The size parameter is
/// of type unsigned, not size_t").
fn character_destination<T: Target>(
    target: &mut T,
    secure: bool,
) -> Result<(u64, Option<u64>), ScanError> {
    let address = target.argument()?;
    let size = if secure {
        Some(target.argument()? & 0xFFFF_FFFF)
    } else {
        None
    };
    Ok((address, size))
}

fn convert<S: Source, T: Target>(
    reader: &mut Reader<'_, S>,
    target: &mut T,
    spec: &Spec,
    secure: bool,
) -> Result<Result<Done, Failure>, ScanError> {
    match spec.kind {
        b'%' => {
            // "The complete conversion specification shall be %%."
            if spec.suppress || spec.width.is_some() || spec.size != Size::Default {
                return Err(ScanError::Unsupported);
            }
            reader.skip_space()?;
            Ok(match reader.peek()? {
                None => Err(Failure::Input),
                Some(b'%') => {
                    reader.take();
                    Ok(NO_CONVERSION)
                }
                Some(_) => Err(Failure::Matching),
            })
        }
        b'n' => {
            if spec.suppress || spec.width.is_some() {
                return Err(ScanError::Unsupported);
            }
            let (bytes, _) = spec.size.integer()?;
            let value = signed_bits(false, Some(reader.consumed), bytes)?;
            let address = target.argument()?;
            target.store(address, value.to_le_bytes()[..bytes].to_vec());
            Ok(Ok(NO_CONVERSION))
        }
        b'c' | b'C' | b's' | b'S' | b'[' => characters(reader, target, spec, secure),
        b'd' | b'i' | b'u' | b'o' | b'x' | b'X' | b'p' => integer(reader, target, spec),
        b'a' | b'A' | b'e' | b'E' | b'f' | b'F' | b'g' | b'G' => floating(reader, target, spec),
        _ => Err(ScanError::Unsupported),
    }
}

fn characters<S: Source, T: Target>(
    reader: &mut Reader<'_, S>,
    target: &mut T,
    spec: &Spec,
    secure: bool,
) -> Result<Result<Done, Failure>, ScanError> {
    // The case supplies the default width, while h or l overrides it.
    let wide = match spec.size {
        Size::Default => matches!(spec.kind, b'C' | b'S'),
        Size::Short => false,
        Size::Long => true,
        _ => return Err(ScanError::Unsupported),
    };
    let kind = spec.kind.to_ascii_lowercase();
    let destination = if spec.suppress {
        None
    } else {
        Some(character_destination(target, secure)?)
    };
    let mut bytes = Vec::new();
    let mut collect = |byte: u8| {
        // This is the basic C-locale range accepted by the CRT mbrtowc
        // service. Other locales and non-ASCII wide conversions are refused.
        if wide && !byte.is_ascii() {
            return Err(ScanError::Unsupported);
        }
        if destination.is_some() {
            bytes.push(byte);
        }
        Ok(())
    };
    let terminated = kind != b'c';
    match kind {
        b'c' => {
            // "The width indicates the exact number of characters", one by
            // default, with no terminator.
            let width = spec.width.unwrap_or(1);
            if let Some((_, Some(size))) = destination
                && width > size
            {
                return Err(ScanError::Unsupported);
            }
            let mut field = reader.field(Some(width));
            while let Some(byte) = field.take_if(|_| true)? {
                collect(byte)?;
            }
            if field.length < width {
                return Ok(Err(field.failure()));
            }
        }
        b's' => {
            reader.skip_space()?;
            let mut field = reader.field(spec.width);
            while let Some(byte) = field.take_if(|byte| !is_space(byte))? {
                collect(byte)?;
            }
            if field.length == 0 {
                return Ok(Err(field.failure()));
            }
        }
        _ => {
            let set = spec.set.as_deref().expect("a scanset");
            let mut field = reader.field(spec.width);
            while let Some(byte) = field.take_if(|byte| set[usize::from(byte)])? {
                collect(byte)?;
            }
            if field.length == 0 {
                return Ok(Err(field.failure()));
            }
        }
    }
    let Some((address, size)) = destination else {
        return Ok(Ok(UNCOUNTED));
    };
    if terminated {
        bytes.push(0);
    }
    if size.is_some_and(|size| bytes.len() as u64 > size) {
        return Err(ScanError::Unsupported);
    }
    if wide {
        let wide_bytes = bytes
            .into_iter()
            .flat_map(|byte| u16::from(byte).to_le_bytes())
            .collect();
        target.store(address, wide_bytes);
    } else {
        target.store(address, bytes);
    }
    Ok(Ok(CONVERTED))
}

fn digit_value(byte: u8) -> Option<u32> {
    char::from(byte).to_digit(16)
}

/// Read an integer item in `base`, 0 for the prefix rule of `%i`. The sign
/// and the magnitude, `None` when it exceeds 64 bits.
fn integer_item<S: Source>(
    field: &mut Field<'_, '_, S>,
    base: u32,
    signed_input: bool,
) -> Result<Result<(bool, Option<u64>), Failure>, ScanError> {
    let mut negative = false;
    if signed_input && let Some(sign) = field.take_if(|byte| byte == b'+' || byte == b'-')? {
        negative = sign == b'-';
    }
    let mut base = base;
    let mut digits = false;
    if base == 16 || base == 0 {
        if field.take_if(|byte| byte == b'0')?.is_some() {
            digits = true;
            if field
                .take_if(|byte| byte == b'x' || byte == b'X')?
                .is_some()
            {
                // `0x` is only a prefix: digits must follow.
                base = 16;
                digits = false;
            } else if base == 0 {
                base = 8;
            }
        } else if base == 0 {
            base = 10;
        }
    }
    let mut magnitude = Some(0u64);
    while let Some(byte) =
        field.take_if(|byte| digit_value(byte).is_some_and(|value| value < base))?
    {
        let value = u64::from(digit_value(byte).expect("a digit"));
        digits = true;
        magnitude = magnitude
            .and_then(|magnitude| magnitude.checked_mul(u64::from(base)))
            .and_then(|magnitude| magnitude.checked_add(value));
    }
    if !digits {
        return Ok(Err(field.failure()));
    }
    Ok(Ok((negative, magnitude)))
}

/// The bits of a signed value in `bytes` bytes, or none when it does not
/// fit.
fn signed_bits(negative: bool, magnitude: Option<u64>, bytes: usize) -> Result<u64, ScanError> {
    let magnitude = i128::from(magnitude.ok_or(ScanError::Unsupported)?);
    let value = if negative { -magnitude } else { magnitude };
    let bits = 8 * bytes as u32;
    let (low, high) = (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1);
    if !(low..=high).contains(&value) {
        return Err(ScanError::Unsupported);
    }
    Ok(value as u64)
}

/// The bits of an unsigned conversion: the magnitude must fit the type
/// `strtoul` or `strtoull` returns, `width` bits, a negative input is
/// negated in it, and the result must fit the destination.
fn unsigned_bits(
    negative: bool,
    magnitude: Option<u64>,
    bytes: usize,
    width: u32,
) -> Result<u64, ScanError> {
    let magnitude = magnitude.ok_or(ScanError::Unsupported)?;
    let mask = if width == 64 {
        u64::MAX
    } else {
        (1u64 << width) - 1
    };
    if magnitude > mask {
        return Err(ScanError::Unsupported);
    }
    let value = if negative {
        magnitude.wrapping_neg() & mask
    } else {
        magnitude
    };
    if bytes < 8 && value >> (8 * bytes) != 0 {
        return Err(ScanError::Unsupported);
    }
    Ok(value)
}

fn integer<S: Source, T: Target>(
    reader: &mut Reader<'_, S>,
    target: &mut T,
    spec: &Spec,
) -> Result<Result<Done, Failure>, ScanError> {
    let (base, signed, signed_input) = match spec.kind {
        b'd' => (10, true, true),
        b'i' => (0, true, true),
        b'u' => (10, false, true),
        b'o' => (8, false, true),
        b'x' | b'X' => (16, false, true),
        _ => {
            if spec.size != Size::Default {
                return Err(ScanError::Unsupported);
            }
            (16, false, false)
        }
    };
    let (bytes, width) = if spec.kind == b'p' {
        (8, 64)
    } else {
        spec.size.integer()?
    };
    reader.skip_space()?;
    let mut field = reader.field(spec.width);
    let (negative, magnitude) = match integer_item(&mut field, base, signed_input)? {
        Ok(item) => item,
        Err(failure) => return Ok(Err(failure)),
    };
    if spec.suppress {
        return Ok(Ok(UNCOUNTED));
    }
    let value = if signed {
        signed_bits(negative, magnitude, bytes)?
    } else {
        unsigned_bits(negative, magnitude, bytes, width)?
    };
    let address = target.argument()?;
    target.store(address, value.to_le_bytes()[..bytes].to_vec());
    Ok(Ok(CONVERTED))
}

enum FloatItem {
    /// The decimal text without its sign, in the grammar Rust's parser takes.
    Decimal(Vec<u8>),
    Hexadecimal {
        digits: Vec<u8>,
        fraction_digits: usize,
        exponent: i64,
    },
    Infinity,
    NotANumber,
}

/// Read the subject sequence of `strtod`: the sign, and what follows it.
fn float_item<S: Source>(
    field: &mut Field<'_, '_, S>,
) -> Result<Result<(bool, FloatItem), Failure>, ScanError> {
    let negative = field.take_if(|byte| byte == b'+' || byte == b'-')? == Some(b'-');
    match field.peek()? {
        Some(b'i' | b'I') => {
            if !field.word(b"inf")? {
                return Ok(Err(Failure::Matching));
            }
            if field
                .peek()?
                .is_some_and(|byte| byte.eq_ignore_ascii_case(&b'i'))
                && !field.word(b"inity")?
            {
                return Ok(Err(Failure::Matching));
            }
            return Ok(Ok((negative, FloatItem::Infinity)));
        }
        Some(b'n' | b'N') => {
            if !field.word(b"nan")? {
                return Ok(Err(Failure::Matching));
            }
            if field.take_if(|byte| byte == b'(')?.is_some() {
                while field
                    .take_if(|byte| byte.is_ascii_alphanumeric() || byte == b'_')?
                    .is_some()
                {}
                if field.take_if(|byte| byte == b')')?.is_none() {
                    return Ok(Err(Failure::Matching));
                }
            }
            return Ok(Ok((negative, FloatItem::NotANumber)));
        }
        _ => {}
    }
    let mut text = Vec::new();
    let mut digits = 0usize;
    if field.take_if(|byte| byte == b'0')?.is_some() {
        if field
            .take_if(|byte| byte == b'x' || byte == b'X')?
            .is_some()
        {
            return hexadecimal_item(field).map(|item| item.map(|item| (negative, item)));
        }
        text.push(b'0');
        digits = 1;
    }
    while let Some(byte) = field.take_if(|byte| byte.is_ascii_digit())? {
        text.push(byte);
        digits += 1;
    }
    if field.take_if(|byte| byte == b'.')?.is_some() {
        text.push(b'.');
        while let Some(byte) = field.take_if(|byte| byte.is_ascii_digit())? {
            text.push(byte);
            digits += 1;
        }
    }
    if digits == 0 {
        return Ok(Err(field.failure()));
    }
    if field
        .take_if(|byte| byte == b'e' || byte == b'E')?
        .is_some()
    {
        text.push(b'e');
        if let Some(sign) = field.take_if(|byte| byte == b'+' || byte == b'-')? {
            text.push(sign);
        }
        let mut exponent_digits = 0;
        while let Some(byte) = field.take_if(|byte| byte.is_ascii_digit())? {
            text.push(byte);
            exponent_digits += 1;
        }
        if exponent_digits == 0 {
            return Ok(Err(Failure::Matching));
        }
    }
    Ok(Ok((negative, FloatItem::Decimal(text))))
}

/// The rest of a hexadecimal subject sequence, after its `0x`.
fn hexadecimal_item<S: Source>(
    field: &mut Field<'_, '_, S>,
) -> Result<Result<FloatItem, Failure>, ScanError> {
    let mut digits = Vec::new();
    let mut fraction_digits = 0;
    while let Some(byte) = field.take_if(|byte| byte.is_ascii_hexdigit())? {
        digits.push(digit_value(byte).expect("a digit") as u8);
    }
    if field.take_if(|byte| byte == b'.')?.is_some() {
        while let Some(byte) = field.take_if(|byte| byte.is_ascii_hexdigit())? {
            digits.push(digit_value(byte).expect("a digit") as u8);
            fraction_digits += 1;
        }
    }
    if digits.is_empty() {
        return Ok(Err(Failure::Matching));
    }
    let mut exponent = 0i64;
    if field
        .take_if(|byte| byte == b'p' || byte == b'P')?
        .is_some()
    {
        let negative = field.take_if(|byte| byte == b'+' || byte == b'-')? == Some(b'-');
        let mut exponent_digits = 0;
        while let Some(byte) = field.take_if(|byte| byte.is_ascii_digit())? {
            exponent = exponent
                .saturating_mul(10)
                .saturating_add(i64::from(byte - b'0'));
            exponent_digits += 1;
        }
        if exponent_digits == 0 {
            return Ok(Err(Failure::Matching));
        }
        // Far beyond any exponent a double has, and far from overflow.
        exponent = exponent.min(1 << 40);
        if negative {
            exponent = -exponent;
        }
    }
    Ok(Ok(FloatItem::Hexadecimal {
        digits,
        fraction_digits,
        exponent,
    }))
}

fn floating<S: Source, T: Target>(
    reader: &mut Reader<'_, S>,
    target: &mut T,
    spec: &Spec,
) -> Result<Result<Done, Failure>, ScanError> {
    let (format, bytes) = match spec.size {
        Size::Default => (BINARY32, 4),
        Size::Long | Size::LongDouble => (BINARY64, 8),
        _ => return Err(ScanError::Unsupported),
    };
    reader.skip_space()?;
    let mut field = reader.field(spec.width);
    let (negative, item) = match float_item(&mut field)? {
        Ok(item) => item,
        Err(failure) => return Ok(Err(failure)),
    };
    if spec.suppress {
        return Ok(Ok(UNCOUNTED));
    }
    let magnitude = match item {
        FloatItem::Infinity => format.infinity(),
        FloatItem::NotANumber => format.nan(),
        FloatItem::Hexadecimal {
            digits,
            fraction_digits,
            exponent,
        } => hexadecimal_bits(&digits, fraction_digits, exponent, format),
        FloatItem::Decimal(text) => {
            let text = std::str::from_utf8(&text).expect("ASCII digits");
            // Rust's parser rounds correctly to the type it is asked for;
            // parsing a float directly avoids rounding twice.
            if bytes == 4 {
                u64::from(
                    text.parse::<f32>()
                        .expect("a decimal subject sequence")
                        .to_bits(),
                )
            } else {
                text.parse::<f64>()
                    .expect("a decimal subject sequence")
                    .to_bits()
            }
        }
    };
    let value = if negative {
        magnitude | format.sign()
    } else {
        magnitude
    };
    let address = target.argument()?;
    target.store(address, value.to_le_bytes()[..bytes].to_vec());
    Ok(Ok(CONVERTED))
}

include!("crt_scan_parts/adapters.rs");

include!("crt_scan_parts/tests.rs");
