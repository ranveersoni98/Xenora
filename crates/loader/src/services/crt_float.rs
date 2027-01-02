// SPDX-License-Identifier: GPL-3.0-or-later

//! Correctly rounded binary floating-point conversion helpers and the narrow
//! Universal CRT `strtod` import.
//!
//! The service implements the C-locale `strtod` contract for narrow strings:
//! leading white space, a sign, decimal and hexadecimal numbers, `INF` and
//! `NAN`, exact input consumption, the end pointer, and the AMD64 floating
//! result in XMM0. Decimal conversion uses Rust's correctly rounded parser;
//! hexadecimal conversion rounds exact input bits to nearest, ties to even.
//! A nonzero number that rounds to zero or infinity reports `ERANGE`. The
//! NaN sequence fixes the spelling that is consumed, but its payload is not
//! specified by the C contract; the service answers the same default quiet
//! NaN as the formatted scanner, with the input sign.
//!
//! This is only the narrow, current-locale form. `_strtod_l`, `wcstod` and
//! `_wcstod_l`, non-C radix characters and the invalid-parameter callback a
//! null string invokes on Windows remain outside the implementation, which is
//! why the binding is Partial.

use super::crt::{EINVAL, UCRT, set_errno};
use super::crt_files::ERANGE;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, SharedMemory};
use crate::runtime::{Float64, Return};

const CONVERT_API: &str = "api-ms-win-crt-convert-l1-1-0.dll";
/// The longest input string, excluding its terminator. A numeric string can
/// be large, but it is not unbounded host work.
const MAX_INPUT: u64 = 1 << 20;
/// Far beyond either binary64 exponent limit, small enough for exact scaling.
const EXPONENT_CAP: i64 = 1 << 40;
const SIGN64: u64 = 1 << 63;
const INFINITY64: u64 = 0x7FF0_0000_0000_0000;
const QUIET_NAN64: u64 = 0x7FF8_0000_0000_0000;

/// A binary floating-point format of IEEE 754: its width, its precision in
/// bits, counting the implicit one, and its exponent range.
#[derive(Clone, Copy)]
pub(super) struct Binary {
    width: u32,
    precision: i64,
    min_exponent: i64,
    max_exponent: i64,
}

pub(super) const BINARY32: Binary = Binary {
    width: 32,
    precision: 24,
    min_exponent: -126,
    max_exponent: 127,
};
pub(super) const BINARY64: Binary = Binary {
    width: 64,
    precision: 53,
    min_exponent: -1022,
    max_exponent: 1023,
};

impl Binary {
    pub(super) fn sign(self) -> u64 {
        1 << (self.width - 1)
    }

    pub(super) fn infinity(self) -> u64 {
        ((2 * self.max_exponent + 1) as u64) << (self.precision - 1)
    }

    /// The default quiet NaN: all exponent bits and the top fraction bit.
    pub(super) fn nan(self) -> u64 {
        self.infinity() | 1 << (self.precision - 2)
    }
}

/// The bits of `digits` (hexadecimal digit values) with the last
/// `fraction_digits` after the point, times two to the `exponent`, rounded
/// to nearest with ties to even.
pub(super) fn hexadecimal_bits(
    digits: &[u8],
    fraction_digits: usize,
    exponent: i64,
    format: Binary,
) -> u64 {
    let Some(first) = digits.iter().position(|&digit| digit != 0) else {
        return 0;
    };
    let significant = &digits[first..];
    let kept = significant.len().min(16);
    let mut mantissa = 0u64;
    for &digit in &significant[..kept] {
        mantissa = mantissa << 4 | u64::from(digit);
    }
    // The digits that did not fit only matter as a sticky bit below the
    // last kept one.
    let sticky = significant[kept..].iter().any(|&digit| digit != 0);
    let dropped = (significant.len() - kept) as i64;
    // The value is mantissa * 2^scale.
    let scale = exponent
        .saturating_sub(4 * fraction_digits as i64)
        .saturating_add(4 * dropped);
    let zeros = mantissa.leading_zeros();
    let mantissa = mantissa << zeros;
    // With the top bit at 63, the unbiased exponent of the leading one.
    let leading = scale.saturating_sub(i64::from(zeros)).saturating_add(63);
    if leading > format.max_exponent {
        return format.infinity();
    }
    let below = format.min_exponent.saturating_sub(leading).max(0);
    let exponent = leading.max(format.min_exponent);
    let shift = (64 - format.precision).saturating_add(below);
    if shift > 64 {
        // Less than half the smallest subnormal.
        return 0;
    }
    let wide = u128::from(mantissa);
    let quotient = (wide >> shift) as u64;
    let rest = wide & ((1u128 << shift) - 1);
    let half = 1u128 << (shift - 1);
    let up = rest > half || (rest == half && (sticky || quotient & 1 == 1));
    let bias = format.max_exponent;
    // Adding the rounded significand, implicit one included, carries into
    // the exponent field when rounding overflows it, up to infinity.
    (((exponent + bias - 1) as u64) << (format.precision - 1)) + quotient + u64::from(up)
}

