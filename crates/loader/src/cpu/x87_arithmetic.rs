// SPDX-License-Identifier: GPL-3.0-or-later

//! Integer-only binary80 register arithmetic. The exponent stays at extended
//! precision even when FCW.PC selects 24 or 53 significand bits.
//!
//! References: Intel SDM vol. 1 §§4.8.3.5, 4.9.2, 8.5; AMD APM vol. 1
//! (24592 rev. 3.24) §§6.3.3–6.3.6, tables 6-7, 6-21 and 6-22.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binary80Error {
    ReservedPrecision,
    UnsupportedCase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArithmeticResult {
    pub value: Option<[u8; 10]>,
    pub exceptions: u16,
    /// C1 indicates an increment in magnitude relative to truncation.
    pub rounded_up: bool,
}

const INVALID: u16 = 1;
const DENORMAL: u16 = 2;
const ZERO_DIVIDE: u16 = 4;
const OVERFLOW: u16 = 8;
const UNDERFLOW: u16 = 16;
const PRECISION: u16 = 32;
const J: u64 = 1 << 63;
const QUIET: u64 = 1 << 62;
const BIAS: i32 = 16383;
const MIN_EXP: i32 = 1 - BIAS;
const MAX_EXP: i32 = BIAS;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Zero,
    Finite,
    Infinity,
    QuietNaN,
    SignalingNaN,
    Unsupported,
}

#[derive(Clone, Copy)]
struct Operand {
    sign: bool,
    sig: u64,
    exponent: i32,
    kind: Kind,
    denormal: bool,
}

impl Operand {
    fn decode(raw: [u8; 10]) -> Self {
        let sig = u64::from_le_bytes(raw[..8].try_into().expect("eight significand bytes"));
        let sign_exp = u16::from_le_bytes([raw[8], raw[9]]);
        let exp = sign_exp & 0x7fff;
        let kind = match (exp, sig) {
            (0, 0) => Kind::Zero,
            (0, _) => Kind::Finite,
            (_, sig) if sig & J == 0 => Kind::Unsupported,
            (0x7fff, J) => Kind::Infinity,
            (0x7fff, sig) if sig & QUIET != 0 => Kind::QuietNaN,
            (0x7fff, _) => Kind::SignalingNaN,
            _ => Kind::Finite,
        };
        // AMD APM §6.3.3.3 treats pseudo-denormals (exponent 0, J=1)
        // as exponent 1 while reporting DE, just like true denormal inputs.
        let denormal = exp == 0 && sig != 0;
        let mut operand = Self {
            sign: sign_exp & 0x8000 != 0,
            sig,
            exponent: i32::from(exp.max(1)) - BIAS,
            kind,
            denormal,
        };
        if kind == Kind::Finite {
            let shift = sig.leading_zeros();
            operand.sig <<= shift;
            operand.exponent -= shift as i32;
        }
        operand
    }

    fn is_nan(self) -> bool {
        matches!(self.kind, Kind::QuietNaN | Kind::SignalingNaN)
    }
}

fn encode(sign: bool, exponent: u16, sig: u64) -> [u8; 10] {
    let mut raw = [0; 10];
    raw[..8].copy_from_slice(&sig.to_le_bytes());
    raw[8..].copy_from_slice(&(exponent | ((sign as u16) << 15)).to_le_bytes());
    raw
}

fn result(value: [u8; 10], exceptions: u16, rounded_up: bool) -> ArithmeticResult {
    ArithmeticResult {
        value: Some(value),
        exceptions,
        rounded_up,
    }
}

fn pre_exception(value: [u8; 10], exception: u16, control: u16) -> ArithmeticResult {
    ArithmeticResult {
        value: if control & exception != 0 {
            Some(value)
        } else {
            None
        },
        exceptions: exception,
        rounded_up: false,
    }
}

fn invalid(control: u16) -> ArithmeticResult {
    pre_exception(encode(true, 0x7fff, J | QUIET), INVALID, control)
}

fn nan(left: Operand, right: Operand, control: u16) -> Result<ArithmeticResult, Binary80Error> {
    let signaling = left.kind == Kind::SignalingNaN || right.kind == Kind::SignalingNaN;
    if signaling && control & INVALID == 0 {
        return Ok(invalid(control));
    }
    let selected = match (left.is_nan(), right.is_nan()) {
        (true, false) => left,
        (false, true) => right,
        (true, true) => {
            // The quiet bit also orders a QNaN above any SNaN. AMD table
            // 6-7 leaves opposite-sign equal-significand results undefined.
            if left.sig == right.sig && left.sign != right.sign {
                return Err(Binary80Error::UnsupportedCase);
            }
            if left.sig >= right.sig { left } else { right }
        }
        (false, false) => unreachable!("called only for NaN operands"),
    };
    Ok(result(
        encode(selected.sign, 0x7fff, selected.sig | QUIET),
        if signaling { INVALID } else { 0 },
        false,
    ))
}

