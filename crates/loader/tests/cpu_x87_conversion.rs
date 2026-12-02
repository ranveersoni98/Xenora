// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent known answers for x87 conversion to memory.
//!
//! Sources: Intel 64 and IA-32 Architectures Software Developer's Manual,
//! volume 1, chapter "Programming with the x87 FPU" (data formats, rounding,
//! floating-point exceptions); volume 2, entries FST/FSTP, FIST/FISTP and
//! FISTTP. Public manual: <https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html>.
//! AMD64 Architecture Programmer's Manual, volume 5, "64-Bit Media and
//! x87 Floating-Point Instructions", x87 instruction reference (FST/FSTP,
//! FIST/FISTP and FISTTP), publication 26569:
//! <https://docs.amd.com/v/u/en-US/40332_4.09_APM_PUB>.
//!
//! Every source and destination below is constructed from the binary formats
//! and their rounding intervals, without host floating point, a shared
//! production helper, or an x86 execution oracle.

use xenora_loader::cpu::x87_conversion::{
    ConversionError, FloatFormat, IntFormat, StoreResult, store_float, store_integer,
};

const IM: u16 = 1;
const OM: u16 = 1 << 3;
const UM: u16 = 1 << 4;
const PM: u16 = 1 << 5;
const DEFAULT_CONTROL: u16 = 0x037f;
const J: u64 = 1 << 63;

// An explicit integer bit follows the sign/exponent word in the mathematical
// representation; memory holds the significand first, little endian.
fn raw(sign: bool, exponent: u16, significand: u64) -> [u8; 10] {
    let mut bytes = [0; 10];
    bytes[..8].copy_from_slice(&significand.to_le_bytes());
    bytes[8..].copy_from_slice(&(exponent | ((sign as u16) << 15)).to_le_bytes());
    bytes
}

fn normal(sign: bool, unbiased_exponent: i16, significand: u64) -> [u8; 10] {
    raw(
        sign,
        (16383 + i32::from(unbiased_exponent)) as u16,
        significand,
    )
}

fn control(rc: u16) -> u16 {
    DEFAULT_CONTROL | (rc << 10)
}

fn check(result: StoreResult, value: Option<u64>, exceptions: u16) {
    assert_eq!(result.value, value);
    assert_eq!(result.exceptions, exceptions);
}

#[test]
fn exact_float_values_and_signed_zero() {
    for (format, sign_bit, one, smallest, largest) in [
        (
            FloatFormat::Binary32,
            0x8000_0000,
            0x3f80_0000,
            0x0080_0000,
            0x7f7f_ffff,
        ),
        (
            FloatFormat::Binary64,
            0x8000_0000_0000_0000,
            0x3ff0_0000_0000_0000,
            0x0010_0000_0000_0000,
            0x7fef_ffff_ffff_ffff,
        ),
    ] {
        let (emin, emax, p) = match format {
            FloatFormat::Binary32 => (-126, 127, 24),
            FloatFormat::Binary64 => (-1022, 1023, 53),
        };
        for sign in [false, true] {
            let s = if sign { sign_bit } else { 0 };
            for rc in 0..4 {
                for (source, expected) in [
                    (raw(sign, 0, 0), 0),
                    (normal(sign, 0, J), one),
                    (normal(sign, emin, J), smallest),
                    (normal(sign, emax, u64::MAX << (64 - p)), largest),
                    (normal(sign, emin - (p as i16 - 1), J), 1),
                ] {
                    check(
                        store_float(source, format, control(rc)).unwrap(),
                        Some(expected | s),
                        0,
                    );
                }
                let exact_subnormal = normal(sign, emin - (p as i16 - 1), J);
                let unmasked = store_float(exact_subnormal, format, control(rc) & !UM).unwrap();
                check(unmasked, None, UM);
                assert!(!unmasked.rounded_up);
            }
        }
    }
}

#[test]
fn float_midpoints_for_all_rounding_modes() {
    // Halfway between adjacent values around 1.0. The lower endpoint is even
    // in the first case and odd in the second. A bit on either side of the
    // midpoint also checks that no intermediate binary64 rounding is used.
    for (format, sign_bit, one, midpoint) in [
        (FloatFormat::Binary32, 0x8000_0000, 0x3f80_0000, 1u64 << 39),
        (
            FloatFormat::Binary64,
            0x8000_0000_0000_0000,
            0x3ff0_0000_0000_0000,
            1u64 << 10,
        ),
    ] {
        for sign in [false, true] {
            let s = if sign { sign_bit } else { 0 };
            for (fraction, lower, nearest) in [
                (midpoint - 1, 0, 0),
                (midpoint, 0, 0),
                (midpoint + 1, 0, 1),
                (midpoint * 3, 1, 2),
            ] {
                let expected = [
                    nearest,
                    lower + u64::from(sign),
                    lower + u64::from(!sign),
                    lower,
                ];
                for (rc, offset) in expected.into_iter().enumerate() {
                    let actual =
                        store_float(normal(sign, 0, J | fraction), format, control(rc as u16))
                            .unwrap();
                    check(actual, Some((one + offset) | s), PM);
                    assert_eq!(actual.rounded_up, offset > lower);
                }
            }
        }
    }
}