#[derive(Debug)]
enum Subject<'a> {
    Decimal {
        text: &'a [u8],
        nonzero: bool,
    },
    Hexadecimal {
        digits: Vec<u8>,
        fraction_digits: usize,
        exponent: i64,
        nonzero: bool,
    },
    Infinity,
    NotANumber,
}

#[derive(Debug)]
struct Parsed<'a> {
    negative: bool,
    /// Index just after the subject sequence. White space before it is part
    /// of the consumed input; no character after the number is consumed.
    end: usize,
    subject: Subject<'a>,
}

fn c_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r')
}

fn starts_with_ascii_case(bytes: &[u8], at: usize, word: &[u8]) -> bool {
    bytes.len().saturating_sub(at) >= word.len()
        && bytes[at..at + word.len()]
            .iter()
            .zip(word)
            .all(|(&input, &expected)| input.eq_ignore_ascii_case(&expected))
}

fn hexadecimal_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Scan an exponent after its `e`/`p` marker. A marker not followed by at
/// least one decimal digit is not part of the subject sequence.
fn scan_exponent(bytes: &[u8], marker: usize) -> Option<(usize, i64)> {
    let mut at = marker + 1;
    let negative = match bytes.get(at) {
        Some(b'-') => {
            at += 1;
            true
        }
        Some(b'+') => {
            at += 1;
            false
        }
        _ => false,
    };
    let first_digit = at;
    let mut magnitude = 0i64;
    while let Some(byte) = bytes.get(at)
        && byte.is_ascii_digit()
    {
        magnitude = magnitude
            .saturating_mul(10)
            .saturating_add(i64::from(byte - b'0'))
            .min(EXPONENT_CAP);
        at += 1;
    }
    if at == first_digit {
        return None;
    }
    Some((at, if negative { -magnitude } else { magnitude }))
}

/// Scan a hexadecimal number. `start` is the leading zero of its `0x` prefix.
fn scan_hexadecimal<'a>(bytes: &[u8], start: usize) -> Option<(usize, Subject<'a>)> {
    let mut at = start + 2;
    let mut digits = Vec::new();
    let mut nonzero = false;
    while let Some(digit) = bytes.get(at).copied().and_then(hexadecimal_digit) {
        nonzero |= digit != 0;
        digits.push(digit);
        at += 1;
    }
    let mut fraction_digits = 0;
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        while let Some(digit) = bytes.get(at).copied().and_then(hexadecimal_digit) {
            nonzero |= digit != 0;
            digits.push(digit);
            fraction_digits += 1;
            at += 1;
        }
    }
    if digits.is_empty() {
        // Without a hexadecimal digit either side of the point, the prefix is
        // not part of a hexadecimal subject. Decimal scanning will take the
        // initial zero and leave the `x` unread.
        return None;
    }

    let mantissa_end = at;
    let mut end = mantissa_end;
    let mut exponent = 0;
    if matches!(bytes.get(at), Some(b'p' | b'P'))
        && let Some((exponent_end, value)) = scan_exponent(bytes, at)
    {
        end = exponent_end;
        exponent = value;
    }
    Some((
        end,
        Subject::Hexadecimal {
            digits,
            fraction_digits,
            exponent,
            nonzero,
        },
    ))
}

