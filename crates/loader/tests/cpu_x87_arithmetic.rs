// SPDX-License-Identifier: GPL-3.0-or-later

//! Spec-derived known answers for isolated binary80 register arithmetic.
//! Intel SDM, Vol. 1, Dec. 2024, §§4.8.3.4, 4.9.1, 8.1.5, 8.5.
//! https://cdrdv2-public.intel.com/843827/253665-sdm-vol-1-dec-24.pdf
//! AMD64 APM, Vol. 1, publication 24592, x87 exception responses:
//! https://docs.amd.com/api/khub/documents/sfvvekC9mDflu6vd3R0NXA/content
//! Intel SDM, Vol. 2, FADD/FSUB/FMUL/FDIV instruction descriptions and
//! result-class tables: https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html
//! AMD64 APM, Vol. 5, publication 26569, x87 floating-point instructions:
//! https://docs.amd.com/api/khub/documents/w13cmcpL4f9MCT4WPN6eDg/content
//! These are synthetic architectural answers, without executing x86 or Xbox code.

use xenora_loader::cpu::x87_arithmetic::{Binary80Error, BinaryOp, arithmetic};

const IE: u16 = 1;
const DE: u16 = 2;
const ZE: u16 = 4;
const OE: u16 = 8;
const UE: u16 = 16;
const PE: u16 = 32;
const MASKED: u16 = 0x037f;
const INT_BIT: u64 = 0x8000_0000_0000_0000;

fn raw(exponent_and_sign: u16, significand: u64) -> [u8; 10] {
    let mut result = [0; 10];
    result[..8].copy_from_slice(&significand.to_le_bytes());
    result[8..].copy_from_slice(&exponent_and_sign.to_le_bytes());
    result
}

fn normal(negative: bool, exponent: i16, significand: u64) -> [u8; 10] {
    let sign = if negative { 0x8000 } else { 0 };
    raw(sign | ((i32::from(exponent) + 16383) as u16), significand)
}

fn power(exponent: i16) -> [u8; 10] {
    normal(false, exponent, INT_BIT)
}

fn control(precision_bits: u16, rounding: u16) -> u16 {
    (MASKED & !0x0f00) | (precision_bits << 8) | (rounding << 10)
}

fn check(
    operation: BinaryOp,
    left: [u8; 10],
    right: [u8; 10],
    control_word: u16,
    value: Option<[u8; 10]>,
    exceptions: u16,
    rounded_up: Option<bool>,
) {
    let actual = arithmetic(operation, left, right, control_word).unwrap();
    assert_eq!(
        actual.value, value,
        "left={left:02x?}, right={right:02x?}, CW={control_word:04x}"
    );
    assert_eq!(actual.exceptions, exceptions, "CW={control_word:04x}");
    if let Some(rounded_up) = rounded_up {
        assert_eq!(actual.rounded_up, rounded_up, "CW={control_word:04x}");
    }
}

#[test]
fn exact_finite_register_arithmetic() {
    let one_and_half = normal(false, 0, 0xc000_0000_0000_0000);
    let two_and_half = normal(false, 1, 0xa000_0000_0000_0000);
    let three_and_three_quarters = normal(false, 1, 0xf000_0000_0000_0000);
    for pc in [0, 2, 3] {
        for rc in 0..4 {
            let cw = control(pc, rc);
            check(
                BinaryOp::Add,
                one_and_half,
                two_and_half,
                cw,
                Some(power(2)),
                0,
                Some(false),
            );
            check(
                BinaryOp::Sub,
                one_and_half,
                two_and_half,
                cw,
                Some(normal(true, 0, INT_BIT)),
                0,
                Some(false),
            );
            check(
                BinaryOp::Mul,
                one_and_half,
                two_and_half,
                cw,
                Some(three_and_three_quarters),
                0,
                Some(false),
            );
            check(
                BinaryOp::Div,
                normal(false, 3, 0xf000_0000_0000_0000),
                power(2),
                cw,
                Some(three_and_three_quarters),
                0,
                Some(false),
            );
        }
    }
}