#[test]
fn float_overflow_chooses_infinity_or_max_finite() {
    for (format, exponent, infinity, sign_bit) in [
        (FloatFormat::Binary32, 128, 0x7f80_0000, 0x8000_0000),
        (
            FloatFormat::Binary64,
            1024,
            0x7ff0_0000_0000_0000,
            0x8000_0000_0000_0000,
        ),
    ] {
        for sign in [false, true] {
            let s = if sign { sign_bit } else { 0 };
            let choices = [
                infinity,
                if sign { infinity } else { infinity - 1 },
                if sign { infinity - 1 } else { infinity },
                infinity - 1,
            ];
            for (rc, expected) in choices.into_iter().enumerate() {
                let source = normal(sign, exponent, J);
                check(
                    store_float(source, format, control(rc as u16)).unwrap(),
                    Some(expected | s),
                    OM | PM,
                );
                let unmasked = store_float(source, format, control(rc as u16) & !OM).unwrap();
                assert_eq!(unmasked.value, None);
                assert_eq!(unmasked.exceptions, OM);
                assert!(!unmasked.rounded_up);
            }
        }
    }
}

#[test]
fn tiny_inexact_values_round_to_zero_or_the_first_subnormal() {
    for (format, halfway_exponent, sign_bit) in [
        (FloatFormat::Binary32, -150, 0x8000_0000),
        (FloatFormat::Binary64, -1075, 0x8000_0000_0000_0000),
    ] {
        for sign in [false, true] {
            let s = if sign { sign_bit } else { 0 };
            let choices = [0, u64::from(sign), u64::from(!sign), 0];
            for (rc, expected) in choices.into_iter().enumerate() {
                let source = normal(sign, halfway_exponent, J);
                check(
                    store_float(source, format, control(rc as u16)).unwrap(),
                    Some(expected | s),
                    UM | PM,
                );
                let unmasked = store_float(source, format, control(rc as u16) & !UM).unwrap();
                assert_eq!(unmasked.value, None);
                assert_eq!(unmasked.exceptions, UM);
                assert!(!unmasked.rounded_up);
            }
        }
    }
}

#[test]
fn float_nan_and_infinity_rules() {
    for (format, infinity, quiet_bit, sign_bit) in [
        (FloatFormat::Binary32, 0x7f80_0000, 0x0040_0000, 0x8000_0000),
        (
            FloatFormat::Binary64,
            0x7ff0_0000_0000_0000,
            0x0008_0000_0000_0000,
            0x8000_0000_0000_0000,
        ),
    ] {
        for sign in [false, true] {
            let s = if sign { sign_bit } else { 0 };
            check(
                store_float(raw(sign, 0x7fff, J), format, DEFAULT_CONTROL).unwrap(),
                Some(infinity | s),
                0,
            );
            // Most significant payload bit after the quiet bit survives
            // exactly in both destination formats.
            let qnan = raw(sign, 0x7fff, J | (1 << 62) | (1 << 61));
            check(
                store_float(qnan, format, DEFAULT_CONTROL).unwrap(),
                Some(infinity | quiet_bit | (quiet_bit >> 1) | s),
                0,
            );
            let snan = raw(sign, 0x7fff, J | (1 << 61));
            let unmasked = store_float(snan, format, DEFAULT_CONTROL & !IM).unwrap();
            check(unmasked, None, IM);
            let masked = store_float(snan, format, DEFAULT_CONTROL).unwrap();
            check(
                masked,
                Some(infinity | quiet_bit | (quiet_bit >> 1) | s),
                IM,
            );
        }
        // An exponent other than zero with no explicit integer bit is an
        // unsupported x87 encoding. Its masked-invalid floating result is
        // the negative indefinite quiet NaN.
        let unsupported = raw(false, 0x3fff, 1 << 62);
        check(
            store_float(unsupported, format, DEFAULT_CONTROL).unwrap(),
            Some(sign_bit | infinity | quiet_bit),
            IM,
        );
        check(
            store_float(unsupported, format, DEFAULT_CONTROL & !IM).unwrap(),
            None,
            IM,
        );
    }
}