/// Scan a decimal number, or the hexadecimal form when a valid `0x` mantissa
/// follows. Malformed exponents roll back to the end of the mantissa.
fn scan_number<'a>(bytes: &'a [u8], start: usize) -> Option<(usize, Subject<'a>)> {
    if bytes.get(start) == Some(&b'0')
        && matches!(bytes.get(start + 1), Some(b'x' | b'X'))
        && let Some(hexadecimal) = scan_hexadecimal(bytes, start)
    {
        return Some(hexadecimal);
    }

    let mut at = start;
    let mut digits = 0usize;
    let mut nonzero = false;
    while let Some(byte) = bytes.get(at)
        && byte.is_ascii_digit()
    {
        nonzero |= *byte != b'0';
        digits += 1;
        at += 1;
    }
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        while let Some(byte) = bytes.get(at)
            && byte.is_ascii_digit()
        {
            nonzero |= *byte != b'0';
            digits += 1;
            at += 1;
        }
    }
    if digits == 0 {
        return None;
    }

    let mantissa_end = at;
    let mut end = mantissa_end;
    if matches!(bytes.get(at), Some(b'e' | b'E'))
        && let Some((exponent_end, _)) = scan_exponent(bytes, at)
    {
        end = exponent_end;
    }
    Some((
        end,
        Subject::Decimal {
            text: &bytes[start..end],
            nonzero,
        },
    ))
}

/// Decompose a NUL-terminated input copy into a sign and one subject
/// sequence. The returned end is relative to the start of the whole string.
fn scan(bytes: &[u8]) -> Option<Parsed<'_>> {
    let mut at = 0;
    while bytes.get(at).is_some_and(|&byte| c_space(byte)) {
        at += 1;
    }
    let negative = match bytes.get(at) {
        Some(b'-') => {
            at += 1;
            true
        }
        Some(b'+') => {
            at += 1;
            false
        }
        _ => false,
    };
    let start = at;

    if starts_with_ascii_case(bytes, start, b"inf") {
        let mut end = start + 3;
        if starts_with_ascii_case(bytes, start + 3, b"inity") {
            end = start + 8;
        }
        return Some(Parsed {
            negative,
            end,
            subject: Subject::Infinity,
        });
    }

    if starts_with_ascii_case(bytes, start, b"nan") {
        let mut end = start + 3;
        if bytes.get(end) == Some(&b'(') {
            let mut close = end + 1;
            while bytes
                .get(close)
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            {
                close += 1;
            }
            if bytes.get(close) == Some(&b')') {
                end = close + 1;
            }
        }
        return Some(Parsed {
            negative,
            end,
            subject: Subject::NotANumber,
        });
    }

    scan_number(bytes, start).map(|(end, subject)| Parsed {
        negative,
        end,
        subject,
    })
}

/// Convert the subject sequence. The boolean result is true exactly for the
/// documented range cases this service reports: a nonzero finite input whose
/// correctly rounded binary64 result is zero or infinity.
fn convert(parsed: &Parsed<'_>) -> (u64, bool) {
    let (magnitude, finite_nonzero) = match &parsed.subject {
        Subject::Infinity => (INFINITY64, false),
        Subject::NotANumber => (QUIET_NAN64, false),
        Subject::Decimal { text, nonzero } => {
            let text = std::str::from_utf8(text).expect("decimal subject is ASCII");
            (
                text.parse::<f64>()
                    .expect("a decimal subject sequence")
                    .to_bits(),
                *nonzero,
            )
        }
        Subject::Hexadecimal {
            digits,
            fraction_digits,
            exponent,
            nonzero,
        } => (
            hexadecimal_bits(digits, *fraction_digits, *exponent, BINARY64),
            *nonzero,
        ),
    };
    let range = finite_nonzero && (magnitude == 0 || magnitude == INFINITY64);
    let signed = if parsed.negative {
        magnitude | SIGN64
    } else {
        magnitude
    };
    (signed, range)
}

/// Copy a NUL-terminated narrow string, requiring the terminator inside the
/// documented input bound. The terminator itself is not part of the copy.
fn read_input(
    read: impl Fn(u64) -> Result<u8, MemoryError>,
    address: u64,
) -> Result<Vec<u8>, ExitReason> {
    let mut bytes = Vec::new();
    for offset in 0..=MAX_INPUT {
        let at = address
            .checked_add(offset)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        match read(at).map_err(ExitReason::MemoryFault)? {
            0 => return Ok(bytes),
            byte if offset < MAX_INPUT => bytes.push(byte),
            _ => return Err(ExitReason::IllegalInstruction(0xFE)),
        }
    }
    unreachable!("the inclusive bound either finds the terminator or refuses the input")
}