/// Exact value magnitude is (integer + fractional tail) * 2^scale.
/// The integer holds at most 128 high bits; sticky records a nonzero tail.
#[derive(Clone, Copy)]
struct Magnitude {
    integer: u128,
    scale: i32,
    sticky: bool,
    sign: bool,
}

impl Magnitude {
    fn from_finite(value: Operand) -> Self {
        Self {
            integer: u128::from(value.sig),
            scale: value.exponent - 63,
            sticky: false,
            sign: value.sign,
        }
    }

    fn leading_exp(self) -> i32 {
        self.scale + (127 - self.integer.leading_zeros()) as i32
    }
}

fn split_right(integer: u128, shift: i32) -> (u128, bool) {
    if shift >= 128 {
        (0, integer != 0)
    } else {
        let high = integer >> shift;
        (high, high << shift != integer)
    }
}

fn add(mut left: Operand, mut right: Operand) -> Magnitude {
    if (left.exponent, left.sig) < (right.exponent, right.sig) {
        std::mem::swap(&mut left, &mut right);
    }
    // Leave one carry bit above the larger aligned significand. Opposite
    // signs require subtracting the ceiling of the discarded operand, so
    // that any surviving fractional tail is positive relative to the floor.
    let left_high = u128::from(left.sig) << 63;
    let (right_high, sticky) =
        split_right(u128::from(right.sig) << 63, left.exponent - right.exponent);
    let integer = if left.sign == right.sign {
        left_high + right_high
    } else {
        left_high - right_high - u128::from(sticky)
    };
    Magnitude {
        integer,
        scale: left.exponent - 126,
        sticky,
        sign: left.sign,
    }
}

fn mul(left: Operand, right: Operand) -> Magnitude {
    Magnitude {
        integer: u128::from(left.sig) * u128::from(right.sig),
        scale: left.exponent + right.exponent - 126,
        sticky: false,
        sign: left.sign ^ right.sign,
    }
}

fn div(left: Operand, right: Operand) -> Magnitude {
    let divisor = u128::from(right.sig);
    let dividend = u128::from(left.sig);
    let mut quotient = dividend / divisor;
    let mut remainder = dividend % divisor;
    // Both inputs are normalized, so their ratio is between .5 and 2.
    // Generate 127 fractional bits without shifting a 64-bit dividend
    // by 127 or widening the remainder beyond 65 bits.
    for _ in 0..127 {
        remainder <<= 1;
        quotient <<= 1;
        if remainder >= divisor {
            quotient |= 1;
            remainder -= divisor;
        }
    }
    Magnitude {
        integer: quotient,
        scale: left.exponent - right.exponent - 127,
        sticky: remainder != 0,
        sign: left.sign ^ right.sign,
    }
}

#[derive(Clone, Copy)]
struct Rounded {
    units: u128,
    inexact: bool,
    incremented: bool,
}

fn round_at(value: Magnitude, unit_exp: i32, rc: u16) -> Rounded {
    let shift = unit_exp - value.scale;
    if shift <= 0 {
        // A negative shift occurs only for an exact, short result.
        debug_assert!(!value.sticky);
        return Rounded {
            units: value.integer << -shift,
            inexact: false,
            incremented: false,
        };
    }
    let (floor, discarded) = split_right(value.integer, shift);
    let inexact = discarded || value.sticky;
    let incremented = inexact
        && match rc {
            0 => {
                // Exactly halfway if the half bit is set and nothing lower
                // (including the tail) survives. Tie goes to even.
                if shift > 128 {
                    false
                } else {
                    let half = 1u128 << (shift - 1);
                    let remainder = value.integer & (half | (half - 1));
                    remainder > half || (remainder == half && (value.sticky || floor & 1 != 0))
                }
            }
            1 => value.sign,
            2 => !value.sign,
            _ => false,
        };
    Rounded {
        units: floor + u128::from(incremented),
        inexact,
        incremented,
    }
}

fn pack_normal(sign: bool, exponent: i32, rounded: Rounded, pc: i32) -> [u8; 10] {
    let (exponent, significand) = if rounded.units == 1u128 << pc {
        (exponent + 1, rounded.units >> 1)
    } else {
        (exponent, rounded.units)
    };
    debug_assert!((MIN_EXP..=MAX_EXP).contains(&exponent));
    encode(
        sign,
        (exponent + BIAS) as u16,
        (significand << (64 - pc)) as u64,
    )
}