#[test]
fn signed_zero_and_exact_cancellation() {
    let positive_zero = raw(0, 0);
    let negative_zero = raw(0x8000, 0);
    let negative_one = normal(true, 0, INT_BIT);
    for rc in 0..4 {
        let cw = control(3, rc);
        let cancellation = if rc == 1 {
            negative_zero
        } else {
            positive_zero
        };
        check(
            BinaryOp::Add,
            power(0),
            negative_one,
            cw,
            Some(cancellation),
            0,
            Some(false),
        );
        check(
            BinaryOp::Sub,
            power(0),
            power(0),
            cw,
            Some(cancellation),
            0,
            Some(false),
        );
        check(
            BinaryOp::Add,
            positive_zero,
            negative_zero,
            cw,
            Some(cancellation),
            0,
            Some(false),
        );
        check(
            BinaryOp::Add,
            negative_zero,
            negative_zero,
            cw,
            Some(negative_zero),
            0,
            Some(false),
        );
        check(
            BinaryOp::Sub,
            negative_zero,
            positive_zero,
            cw,
            Some(negative_zero),
            0,
            Some(false),
        );
        check(
            BinaryOp::Mul,
            positive_zero,
            negative_one,
            cw,
            Some(negative_zero),
            0,
            Some(false),
        );
        check(
            BinaryOp::Div,
            negative_zero,
            negative_one,
            cw,
            Some(positive_zero),
            0,
            Some(false),
        );
    }
}

#[test]
fn precision_and_rounding_control_at_binary_halfway() {
    // The ULP at one is 2^(1-p). Each lower addend has an exact representation
    // in binary80 independently of PC, including the sticky bit beyond p=64.
    for (pc, p, step) in [(0, 24, 1 << 40), (2, 53, 1 << 11), (3, 64, 1_u64)] {
        let tie = power(-p);
        let above_tie = normal(false, -p, 0xc000_0000_0000_0000);
        let negative_tie = normal(true, -p, INT_BIT);
        let negative_one = normal(true, 0, INT_BIT);
        let odd = normal(false, 0, INT_BIT + step);
        for rc in 0..4 {
            let cw = control(pc, rc);
            let bump_even = rc == 2;
            let bump_odd = rc == 0 || rc == 2;
            let bump_sticky = rc == 0 || rc == 2;
            let bump_negative = rc == 1;
            let positive = |increment| normal(false, 0, INT_BIT + increment * step);
            check(
                BinaryOp::Add,
                power(0),
                tie,
                cw,
                Some(positive(u64::from(bump_even))),
                PE,
                Some(bump_even),
            );
            check(
                BinaryOp::Add,
                odd,
                tie,
                cw,
                Some(positive(1 + u64::from(bump_odd))),
                PE,
                Some(bump_odd),
            );
            check(
                BinaryOp::Add,
                power(0),
                above_tie,
                cw,
                Some(positive(u64::from(bump_sticky))),
                PE,
                Some(bump_sticky),
            );
            check(
                BinaryOp::Add,
                negative_one,
                negative_tie,
                cw,
                Some(normal(true, 0, INT_BIT + u64::from(bump_negative) * step)),
                PE,
                Some(bump_negative),
            );
        }
    }
}

#[test]
fn product_sticky_bit_and_unmasked_precision_commit() {
    // (1 + 2^-63)^2 = 1 + 2^-62 + 2^-126. The low product bit
    // affects upward rounding even though it is far below one ULP.
    let next = normal(false, 0, INT_BIT + 1);
    for rc in 0..4 {
        let increment = rc == 2;
        let value = normal(false, 0, INT_BIT + 2 + u64::from(increment));
        for precision_mask in [0, PE] {
            let cw = (control(3, rc) & !PE) | precision_mask;
            check(
                BinaryOp::Mul,
                next,
                next,
                cw,
                Some(value),
                PE,
                Some(increment),
            );
        }
    }
}

