// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic architectural known answers for FSQRT and FRNDINT.
//! Intel SDM, Vol. 1, §§4.8.3.4, 4.9.1, 8.1.5, 8.5 and Vol. 2,
//! FSQRT/FRNDINT: https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html
//! AMD64 APM, Vol. 5, publication 26569, FSQRT and FRNDINT:
//! https://docs.amd.com/api/khub/documents/w13cmcpL4f9MCT4WPN6eDg/content
//! No x86 host or Xbox hardware execution is used to obtain these expectations.

use xenora_loader::cpu::x87_arithmetic::{
    ArithmeticResult, Binary80Error, round_to_integral, square_root,
};

const IE: u16 = 1;
const DE: u16 = 2;
const PE: u16 = 32;
const J: u64 = 1 << 63;
const INDEFINITE: [u8; 10] = [0, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff];

fn raw(sign_exp: u16, significand: u64) -> [u8; 10] {
    let mut result = [0; 10];
    result[..8].copy_from_slice(&significand.to_le_bytes());
    result[8..].copy_from_slice(&sign_exp.to_le_bytes());
    result
}

fn normal(negative: bool, exponent: i16, significand: u64) -> [u8; 10] {
    raw(
        ((i32::from(exponent) + 16383) as u16) | if negative { 0x8000 } else { 0 },
        significand,
    )
}

fn cw(pc: u16, rc: u16) -> u16 {
    0x007f | (pc << 8) | (rc << 10)
}

fn answer(value: [u8; 10], exceptions: u16, rounded_up: bool) -> ArithmeticResult {
    ArithmeticResult {
        value: Some(value),
        exceptions,
        rounded_up,
    }
}

fn suppressed(exceptions: u16) -> ArithmeticResult {
    ArithmeticResult {
        value: None,
        exceptions,
        rounded_up: false,
    }
}

#[test]
fn sqrt_exact_extremes_and_signed_zero() {
    for pc in [0, 2, 3] {
        for rc in 0..4 {
            let control = cw(pc, rc);
            for (input, expected, exceptions) in [
                (raw(0, 0), raw(0, 0), 0),
                (raw(0x8000, 0), raw(0x8000, 0), 0),
                (raw(0x7fff, J), raw(0x7fff, J), 0),
                (normal(false, 6, J), normal(false, 3, J), 0),
                (
                    normal(false, 1, 0x9000_0000_0000_0000),
                    normal(false, 0, 0xc000_0000_0000_0000),
                    0,
                ),
                (normal(false, 16382, J), normal(false, 8191, J), 0),
                (normal(false, -16382, J), normal(false, -8191, J), 0),
                (raw(0, 2), normal(false, -8222, J), DE),
                (raw(0, J), normal(false, -8191, J), DE),
            ] {
                assert_eq!(
                    square_root(input, control).unwrap(),
                    answer(expected, exceptions, false),
                    "input={input:02x?}, CW={control:04x}"
                );
            }
        }
    }
    assert_eq!(
        square_root(normal(false, 0, J), cw(1, 0)),
        Err(Binary80Error::ReservedPrecision)
    );
}

#[test]
fn sqrt_rounding_modes_and_precision() {
    // Binary expansion of sqrt(2): 1.01101010000010011110011001100111...
    // Its first 64 significand bits are B504F333F9DE6484; the next bit is 0.
    for (pc, lower, upper, nearest_up) in [
        (0, 0xb504_f300_0000_0000, 0xb504_f400_0000_0000, false),
        (2, 0xb504_f333_f9de_6000, 0xb504_f333_f9de_6800, true),
        (3, 0xb504_f333_f9de_6484, 0xb504_f333_f9de_6485, false),
    ] {
        for rc in 0..4 {
            let up = rc == 2 || (rc == 0 && nearest_up);
            let sig = if up { upper } else { lower };
            let control = cw(pc, rc);
            assert_eq!(
                square_root(normal(false, 1, J), control).unwrap(),
                answer(normal(false, 0, sig), PE, up)
            );
            // The least positive binary80 subnormal is 2^-16445.
            assert_eq!(
                square_root(raw(0, 1), control).unwrap(),
                answer(normal(false, -8223, sig), DE | PE, up)
            );
        }
    }
}

#[test]
fn sqrt_halfway_and_exponent_carry() {
    // The exact midpoint (1 + 2^-24)^2 = 1 + 2^-23 + 2^-48
    // has an even lower PC=24 candidate. Perturb the radicand by one input ULP.
    for (sig, expected, up) in [
        (J + (1 << 40) + (1 << 15) - 1, J, false),
        (J + (1 << 40) + (1 << 15), J, false),
        (J + (1 << 40) + (1 << 15) + 1, J + (1 << 40), true),
        // (1 + 3*2^-24)^2 is an exact midpoint with an odd lower candidate.
        (J + (3 << 40) + (9 << 15), J + (2 << 40), true),
    ] {
        assert_eq!(
            square_root(normal(false, 0, sig), cw(0, 0)).unwrap(),
            answer(normal(false, 0, expected), PE, up)
        );
    }

    // sqrt(4 - 2^-62) lies strictly below the PC=64 midpoint preceding 2,
    // but above the nearest-rounding midpoint at the two shorter precisions.
    let radicand = normal(false, 1, u64::MAX);
    for pc in [0, 2, 3] {
        let previous = match pc {
            0 => 0xffff_ff00_0000_0000,
            2 => 0xffff_ffff_ffff_f800,
            _ => u64::MAX,
        };
        for rc in 0..4 {
            let up = rc == 2 || (rc == 0 && pc != 3);
            let expected = if up {
                normal(false, 1, J)
            } else {
                normal(false, 0, previous)
            };
            assert_eq!(
                square_root(radicand, cw(pc, rc)).unwrap(),
                answer(expected, PE, up)
            );
        }
    }
}