#[test]
fn integer_limits_and_masked_indefinites() {
    for (format, width) in [
        (IntFormat::I16, 16),
        (IntFormat::I32, 32),
        (IntFormat::I64, 64),
    ] {
        let sign_bit = 1u64 << (width - 1);
        let mask = u64::MAX >> (64 - width);
        let maximum_significand = u64::MAX << (64 - (width - 1));
        let integer_max = normal(false, width as i16 - 2, maximum_significand);
        let integer_min = normal(true, width as i16 - 1, J);
        for rc in 0..4 {
            for truncate in [false, true] {
                check(
                    store_integer(integer_max, format, control(rc), truncate).unwrap(),
                    Some(sign_bit - 1),
                    0,
                );
                check(
                    store_integer(integer_min, format, control(rc), truncate).unwrap(),
                    Some(sign_bit),
                    0,
                );
                check(
                    store_integer(raw(true, 0, 0), format, control(rc), truncate).unwrap(),
                    Some(0),
                    0,
                );
                check(
                    store_integer(normal(true, 0, J), format, control(rc), truncate).unwrap(),
                    Some(mask),
                    0,
                );
                for invalid in [
                    normal(false, width as i16 - 1, J),
                    normal(true, width as i16 - 1, J | (J >> (width - 1))),
                    raw(false, 0x7fff, J),
                    raw(true, 0x7fff, J | (J >> 1)),
                    raw(false, 0x7fff, J | 1),
                ] {
                    check(
                        store_integer(invalid, format, control(rc), truncate).unwrap(),
                        Some(sign_bit),
                        IM,
                    );
                    check(
                        store_integer(invalid, format, control(rc) & !IM, truncate).unwrap(),
                        None,
                        IM,
                    );
                }
            }
        }
    }
}

#[test]
fn integer_rounding_and_fisttp_truncation() {
    for (format, mask) in [
        (IntFormat::I16, 0xffff),
        (IntFormat::I32, 0xffff_ffff),
        (IntFormat::I64, u64::MAX),
    ] {
        for (exponent, significand, lower, nearest) in [
            (-1, J, 0, 0),               // 0.5
            (0, J | (J >> 1), 1, 2),     // 1.5
            (1, J | (J >> 2), 2, 2),     // 2.5
            (1, J | (J >> 2) | 1, 2, 3), // immediately above 2.5
        ] {
            for sign in [false, true] {
                let source = normal(sign, exponent, significand);
                let encode = |magnitude: u64| {
                    if sign {
                        magnitude.wrapping_neg() & mask
                    } else {
                        magnitude
                    }
                };
                let modes = [
                    nearest,
                    lower + u64::from(sign),
                    lower + u64::from(!sign),
                    lower,
                ];
                for (rc, expected) in modes.into_iter().enumerate() {
                    let cw = control(rc as u16);
                    check(
                        store_integer(source, format, cw, false).unwrap(),
                        Some(encode(expected)),
                        PM,
                    );
                    check(
                        store_integer(source, format, cw, true).unwrap(),
                        Some(encode(lower)),
                        PM,
                    );
                    // The x87 precision exception is reported after storing
                    // the rounded memory operand, even when it is unmasked.
                    check(
                        store_integer(source, format, cw & !PM, false).unwrap(),
                        Some(encode(expected)),
                        PM,
                    );
                }
            }
        }
    }
}

#[test]
fn unmasked_float_precision_commits_memory_result() {
    for (format, midpoint, one) in [
        (FloatFormat::Binary32, 1u64 << 39, 0x3f80_0000),
        (FloatFormat::Binary64, 1u64 << 10, 0x3ff0_0000_0000_0000),
    ] {
        // Nearest-even rounds the midpoint toward 1; upward rounding stores
        // the next representable value. The precision mask does not suppress
        // either result.
        let source = normal(false, 0, J | midpoint);
        check(
            store_float(source, format, control(0) & !PM).unwrap(),
            Some(one),
            PM,
        );
        let upward = store_float(source, format, control(2) & !PM).unwrap();
        check(upward, Some(one + 1), PM);
        assert!(upward.rounded_up);
    }
}