#[test]
fn rounding_carry_and_deep_cancellation() {
    let just_below_two = normal(false, 0, u64::MAX);
    check(
        BinaryOp::Add,
        just_below_two,
        power(-64),
        MASKED,
        Some(power(1)),
        PE,
        Some(true),
    );
    check(
        BinaryOp::Sub,
        just_below_two,
        power(0),
        MASKED,
        Some(normal(false, -1, u64::MAX - 1)),
        0,
        Some(false),
    );
    check(
        BinaryOp::Sub,
        normal(false, 0, INT_BIT + 1),
        power(0),
        control(0, 0),
        Some(power(-63)),
        0,
        Some(false),
    );
}

#[test]
fn division_uses_quotient_and_remainder_for_rounding() {
    // 1/3 is 1.010101... times 2^-2; each value below was obtained by
    // retaining the first p bits of that repeating expansion.
    let three = normal(false, 1, 0xc000_0000_0000_0000);
    for (pc, truncated, step, nearest_up) in [
        (0, 0xaaaa_aa00_0000_0000, 1 << 40, true),
        (2, 0xaaaa_aaaa_aaaa_a800, 1 << 11, false),
        (3, 0xaaaa_aaaa_aaaa_aaaa, 1_u64, true),
    ] {
        for rc in 0..4 {
            let increment = (rc == 0 && nearest_up) || rc == 2;
            check(
                BinaryOp::Div,
                power(0),
                three,
                control(pc, rc),
                Some(normal(false, -2, truncated + u64::from(increment) * step)),
                PE,
                Some(increment),
            );
        }
    }
}

#[test]
fn invalid_and_zero_divide_mask_control() {
    let zero = raw(0, 0);
    let infinity = raw(0x7fff, INT_BIT);
    let negative_infinity = raw(0xffff, INT_BIT);
    let indefinite = raw(0xffff, 0xc000_0000_0000_0000);
    let cases = [
        (BinaryOp::Add, infinity, negative_infinity),
        (BinaryOp::Sub, infinity, infinity),
        (BinaryOp::Mul, infinity, zero),
        (BinaryOp::Div, zero, zero),
        (BinaryOp::Div, infinity, infinity),
    ];
    for (op, left, right) in cases {
        check(op, left, right, MASKED, Some(indefinite), IE, None);
    }
    check(BinaryOp::Div, zero, zero, MASKED & !IE, None, IE, None);
    check(
        BinaryOp::Div,
        power(0),
        zero,
        MASKED,
        Some(infinity),
        ZE,
        None,
    );
    check(
        BinaryOp::Div,
        power(0),
        raw(0x8000, 0),
        MASKED,
        Some(negative_infinity),
        ZE,
        None,
    );
    check(BinaryOp::Div, power(0), zero, MASKED & !ZE, None, ZE, None);
    check(
        BinaryOp::Div,
        power(0),
        infinity,
        MASKED,
        Some(zero),
        0,
        Some(false),
    );
    check(
        BinaryOp::Add,
        infinity,
        power(0),
        MASKED,
        Some(infinity),
        0,
        Some(false),
    );
}

#[test]
fn denormal_operand_mask_control() {
    let smallest = raw(0, 1);
    // 2^-16445 * 2^63 = 2^-16382, the smallest normal.
    check(
        BinaryOp::Mul,
        smallest,
        power(63),
        MASKED,
        Some(power(-16382)),
        DE,
        Some(false),
    );
    check(
        BinaryOp::Mul,
        smallest,
        power(63),
        MASKED & !DE,
        None,
        DE,
        None,
    );
}