#[test]
fn unary_invalid_denormal_and_nan_rules() {
    let quiet = raw(0xffff, 0xc000_0000_0000_1234);
    let signaling = raw(0xffff, 0x8000_0000_0000_1234);
    let unsupported_normal = raw(0x3fff, 0x4000_0000_0000_0000);
    let unsupported_inf = raw(0x7fff, 0);
    let control = cw(3, 0);

    for (input, expected, exceptions) in [
        (quiet, quiet, 0),
        (signaling, quiet, IE),
        (unsupported_normal, INDEFINITE, IE),
        (unsupported_inf, INDEFINITE, IE),
    ] {
        let result = answer(expected, exceptions, false);
        assert_eq!(square_root(input, control).unwrap(), result);
        assert_eq!(round_to_integral(input, control), result);
        if exceptions != 0 {
            assert_eq!(square_root(input, control & !IE).unwrap(), suppressed(IE));
            assert_eq!(round_to_integral(input, control & !IE), suppressed(IE));
        }
    }

    // Negative nonzero operands give invalid before any denormal exception.
    for input in [normal(true, 0, J), raw(0xffff, J), raw(0x8000, 1)] {
        assert_eq!(
            square_root(input, control & !DE).unwrap(),
            answer(INDEFINITE, IE, false)
        );
        assert_eq!(square_root(input, control & !IE).unwrap(), suppressed(IE));
    }
    for input in [raw(0, 1), raw(0, J)] {
        assert_eq!(square_root(input, control & !DE).unwrap(), suppressed(DE));
        assert_eq!(round_to_integral(input, control & !DE), suppressed(DE));
    }
}

#[test]
fn round_to_integral_signed_ties_all_rounding_and_precision_modes() {
    // For ±0.5, ±1.5 and ±2.5, the nearest even magnitudes are 0, 2, 2.
    // The directed modes select the integer on their corresponding side.
    let inputs = [
        (-1, J, 0, 0),
        (0, 0xc000_0000_0000_0000, 1, 2),
        (1, 0xa000_0000_0000_0000, 2, 2),
    ];
    for negative in [false, true] {
        let integers = [
            raw(if negative { 0x8000 } else { 0 }, 0),
            normal(negative, 0, J),
            normal(negative, 1, J),
            normal(negative, 1, 0xc000_0000_0000_0000),
        ];
        for (exponent, sig, lower, nearest) in inputs {
            for pc in 0..4 {
                for rc in 0..4 {
                    let magnitude = match rc {
                        0 => nearest,
                        1 if negative => lower + 1,
                        2 if !negative => lower + 1,
                        _ => lower,
                    };
                    assert_eq!(
                        round_to_integral(normal(negative, exponent, sig), cw(pc, rc)),
                        answer(integers[magnitude], PE, magnitude > lower),
                        "negative={negative}, exponent={exponent}, PC={pc}, RC={rc}"
                    );
                }
            }
        }
    }
}

#[test]
fn round_to_integral_preserves_extremes_ignores_precision_and_handles_subnormals() {
    for negative in [false, true] {
        let sign = if negative { 0x8000 } else { 0 };
        let zero = raw(sign, 0);
        let one = normal(negative, 0, J);
        for pc in 0..4 {
            for rc in 0..4 {
                let control = cw(pc, rc);
                for input in [
                    zero,
                    one,
                    raw(sign | 0x7fff, J),
                    normal(negative, 63, u64::MAX),
                    normal(negative, 16383, u64::MAX),
                ] {
                    assert_eq!(round_to_integral(input, control), answer(input, 0, false));
                }
                let up = (negative && rc == 1) || (!negative && rc == 2);
                let expected = if up { one } else { zero };
                for input in [raw(sign, 1), raw(sign, J)] {
                    assert_eq!(
                        round_to_integral(input, control),
                        answer(expected, DE | PE, up)
                    );
                }
                // 2^63 - 1/2 is a nearest-even tie whose rounded magnitude
                // carries into the next exponent; all 64 bits are significant.
                let up = rc == 0 || (negative && rc == 1) || (!negative && rc == 2);
                let expected = if up {
                    normal(negative, 63, J)
                } else {
                    normal(negative, 62, u64::MAX - 1)
                };
                assert_eq!(
                    round_to_integral(normal(negative, 62, u64::MAX), control),
                    answer(expected, PE, up)
                );
            }
        }
    }
}

#[test]
fn unmasked_precision_still_delivers_the_rounded_result() {
    for rc in 0..4 {
        let control = cw(3, rc) & !PE;
        let up = rc == 2;
        let sig = if up {
            0xb504_f333_f9de_6485
        } else {
            0xb504_f333_f9de_6484
        };
        assert_eq!(
            square_root(normal(false, 1, J), control).unwrap(),
            answer(normal(false, 0, sig), PE, up)
        );
        let up = rc == 0 || rc == 2;
        let expected = if up {
            normal(false, 1, J)
        } else {
            normal(false, 0, J)
        };
        assert_eq!(
            round_to_integral(normal(false, 0, 0xc000_0000_0000_0000), control),
            answer(expected, PE, up)
        );
    }
}