fn finish(value: Magnitude, control: u16, pc: i32, rc: u16, mut flags: u16) -> ArithmeticResult {
    let exponent = value.leading_exp();
    let rounded = round_at(value, exponent - pc + 1, rc);
    let rounded_exponent = exponent + i32::from(rounded.units == 1u128 << pc);
    if rounded_exponent > MAX_EXP {
        flags |= OVERFLOW;
        if control & OVERFLOW == 0 {
            if rounded.inexact {
                flags |= PRECISION;
            }
            return result(
                pack_normal(value.sign, exponent - 24576, rounded, pc),
                flags,
                rounded.incremented,
            );
        }
        flags |= PRECISION;
        let infinity = rc == 0 || rc == 1 && value.sign || rc == 2 && !value.sign;
        let (exponent, sig) = if infinity {
            (0x7fff, J)
        } else {
            (0x7ffe, u64::MAX << (64 - pc))
        };
        return result(encode(value.sign, exponent, sig), flags, infinity);
    }
    let mut stored = rounded;
    let raw = if rounded_exponent < MIN_EXP && control & UNDERFLOW == 0 {
        flags |= UNDERFLOW;
        pack_normal(value.sign, exponent + 24576, rounded, pc)
    } else if exponent < MIN_EXP {
        // Derive the denormal significand directly from the true result,
        // avoiding a second rounding of an intermediate normal result.
        stored = round_at(value, MIN_EXP - pc + 1, rc);
        if rounded_exponent < MIN_EXP && stored.inexact {
            flags |= UNDERFLOW;
        }
        let sig = (stored.units << (64 - pc)) as u64;
        encode(value.sign, if sig & J == 0 { 0 } else { 1 }, sig)
    } else {
        pack_normal(value.sign, exponent, rounded, pc)
    };
    if stored.inexact {
        flags |= PRECISION;
    }
    result(raw, flags, stored.incremented)
}

fn precision_bits(control: u16) -> Result<i32, Binary80Error> {
    match (control >> 8) & 3 {
        0 => Ok(24),
        2 => Ok(53),
        3 => Ok(64),
        _ => Err(Binary80Error::ReservedPrecision),
    }
}

pub fn arithmetic(
    op: BinaryOp,
    left: [u8; 10],
    right: [u8; 10],
    control: u16,
) -> Result<ArithmeticResult, Binary80Error> {
    let pc = precision_bits(control)?;
    let rc = (control >> 10) & 3;
    let left = Operand::decode(left);
    let mut right = Operand::decode(right);
    if left.kind == Kind::Unsupported || right.kind == Kind::Unsupported {
        return Ok(invalid(control));
    }
    if left.is_nan() || right.is_nan() {
        return nan(left, right, control);
    }
    if op == BinaryOp::Sub {
        right.sign = !right.sign;
    }
    let left_inf = left.kind == Kind::Infinity;
    let right_inf = right.kind == Kind::Infinity;
    let left_zero = left.kind == Kind::Zero;
    let right_zero = right.kind == Kind::Zero;
    let sign_xor = left.sign ^ right.sign;
    // Invalid arithmetic and zero-divide have priority over denormal input
    // exceptions (Intel SDM §4.9.2).
    let invalid_op = match op {
        BinaryOp::Add | BinaryOp::Sub => left_inf && right_inf && sign_xor,
        BinaryOp::Mul => left_inf && right_zero || right_inf && left_zero,
        BinaryOp::Div => left_inf && right_inf || left_zero && right_zero,
    };
    if invalid_op {
        return Ok(invalid(control));
    }
    if op == BinaryOp::Div && right_zero && !left_inf {
        return Ok(pre_exception(
            encode(sign_xor, 0x7fff, J),
            ZERO_DIVIDE,
            control,
        ));
    }
    let flags = if left.denormal || right.denormal {
        DENORMAL
    } else {
        0
    };
    if flags != 0 && control & DENORMAL == 0 {
        return Ok(ArithmeticResult {
            value: None,
            exceptions: DENORMAL,
            rounded_up: false,
        });
    }
    let special = match op {
        BinaryOp::Add | BinaryOp::Sub if left_inf || right_inf => Some(encode(
            if left_inf { left.sign } else { right.sign },
            0x7fff,
            J,
        )),
        BinaryOp::Mul if left_inf || right_inf => Some(encode(sign_xor, 0x7fff, J)),
        BinaryOp::Div if left_inf => Some(encode(sign_xor, 0x7fff, J)),
        BinaryOp::Mul if left_zero || right_zero => Some(encode(sign_xor, 0, 0)),
        BinaryOp::Div if left_zero || right_inf => Some(encode(sign_xor, 0, 0)),
        BinaryOp::Add | BinaryOp::Sub if left_zero && right_zero => {
            Some(encode(if sign_xor { rc == 1 } else { left.sign }, 0, 0))
        }
        _ => None,
    };
    if let Some(raw) = special {
        return Ok(result(raw, flags, false));
    }
    let magnitude = match op {
        BinaryOp::Add | BinaryOp::Sub if left_zero => Magnitude::from_finite(right),
        BinaryOp::Add | BinaryOp::Sub if right_zero => Magnitude::from_finite(left),
        BinaryOp::Add | BinaryOp::Sub => add(left, right),
        BinaryOp::Mul => mul(left, right),
        BinaryOp::Div => div(left, right),
    };
    if magnitude.integer == 0 {
        debug_assert!(!magnitude.sticky);
        return Ok(result(encode(rc == 1, 0, 0), flags, false));
    }
    Ok(finish(magnitude, control, pc, rc, flags))
}