#[test]
fn tininess_uses_destination_precision_with_unbounded_exponent() {
    // These exact binary80 values are halfway or one-quarter of a subnormal
    // unit below the target's smallest normal. The half-unit value is still
    // tiny when rounded at target precision with unbounded exponent. The
    // quarter-unit value rounds to the normal boundary in that preliminary
    // test, so only precision is raised even though both stores are identical.
    for (format, exponent, half_sig, quarter_sig, min_normal) in [
        (
            FloatFormat::Binary32,
            -127,
            0xffffff0000000000,
            0xffffff8000000000,
            0x00800000,
        ),
        (
            FloatFormat::Binary64,
            -1023,
            0xfffffffffffff800,
            0xfffffffffffffc00,
            0x0010000000000000,
        ),
    ] {
        let tiny = normal(false, exponent, half_sig);
        let not_tiny = normal(false, exponent, quarter_sig);
        check(
            store_float(tiny, format, DEFAULT_CONTROL).unwrap(),
            Some(min_normal),
            UM | PM,
        );
        check(
            store_float(tiny, format, DEFAULT_CONTROL & !UM).unwrap(),
            None,
            UM,
        );
        check(
            store_float(not_tiny, format, DEFAULT_CONTROL).unwrap(),
            Some(min_normal),
            PM,
        );
        check(
            store_float(not_tiny, format, DEFAULT_CONTROL & !UM).unwrap(),
            Some(min_normal),
            PM,
        );
    }
}

#[test]
fn overflow_is_decided_after_unbounded_precision_rounding() {
    for (format, exponent, max_sig, half, max_value, infinity) in [
        (
            FloatFormat::Binary32,
            127,
            0xffffff0000000000,
            1u64 << 39,
            0x7f7fffff,
            0x7f800000,
        ),
        (
            FloatFormat::Binary64,
            1023,
            0xfffffffffffff800,
            1u64 << 10,
            0x7fefffffffffffff,
            0x7ff0000000000000,
        ),
    ] {
        let below = normal(false, exponent, max_sig + half / 2);
        let tie = normal(false, exponent, max_sig + half);
        check(
            store_float(below, format, DEFAULT_CONTROL & !OM).unwrap(),
            Some(max_value),
            PM,
        );
        check(
            store_float(tie, format, DEFAULT_CONTROL).unwrap(),
            Some(infinity),
            OM | PM,
        );
        check(
            store_float(tie, format, DEFAULT_CONTROL & !OM).unwrap(),
            None,
            OM,
        );
    }
}

#[test]
fn integer_range_is_checked_after_rounding_not_before() {
    // +32767.5 rounds to invalid +32768 under RN, while RZ stores +32767.
    let positive = normal(false, 14, 0xffff000000000000);
    check(
        store_integer(positive, IntFormat::I16, control(0), false).unwrap(),
        Some(0x8000),
        IM,
    );
    check(
        store_integer(positive, IntFormat::I16, control(3), false).unwrap(),
        Some(0x7fff),
        PM,
    );
    // -32768.5 is an RN-even tie to the in-range minimum, but RD overflows.
    let negative = normal(true, 15, J | (1u64 << 47));
    check(
        store_integer(negative, IntFormat::I16, control(0), false).unwrap(),
        Some(0x8000),
        PM,
    );
    check(
        store_integer(negative, IntFormat::I16, control(1) & !IM, false).unwrap(),
        None,
        IM,
    );
}

#[test]
fn raw_restored_pseudo_denormal_is_explicitly_outside_model() {
    // The numerical value of this legacy encoding is documented. The model
    // still refuses raw-restored pseudo-denormal store semantics because
    // instruction-specific vendor behavior was not established.
    let pseudo = raw(false, 0, J);
    assert_eq!(
        store_float(pseudo, FloatFormat::Binary32, DEFAULT_CONTROL),
        Err(ConversionError::UnsupportedCase)
    );
    assert_eq!(
        store_integer(pseudo, IntFormat::I64, DEFAULT_CONTROL, false),
        Err(ConversionError::UnsupportedCase)
    );
    let unsupported = raw(false, 1, 1);
    check(
        store_integer(unsupported, IntFormat::I64, DEFAULT_CONTROL, false).unwrap(),
        Some(1u64 << 63),
        IM,
    );
    check(
        store_integer(unsupported, IntFormat::I64, DEFAULT_CONTROL & !IM, false).unwrap(),
        None,
        IM,
    );
}

#[test]
fn true_extended_denormal_store_raises_target_range_or_precision_not_de() {
    let tiny = raw(false, 0, 1);
    for format in [FloatFormat::Binary32, FloatFormat::Binary64] {
        check(
            store_float(tiny, format, DEFAULT_CONTROL).unwrap(),
            Some(0),
            UM | PM,
        );
        check(
            store_float(tiny, format, DEFAULT_CONTROL & !UM).unwrap(),
            None,
            UM,
        );
    }
    for format in [IntFormat::I16, IntFormat::I32, IntFormat::I64] {
        check(
            store_integer(tiny, format, DEFAULT_CONTROL, false).unwrap(),
            Some(0),
            PM,
        );
        check(
            store_integer(tiny, format, control(2), false).unwrap(),
            Some(1),
            PM,
        );
    }
}