#[test]
fn overflow_and_gradual_underflow() {
    let infinity = raw(0x7fff, INT_BIT);
    // 2^16383 * 2 is exact before range restriction.
    for rc in 0..4 {
        let cw = control(3, rc);
        let toward_infinity = rc == 0 || rc == 2;
        let value = if toward_infinity {
            infinity
        } else {
            raw(0x7ffe, u64::MAX)
        };
        check(
            BinaryOp::Mul,
            power(16383),
            power(1),
            cw,
            Some(value),
            OE | PE,
            None,
        );
    }

    // Minimum normal / 2 has a representable subnormal result exactly.
    let midpoint = raw(0, 0x4000_0000_0000_0000);
    check(
        BinaryOp::Div,
        power(-16382),
        power(1),
        MASKED,
        Some(midpoint),
        0,
        Some(false),
    );
    // Minimum normal divided by 2^64 is exactly half the least subnormal.
    for rc in 0..4 {
        let cw = control(3, rc);
        let round_up = rc == 2;
        check(
            BinaryOp::Div,
            power(-16382),
            power(64),
            cw,
            Some(raw(0, u64::from(round_up))),
            UE | PE,
            Some(round_up),
        );
    }

    // With unmasked range exceptions the register destination receives a
    // scaled exponent. Intel SDM Vol. 1 ch. 4 uses a scaling factor of 24576
    // for the double-extended format.
    check(
        BinaryOp::Mul,
        power(16383),
        power(1),
        MASKED & !OE,
        Some(power(-8192)),
        OE,
        None,
    );
    check(
        BinaryOp::Div,
        power(-16382),
        power(1),
        MASKED & !UE,
        Some(power(8193)),
        UE,
        None,
    );
}

#[test]
fn unmasked_inexact_range_results_are_scaled_and_rounded_at_selected_precision() {
    // Both quotients have a normalized significand of 4/3 (1.010101... in
    // binary). The exact exponents are +16384 and -16384. The unmasked
    // register range response adjusts the exponent by 24576 while retaining
    // the result rounded to the selected significand precision.
    for (pc, truncated, step, nearest_up) in [
        (0, 0xaaaa_aa00_0000_0000, 1 << 40, true),
        (2, 0xaaaa_aaaa_aaaa_a800, 1 << 11, false),
        (3, 0xaaaa_aaaa_aaaa_aaaa, 1_u64, true),
    ] {
        for rc in 0..4 {
            let increment = (rc == 0 && nearest_up) || rc == 2;
            let significand = truncated + u64::from(increment) * step;
            check(
                BinaryOp::Div,
                power(16383),
                normal(false, -2, 0xc000_0000_0000_0000),
                control(pc, rc) & !OE,
                Some(normal(false, -8192, significand)),
                OE | PE,
                Some(increment),
            );
            check(
                BinaryOp::Div,
                power(-16382),
                normal(false, 1, 0xc000_0000_0000_0000),
                control(pc, rc) & !UE,
                Some(normal(false, 8192, significand)),
                UE | PE,
                Some(increment),
            );
        }
    }
}

#[test]
fn nan_quieting_and_distinct_payload_selection() {
    let quiet_small = raw(0x7fff, 0xc000_0000_0000_0001);
    let quiet_large = raw(0xffff, 0xc000_0000_0000_0002);
    let signaling = raw(0x7fff, 0x8000_0000_0000_0003);
    let quieted_signaling = raw(0x7fff, 0xc000_0000_0000_0003);
    check(
        BinaryOp::Add,
        quiet_small,
        power(0),
        MASKED,
        Some(quiet_small),
        0,
        None,
    );
    check(
        BinaryOp::Add,
        quiet_small,
        quiet_large,
        MASKED,
        Some(quiet_large),
        0,
        None,
    );
    check(
        BinaryOp::Add,
        quiet_large,
        quiet_small,
        MASKED,
        Some(quiet_large),
        0,
        None,
    );
    check(
        BinaryOp::Add,
        signaling,
        power(0),
        MASKED,
        Some(quieted_signaling),
        IE,
        None,
    );
    check(
        BinaryOp::Add,
        signaling,
        power(0),
        MASKED & !IE,
        None,
        IE,
        None,
    );
    check(
        BinaryOp::Add,
        signaling,
        quiet_small,
        MASKED,
        Some(quiet_small),
        IE,
        None,
    );
    let larger_signaling = raw(0xffff, 0x8000_0000_0000_0004);
    let larger_quieted = raw(0xffff, 0xc000_0000_0000_0004);
    check(
        BinaryOp::Add,
        signaling,
        larger_signaling,
        MASKED,
        Some(larger_quieted),
        IE,
        None,
    );
    check(
        BinaryOp::Add,
        larger_signaling,
        signaling,
        MASKED,
        Some(larger_quieted),
        IE,
        None,
    );
}