fn unary_special(operand: Operand, control: u16) -> Option<ArithmeticResult> {
    match operand.kind {
        Kind::Unsupported => Some(invalid(control)),
        Kind::QuietNaN => Some(result(encode(operand.sign, 0x7fff, operand.sig), 0, false)),
        Kind::SignalingNaN => Some(pre_exception(
            encode(operand.sign, 0x7fff, operand.sig | QUIET),
            INVALID,
            control,
        )),
        _ => None,
    }
}

fn denormal_flags(operand: Operand, control: u16) -> Result<u16, ArithmeticResult> {
    if !operand.denormal {
        Ok(0)
    } else if control & DENORMAL != 0 {
        Ok(DENORMAL)
    } else {
        Err(ArithmeticResult {
            value: None,
            exceptions: DENORMAL,
            rounded_up: false,
        })
    }
}

/// FSQRT in extended exponent range, rounded once at the selected precision.
pub fn square_root(raw: [u8; 10], control: u16) -> Result<ArithmeticResult, Binary80Error> {
    let pc = precision_bits(control)?;
    let rc = (control >> 10) & 3;
    let operand = Operand::decode(raw);
    if let Some(special) = unary_special(operand, control) {
        return Ok(special);
    }
    if operand.kind == Kind::Zero {
        return Ok(result(raw, 0, false));
    }
    // An invalid negative operand takes priority over a denormal input.
    if operand.sign {
        return Ok(invalid(control));
    }
    if operand.kind == Kind::Infinity {
        return Ok(result(raw, 0, false));
    }
    let flags = match denormal_flags(operand, control) {
        Ok(flags) => flags,
        Err(exception) => return Ok(exception),
    };

    // Normalize the exponent to an even value. The integer radicand fits
    // in 128 bits and its root gives the 64-bit significand before rounding.
    let parity = operand.exponent.rem_euclid(2) as u32;
    let radicand = u128::from(operand.sig) << (63 + parity);
    let root = radicand.isqrt();
    let remainder = radicand - root * root;
    // sqrt(N) is at least root + 1/2 precisely when the integer remainder
    // exceeds root. A nonzero remainder always leaves a fractional tail
    // after this extra bit (an odd square cannot equal 4*N).
    let guard = u128::from(remainder > root);
    let magnitude = Magnitude {
        integer: (root << 1) | guard,
        scale: operand.exponent.div_euclid(2) - 64,
        sticky: remainder != 0,
        sign: false,
    };
    Ok(finish(magnitude, control, pc, rc, flags))
}

/// FRNDINT uses rounding control only and retains the binary80 format.
pub fn round_to_integral(raw: [u8; 10], control: u16) -> ArithmeticResult {
    let operand = Operand::decode(raw);
    if let Some(special) = unary_special(operand, control) {
        return special;
    }
    if matches!(operand.kind, Kind::Zero | Kind::Infinity) || operand.exponent >= 63 {
        return result(raw, 0, false);
    }
    let flags = match denormal_flags(operand, control) {
        Ok(flags) => flags,
        Err(exception) => return exception,
    };
    let rounded = round_at(Magnitude::from_finite(operand), 0, (control >> 10) & 3);
    let raw = if rounded.units == 0 {
        encode(operand.sign, 0, 0)
    } else {
        let exponent = (127 - rounded.units.leading_zeros()) as i32;
        encode(
            operand.sign,
            (exponent + BIAS) as u16,
            (rounded.units << (63 - exponent)) as u64,
        )
    };
    // Precision exceptions deliver the rounded register result, even when
    // unmasked; the caller is responsible for deferred exception delivery.
    result(
        raw,
        flags | if rounded.inexact { PRECISION } else { 0 },
        rounded.incremented,
    )
}
