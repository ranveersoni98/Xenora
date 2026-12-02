// SPDX-License-Identifier: GPL-3.0-or-later
//! Bit-exact x87 memory conversions, independent of host FP and PC.
//!
//! Intel SDM vol. 1 (December 2024), §§4.8.3–4.9.1, 8.1.5, 8.2, 8.5.1–8.5.6
//! (https://cdrdv2-public.intel.com/843827/253665-sdm-vol-1-dec-24.pdf) and
//! vol. 2, FST/FSTP, FIST/FISTP, FISTTP, FBLD and FBSTP
//! (https://cdrdv2-public.intel.com/671110/325383-sdm-vol-2abcd.pdf).
//! Only newly raised exception bits are returned. The caller owns stack tags,
//! memory access, sticky status, pending exception handling and popping.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatFormat {
    Binary32,
    Binary64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntFormat {
    I16,
    I32,
    I64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversionError {
    UnsupportedCase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreResult {
    /// Raw memory bits, or None when an unmasked exception suppresses the store.
    pub value: Option<u64>,
    pub exceptions: u16,
    /// C1 round-up indication (increased magnitude).
    pub rounded_up: bool,
}

/// A packed 18-digit decimal store, or None for a suppressed invalid store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BcdStoreResult {
    pub value: Option<[u8; 10]>,
    pub exceptions: u16,
    pub rounded_up: bool,
}

const INVALID: u16 = 1;
const OVERFLOW: u16 = 1 << 3;
const UNDERFLOW: u16 = 1 << 4;
const PRECISION: u16 = 1 << 5;

const INTEGER_BIT: u64 = 1 << 63;
const QUIET_BIT: u64 = 1 << 62;
const EXT_BIAS: i32 = 16383;

#[derive(Clone, Copy)]
enum Class {
    Zero,
    Finite { significand: u64, exponent: i32 },
    Infinity,
    Nan { significand: u64 },
    Unsupported,
}

fn decode(source: [u8; 10]) -> Result<(bool, Class), ConversionError> {
    let significand = u64::from_le_bytes(source[..8].try_into().unwrap());
    let sign_exp = u16::from_le_bytes([source[8], source[9]]);
    let negative = sign_exp & 0x8000 != 0;
    let exponent = sign_exp & 0x7fff;
    let integer_bit = significand & INTEGER_BIT != 0;
    let class = match (exponent, integer_bit) {
        (0, true) => {
            // Intel distinguishes pseudo-denormals from unsupported encodings.
            // Store behavior after a raw state restore is not established here.
            return Err(ConversionError::UnsupportedCase);
        }
        (0, false) if significand == 0 => Class::Zero,
        (0, false) => {
            let shift = significand.leading_zeros();
            Class::Finite {
                significand: significand << shift,
                exponent: 1 - EXT_BIAS - shift as i32,
            }
        }
        (0x7fff, true) if significand == INTEGER_BIT => Class::Infinity,
        (0x7fff, true) => Class::Nan { significand },
        (_, false) => Class::Unsupported,
        (_, true) => Class::Finite {
            significand,
            exponent: i32::from(exponent) - EXT_BIAS,
        },
    };
    Ok((negative, class))
}

#[derive(Clone, Copy)]
enum Rounding {
    Nearest,
    Down,
    Up,
    Truncate,
}

impl Rounding {
    fn from_control(control: u16) -> Self {
        match (control >> 10) & 3 {
            0 => Self::Nearest,
            1 => Self::Down,
            2 => Self::Up,
            _ => Self::Truncate,
        }
    }

    fn away_from_zero(self, negative: bool) -> bool {
        matches!((self, negative), (Self::Down, true) | (Self::Up, false))
    }
}

#[derive(Clone, Copy)]
struct Rounded {
    magnitude: u64,
    inexact: bool,
    increment: bool,
}

/// Right shift with one rounding step; even arbitrarily small nonzero inputs
/// retain their sticky bit without shifting by 64 or more on the host.
fn round_right(significand: u64, shift: i32, mode: Rounding, negative: bool) -> Rounded {
    debug_assert!(shift >= 0);
    if shift == 0 {
        return Rounded {
            magnitude: significand,
            inexact: false,
            increment: false,
        };
    }
    let (truncated, remainder, halfway) = if shift < 64 {
        (
            significand >> shift,
            significand & ((1_u64 << shift) - 1),
            Some(1_u64 << (shift - 1)),
        )
    } else if shift == 64 {
        (0, significand, Some(INTEGER_BIT))
    } else {
        (0, significand, None)
    };
    let inexact = remainder != 0;
    let increment = inexact
        && match mode {
            Rounding::Nearest => halfway
                .is_some_and(|half| remainder > half || (remainder == half && truncated & 1 != 0)),
            _ => mode.away_from_zero(negative),
        };
    Rounded {
        magnitude: truncated + u64::from(increment),
        inexact,
        increment,
    }
}

fn completed(value: u64, exceptions: u16, rounded_up: bool) -> StoreResult {
    StoreResult {
        value: Some(value),
        exceptions,
        rounded_up,
    }
}

fn suppressed(exceptions: u16) -> StoreResult {
    StoreResult {
        value: None,
        exceptions,
        rounded_up: false,
    }
}

fn invalid(control: u16, masked_value: u64) -> StoreResult {
    if control & INVALID == 0 {
        suppressed(INVALID)
    } else {
        completed(masked_value, INVALID, false)
    }
}

pub fn store_float(
    source: [u8; 10],
    format: FloatFormat,
    control: u16,
) -> Result<StoreResult, ConversionError> {
    let (negative, class) = decode(source)?;
    let (fraction_bits, bias) = match format {
        FloatFormat::Binary32 => (23, 127),
        FloatFormat::Binary64 => (52, 1023),
    };
    let fraction_unit = 1_u64 << fraction_bits;
    let infinity = (2 * bias as u64 + 1) << fraction_bits;
    let sign_bit = infinity + fraction_unit;
    // The sign bit immediately follows the exponent field.
    let sign = if negative { sign_bit } else { 0 };
    let shift = 63 - fraction_bits;
    let mode = Rounding::from_control(control);
    match class {
        Class::Zero => Ok(completed(sign, 0, false)),
        Class::Infinity => Ok(completed(sign | infinity, 0, false)),
        Class::Nan { significand } => {
            let quiet = fraction_unit >> 1;
            let payload = (significand >> shift) & (fraction_unit - 1);
            let value = sign | infinity | payload | quiet;
            if significand & QUIET_BIT == 0 {
                Ok(invalid(control, value))
            } else {
                Ok(completed(value, 0, false))
            }
        }
        Class::Unsupported => Ok(invalid(control, sign_bit | infinity | (fraction_unit >> 1))),
        Class::Finite {
            significand,
            exponent,
        } => {
            // First determine overflow/tininess with destination precision and
            // an unbounded exponent, independently of the final subnormal store.
            let normal = round_right(significand, shift, mode, negative);
            let mut normal_exponent = exponent;
            let mut normal_magnitude = normal.magnitude;
            if normal_magnitude == 2 * fraction_unit {
                normal_exponent += 1;
                normal_magnitude >>= 1;
            }
            if normal_exponent > bias {
                if control & OVERFLOW == 0 {
                    return Ok(suppressed(OVERFLOW));
                }
                let to_infinity =
                    matches!(mode, Rounding::Nearest) || mode.away_from_zero(negative);
                let value = if to_infinity { infinity } else { infinity - 1 };
                // Masked overflow always raises precision, even if its
                // unbounded-exponent intermediate was exactly representable.
                return Ok(completed(sign | value, OVERFLOW | PRECISION, to_infinity));
            }

            let minimum_exponent = 1 - bias;
            let tiny = normal_exponent < minimum_exponent;
            if tiny && control & UNDERFLOW == 0 {
                return Ok(suppressed(UNDERFLOW));
            }
            // Round the original significand directly to the subnormal
            // quantum, avoiding double rounding via the earlier normal result.
            if exponent < minimum_exponent {
                let subnormal = round_right(
                    significand,
                    shift + minimum_exponent - exponent,
                    mode,
                    negative,
                );
                let exceptions = if subnormal.inexact {
                    PRECISION | if tiny { UNDERFLOW } else { 0 }
                } else {
                    0
                };
                return Ok(completed(
                    sign | subnormal.magnitude,
                    exceptions,
                    subnormal.increment,
                ));
            }
            let value = (((normal_exponent + bias) as u64) << fraction_bits)
                | (normal_magnitude - fraction_unit);
            Ok(completed(
                sign | value,
                if normal.inexact { PRECISION } else { 0 },
                normal.increment,
            ))
        }
    }
}

pub fn store_integer(
    source: [u8; 10],
    format: IntFormat,
    control: u16,
    truncate: bool,
) -> Result<StoreResult, ConversionError> {
    let (negative, class) = decode(source)?;
    let width = match format {
        IntFormat::I16 => 16,
        IntFormat::I32 => 32,
        IntFormat::I64 => 64,
    };
    let indefinite = 1_u64 << (width - 1);
    let mode = if truncate {
        Rounding::Truncate
    } else {
        Rounding::from_control(control)
    };
    match class {
        Class::Zero => Ok(completed(0, 0, false)),
        Class::Finite {
            significand,
            exponent,
        } => {
            // For wider magnitudes even truncation cannot yield an in-range
            // integer. At the endpoint, check the rounded value, not the input.
            if exponent >= width {
                return Ok(invalid(control, indefinite));
            }
            let rounded = round_right(significand, 63 - exponent, mode, negative);
            let limit = indefinite - u64::from(!negative);
            if rounded.magnitude > limit {
                return Ok(invalid(control, indefinite));
            }
            let mask = u64::MAX >> (64 - width);
            let value = if negative {
                rounded.magnitude.wrapping_neg()
            } else {
                rounded.magnitude
            };
            // Precision is a committing exception, even when unmasked.
            Ok(completed(
                value & mask,
                if rounded.inexact { PRECISION } else { 0 },
                rounded.increment,
            ))
        }
        Class::Infinity | Class::Nan { .. } | Class::Unsupported => {
            Ok(invalid(control, indefinite))
        }
    }
}

const BCD_LIMIT: u64 = 999_999_999_999_999_999;
const BCD_INDEFINITE: [u8; 10] = [0, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff];

/// FBLD converts eighteen decimal digits exactly, independently of PC/RC.
/// The sign byte's low seven bits are ignored. Invalid digits have an
/// architecturally undefined result; the bounded model refuses them.
pub fn load_bcd(source: [u8; 10]) -> Result<[u8; 10], ConversionError> {
    let mut magnitude = 0u64;
    for byte in source[..9].iter().rev() {
        let high = byte >> 4;
        let low = byte & 0xf;
        if high > 9 || low > 9 {
            return Err(ConversionError::UnsupportedCase);
        }
        magnitude = magnitude * 100 + u64::from(high) * 10 + u64::from(low);
    }
    let mut raw = [0; 10];
    if magnitude != 0 {
        let shift = magnitude.leading_zeros();
        let exponent = (EXT_BIAS + 63 - shift as i32) as u16;
        raw[..8].copy_from_slice(&(magnitude << shift).to_le_bytes());
        raw[8..].copy_from_slice(&exponent.to_le_bytes());
    }
    raw[9] |= source[9] & 0x80;
    Ok(raw)
}

fn bcd_invalid(control: u16) -> BcdStoreResult {
    BcdStoreResult {
        value: (control & INVALID != 0).then_some(BCD_INDEFINITE),
        exceptions: INVALID,
        rounded_up: false,
    }
}

/// FBSTP conversion only. The caller owns the guest store and stack pop.
/// The specific instruction exception list excludes a denormal exception.
pub fn store_bcd(mut source: [u8; 10], control: u16) -> Result<BcdStoreResult, ConversionError> {
    // For FBSTP the documented AMD effective exponent-one interpretation
    // of a raw pseudo-denormal is used with the instruction's no-DE list.
    // The older floating-point/integer store policies remain unchanged.
    let exponent = u16::from_le_bytes([source[8], source[9]]) & 0x7fff;
    if exponent == 0 && source[7] & 0x80 != 0 {
        source[8] = 1;
    }
    let (negative, class) = decode(source)?;
    let rounded = match class {
        Class::Zero => Rounded {
            magnitude: 0,
            inexact: false,
            increment: false,
        },
        Class::Finite {
            significand,
            exponent,
        } if exponent < 60 => round_right(
            significand,
            63 - exponent,
            Rounding::from_control(control),
            negative,
        ),
        _ => return Ok(bcd_invalid(control)),
    };
    if rounded.magnitude > BCD_LIMIT {
        // Invalid takes priority over precision when rounding crosses the
        // 18-digit limit, even if the original operand was fractional.
        return Ok(bcd_invalid(control));
    }
    let mut magnitude = rounded.magnitude;
    let mut packed = [0; 10];
    for byte in &mut packed[..9] {
        let pair = (magnitude % 100) as u8;
        *byte = (pair / 10) << 4 | (pair % 10);
        magnitude /= 100;
    }
    packed[9] = u8::from(negative) << 7;
    Ok(BcdStoreResult {
        value: Some(packed),
        exceptions: if rounded.inexact { PRECISION } else { 0 },
        rounded_up: rounded.increment,
    })
}