struct Conversion {
    bits: u64,
    stop: u64,
    errno: Option<u32>,
}

fn prepare_strtod(
    read: impl Fn(u64) -> Result<u8, MemoryError>,
    source: u64,
) -> Result<Conversion, ExitReason> {
    if source == 0 {
        return Ok(Conversion {
            bits: 0,
            stop: 0,
            errno: Some(EINVAL),
        });
    }
    let bytes = read_input(read, source)?;
    let Some(parsed) = scan(&bytes) else {
        return Ok(Conversion {
            bits: 0,
            stop: source,
            errno: None,
        });
    };
    let stop = source
        .checked_add(parsed.end as u64)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    let (bits, range) = convert(&parsed);
    Ok(Conversion {
        bits,
        stop,
        errno: range.then_some(ERANGE),
    })
}

fn shared_strtod(
    memory: &SharedMemory<'_>,
    source: u64,
    end_pointer: u64,
) -> Result<u64, ExitReason> {
    let result = prepare_strtod(
        |at| {
            let mut byte = [0];
            memory.read_bytes(at, &mut byte)?;
            Ok(byte[0])
        },
        source,
    )?;
    // The per-thread errno slot can require a new mapping. Request dispatch's
    // exclusive retry before touching endptr, which may alias the input.
    if result.errno.is_some() {
        return Err(ExitReason::MemoryFault(MemoryError::PermissionViolation {
            address: source,
            required: "dense-shared",
        }));
    }
    if end_pointer != 0 {
        memory
            .write_u64(end_pointer, result.stop)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(result.bits)
}

fn private_wcstod_bits(
    memory: &mut GuestMemory,
    teb: u64,
    source: u64,
    end: u64,
) -> Result<u64, ExitReason> {
    if source == 0 {
        if end != 0 {
            memory.write_u64(end, 0).map_err(ExitReason::MemoryFault)?;
        }
        super::phoenix_private_crt::set_errno(memory, teb, EINVAL)?;
        return Ok(0);
    }
    let mut bytes = Vec::new();
    let mut complete = false;
    for i in 0..MAX_INPUT {
        let at = source
            .checked_add(i * 2)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let value = memory.read_u16(at).map_err(ExitReason::MemoryFault)?;
        if value == 0 || value > 127 {
            complete = true;
            break;
        }
        bytes.push(value as u8);
    }
    if !complete {
        return Err(ExitReason::IllegalInstruction(0xfe));
    }
    let parsed = scan(&bytes);
    if end != 0 {
        let consumed = parsed.as_ref().map_or(0, |p| p.end) as u64;
        let stop = source
            .checked_add(consumed * 2)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        memory
            .write_u64(end, stop)
            .map_err(ExitReason::MemoryFault)?;
    }
    let Some(parsed) = parsed else {
        return Ok(0);
    };
    let (bits, range) = convert(&parsed);
    if range {
        super::phoenix_private_crt::set_errno(memory, teb, ERANGE)?;
    }
    Ok(bits)
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        "api-ms-win-crt-private-l1-1-0.dll",
        "_o_wcstod",
        ServiceStatus::Partial,
        |args, cpu, memory| {
            let bits = private_wcstod_bits(memory, cpu.gs_base, args.rcx, args.rdx)?;
            Ok(Float64(bits).place(cpu))
        },
    );
    registry.register_with_status(
        UCRT,
        "strtod",
        ServiceStatus::Partial,
        |args, cpu, memory| {
            let result = prepare_strtod(|at| memory.read_u8(at), args.rcx)?;
            if args.rdx != 0 {
                memory
                    .write_u64(args.rdx, result.stop)
                    .map_err(ExitReason::MemoryFault)?;
            }
            if let Some(error) = result.errno {
                set_errno(memory, cpu.gs_base, error)?;
            }
            Ok(Float64(result.bits).place(cpu))
        },
    );
    registry.set_shared_handler(UCRT, "strtod", |args, cpu, memory| {
        let bits = shared_strtod(memory, args.rcx, args.rdx)?;
        Ok(Float64(bits).place(cpu))
    });
    registry.alias(CONVERT_API, UCRT, "strtod");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn converted(text: &str) -> (u64, bool, usize) {
        let parsed = scan(text.as_bytes()).expect(text);
        let (bits, range) = convert(&parsed);
        (bits, range, parsed.end)
    }

    #[test]
    fn decimal_input_consumption_and_bits_are_exact() {
        let text = " \t\n\x0b\x0c\r-12.375e1!";
        assert_eq!(
            converted(text),
            (0xC05E_F000_0000_0000, false, text.len() - 1)
        );
        for (text, bits, end) in [
            ("1e+!", 0x3FF0_0000_0000_0000, 1),
            ("1.5e", 0x3FF8_0000_0000_0000, 3),
            (".5x", 0x3FE0_0000_0000_0000, 2),
            ("4.x", 0x4010_0000_0000_0000, 2),
        ] {
            assert_eq!(converted(text), (bits, false, end), "{text}");
        }
    }

    #[test]
    fn decimal_rounding_is_correct_at_hand_derived_boundaries() {
        // 2^53 + 1 rounds down to 2^53, nearest-even.
        assert_eq!(
            converted("9007199254740993"),
            (0x4340_0000_0000_0000, false, 16)
        );
        // The decimal halfway region between the largest subnormal and the
        // smallest normal: these two spellings land on opposite sides.
        assert_eq!(
            converted("2.2250738585072011e-308"),
            (0x000F_FFFF_FFFF_FFFF, false, 23)
        );
        assert_eq!(
            converted("2.2250738585072012e-308"),
            (0x0010_0000_0000_0000, false, 23)
        );
    }

    #[test]
    fn hexadecimal_input_consumption_and_bits_are_exact() {
        let text = "+0x1.8p+2!";
        assert_eq!(
            converted(text),
            (0x4018_0000_0000_0000, false, text.len() - 1)
        );
        for (text, bits, end) in [
            ("0x1a!", 0x403A_0000_0000_0000, 4),
            ("0x.8", 0x3FE0_0000_0000_0000, 4),
            ("0x1p+!", 0x3FF0_0000_0000_0000, 3),
            ("0x!", 0, 1),
        ] {
            assert_eq!(converted(text), (bits, false, end), "{text}");
        }
    }

    #[test]
    fn hexadecimal_rounding_is_nearest_ties_to_even() {
        // Exactly half an ulp above 1.0 ties down to the even 1.0.
        assert_eq!(
            converted("0x1.00000000000008p0"),
            (0x3FF0_0000_0000_0000, false, 20)
        );
        // One sticky bit above that tie rounds up.
        assert_eq!(
            converted("0x1.00000000000008001p0"),
            (0x3FF0_0000_0000_0001, false, 23)
        );
        // The tie above the odd one-ulp value rounds up to the even two-ulps value.
        assert_eq!(
            converted("0x1.00000000000018p0"),
            (0x3FF0_0000_0000_0002, false, 20)
        );
    }

    #[test]
    fn infinity_nan_and_no_conversion_follow_the_subject_rules() {
        assert_eq!(converted("-INFINITYx"), (0xFFF0_0000_0000_0000, false, 9));
        // `infin` is the complete three-letter INF subject plus final `in`.
        assert_eq!(converted("infin"), (INFINITY64, false, 3));
        let (bits, range, end) = converted("-nan(abc_1)!");
        assert_eq!(bits, QUIET_NAN64 | SIGN64);
        assert!(!range);
        assert_eq!(end, 11);
        // An unterminated sequence is not consumed: NAN alone remains valid.
        assert_eq!(converted("nan(abc"), (QUIET_NAN64, false, 3));
        for text in ["", "  !", ".", "-", "+x"] {
            assert!(scan(text.as_bytes()).is_none(), "{text:?}");
        }
    }

    #[test]
    fn range_results_are_exact_zero_or_infinity_only() {
        assert_eq!(converted("1e309"), (INFINITY64, true, 5));
        assert_eq!(converted("1e-999"), (0, true, 6));
        assert_eq!(converted("-0e-999"), (SIGN64, false, 7));
        // The smallest subnormal is representable and is not a zero result.
        assert_eq!(converted("0x1p-1074"), (1, false, 9));
        // Half of it ties to zero, which is the underflow control.
        assert_eq!(converted("0x1p-1075"), (0, true, 9));
        assert_eq!(converted("0x1.8p1024"), (INFINITY64, true, 10));
    }
}