#[test]
fn reserved_precision_control_is_refused() {
    assert!(matches!(
        arithmetic(BinaryOp::Add, power(0), power(0), control(1, 0)),
        Err(Binary80Error::ReservedPrecision)
    ));
}

#[test]
fn opposite_sign_alignment_keeps_sticky_borrow_beyond_128_bits() {
    for rc in 0..4 {
        let increment = rc == 0 || rc == 2;
        let expected = if increment {
            power(0)
        } else {
            normal(false, -1, u64::MAX)
        };
        check(
            BinaryOp::Sub,
            power(0),
            power(-200),
            control(3, rc),
            Some(expected),
            PE,
            Some(increment),
        );
    }
}

#[test]
fn classifies_legacy_pseudo_denormal_and_invalid_noncanonical_values() {
    let zero = raw(0, 0);
    check(
        BinaryOp::Add,
        raw(0, INT_BIT),
        zero,
        MASKED,
        Some(raw(1, INT_BIT)),
        DE,
        Some(false),
    );
    check(
        BinaryOp::Add,
        raw(0, INT_BIT),
        zero,
        MASKED & !DE,
        None,
        DE,
        None,
    );
    let unsupported = raw(0x3fff, 1);
    let qnan = raw(0x7fff, 0xc000_0000_0000_0001);
    check(
        BinaryOp::Add,
        unsupported,
        qnan,
        MASKED,
        Some(raw(0xffff, 0xc000_0000_0000_0000)),
        IE,
        None,
    );
    check(
        BinaryOp::Add,
        qnan,
        unsupported,
        MASKED & !IE,
        None,
        IE,
        None,
    );
    assert_eq!(
        arithmetic(
            BinaryOp::Add,
            qnan,
            raw(0xffff, 0xc000_0000_0000_0001),
            MASKED
        ),
        Err(Binary80Error::UnsupportedCase)
    );
}

#[test]
fn exact_small_integer_sweep_uses_independent_host_integer_results() {
    // All nonzero sums, differences and products below fit within 24 bits,
    // so every precision and rounding mode must deliver the exact integer.
    // The oracle first computes the scalar signed integer operation and then
    // places its unsigned bits into the documented binary80 wire format.
    let integer = |value: i64, scale: i16| {
        let magnitude = value.unsigned_abs();
        let shift = magnitude.leading_zeros();
        normal(value < 0, (63 - shift as i16) + scale, magnitude << shift)
    };
    let values = [-1023i64, -129, -17, -1, 1, 17, 129, 1023];
    for pc in [0, 2, 3] {
        for rc in 0..4 {
            let cw = control(pc, rc);
            for a in values {
                for b in values {
                    for (op, result) in [
                        (BinaryOp::Add, a + b),
                        (BinaryOp::Sub, a - b),
                        (BinaryOp::Mul, a * b),
                    ] {
                        if result != 0 {
                            check(
                                op,
                                integer(a, 0),
                                integer(b, 0),
                                cw,
                                Some(integer(result, 0)),
                                0,
                                Some(false),
                            );
                        }
                    }
                }
                for divisor_exp in -8..=8 {
                    check(
                        BinaryOp::Div,
                        integer(a, 0),
                        power(divisor_exp),
                        cw,
                        Some(integer(a, -divisor_exp)),
                        0,
                        Some(false),
                    );
                }
            }
        }
    }
}
