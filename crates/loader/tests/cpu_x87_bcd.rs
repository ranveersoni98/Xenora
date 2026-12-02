// SPDX-License-Identifier: GPL-3.0-or-later

//! Architectural known answers for the packed-decimal conversion boundary.
//! Intel SDM, Vol. 1 §§4.7, 4.9.2, 8.1.5, 8.5.6 and Vol. 2 FBLD/FBSTP:
//! https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html
//! AMD64 APM, Vol. 1, publication 24592, §§6.3.2.3, 6.3.4.3, 6.8.4:
//! https://docs.amd.com/api/khub/documents/sfvvekC9mDflu6vd3R0NXA/content
//! These expectations are synthetic, with no comparison to Xbox hardware.

use xenora_loader::cpu::x87_conversion::{BcdStoreResult, ConversionError, load_bcd, store_bcd};

const IE: u16 = 1;
const DE: u16 = 2;
const PE: u16 = 32;
const J: u64 = 1 << 63;
const INDEFINITE: [u8; 10] = [0, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0xff];
const MAX_BCD: [u8; 10] = [0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0];
const BELOW_MAX_BCD: [u8; 10] = [0x98, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0x99, 0];

fn binary80(exponent_and_sign: u16, significand: u64) -> [u8; 10] {
    let mut result = [0; 10];
    result[..8].copy_from_slice(&significand.to_le_bytes());
    result[8..].copy_from_slice(&exponent_and_sign.to_le_bytes());
    result
}

fn cw(pc: u16, rc: u16) -> u16 {
    0x007f | (pc << 8) | (rc << 10)
}

fn answer(value: Option<[u8; 10]>, exceptions: u16, rounded_up: bool) -> BcdStoreResult {
    BcdStoreResult {
        value,
        exceptions,
        rounded_up,
    }
}

fn signed_bcd(mut bcd: [u8; 10], negative: bool) -> [u8; 10] {
    bcd[9] = if negative { 0x80 } else { 0 };
    bcd
}

fn small_bcd(digit: u8, negative: bool) -> [u8; 10] {
    signed_bcd([digit, 0, 0, 0, 0, 0, 0, 0, 0, 0], negative)
}

#[test]
fn all_valid_digits_in_all_positions_load_and_store_exactly() {
    // Ten rotations of an 18-digit numeral expose each of the ten
    // decimal digits in each of the eighteen positions. These binary80
    // literals are independently obtained from the decimal integer N:
    // exponent = floor(log2(N)), significand = N * 2^(63-exponent).
    let cases = [
        (
            [0x67, 0x45, 0x23, 0x01, 0x89, 0x67, 0x45, 0x23, 0x01, 0],
            0x4034,
            0xaf71_5175_ad2e_1c00,
        ),
        (
            [0x78, 0x56, 0x34, 0x12, 0x90, 0x78, 0x56, 0x34, 0x12, 0],
            0x4037,
            0xdb4d_a5d3_1879_a700,
        ),
        (
            [0x89, 0x67, 0x45, 0x23, 0x01, 0x89, 0x67, 0x45, 0x23, 0],
            0x4038,
            0xd056_9035_a160_4540,
        ),
        (
            [0x90, 0x78, 0x56, 0x34, 0x12, 0x90, 0x78, 0x56, 0x34, 0],
            0x4039,
            0x9983_2422_4de1_5a40,
        ),
        (
            [0x01, 0x89, 0x67, 0x45, 0x23, 0x01, 0x89, 0x67, 0x45, 0],
            0x4039,
            0xcada_e5f8_454d_86a0,
        ),
        (
            [0x12, 0x90, 0x78, 0x56, 0x34, 0x12, 0x90, 0x78, 0x56, 0],
            0x4039,
            0xfc31_a1df_0307_4280,
        ),
        (
            [0x23, 0x01, 0x89, 0x67, 0x45, 0x23, 0x01, 0x89, 0x67, 0],
            0x403a,
            0x96bf_1136_bfe4_4cb0,
        ),
        (
            [0x34, 0x12, 0x90, 0x78, 0x56, 0x34, 0x12, 0x90, 0x78, 0],
            0x403a,
            0xaf32_28c4_b96a_ff20,
        ),
        (
            [0x45, 0x23, 0x01, 0x89, 0x67, 0x45, 0x23, 0x01, 0x89, 0],
            0x403a,
            0xc5a5_a916_026d_f790,
        ),
        (
            [0x56, 0x34, 0x12, 0x90, 0x78, 0x56, 0x34, 0x12, 0x90, 0],
            0x403a,
            0xc81d_4108_664b_ac00,
        ),
        (MAX_BCD, 0x403a, 0xde0b_6b3a_763f_fff0),
    ];

    for (bcd, exponent, significand) in cases {
        for negative in [false, true] {
            let bcd = signed_bcd(bcd, negative);
            let expected = binary80(exponent | if negative { 0x8000 } else { 0 }, significand);

            // All 128 low-bit patterns in byte 9 are ignored during FBLD.
            for reserved in 0..=0x7f {
                let mut source = bcd;
                source[9] |= reserved;
                assert_eq!(load_bcd(source), Ok(expected), "source={source:02x?}");
            }
            for pc in 0..4 {
                for rc in 0..4 {
                    // Expected store is the canonical sign byte and all 18 digits.
                    for clear_mask in [0, IE | DE | PE] {
                        assert_eq!(
                            store_bcd(expected, cw(pc, rc) & !clear_mask).unwrap(),
                            answer(Some(bcd), 0, false)
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn load_and_store_preserve_both_zero_signs() {
    for negative in [false, true] {
        let bcd = small_bcd(0, negative);
        let expected = binary80(if negative { 0x8000 } else { 0 }, 0);
        for reserved in 0..=0x7f {
            let mut source = bcd;
            source[9] |= reserved;
            assert_eq!(load_bcd(source), Ok(expected));
        }
        for pc in 0..4 {
            for rc in 0..4 {
                assert_eq!(
                    store_bcd(expected, cw(pc, rc)).unwrap(),
                    answer(Some(bcd), 0, false)
                );
            }
        }
    }
}

#[test]
fn malformed_decimal_digits_are_a_model_error_in_any_nibble() {
    // Both manuals leave malformed digits undefined; the Xenora interface
    // reports UnsupportedCase for these inputs as a deterministic policy.
    for digit in 0x0a..=0x0f {
        for position in 0..18 {
            let mut source = [0; 10];
            source[position / 2] = digit << (4 * (position % 2));
            for sign in [0, 0xff] {
                source[9] = sign;
                assert_eq!(load_bcd(source), Err(ConversionError::UnsupportedCase));
            }
        }
    }
    assert_eq!(load_bcd(INDEFINITE), Err(ConversionError::UnsupportedCase));
}

#[test]
fn store_rounds_signed_ties_and_non_ties_without_precision_control() {
    // Each case identifies the truncated and nearest-even magnitudes.
    // Binary80 precision is higher than the destination's integer precision,
    // and the x87 PC field does not change FBSTP.
    for (exponent, significand, lower, nearest) in [
        (0x3ffd, J, 0, 0),                      // 0.25
        (0x3ffe, J, 0, 0),                      // 0.5
        (0x3ffe, J + 1, 0, 1),                  // 0.5 + 2^-64
        (0x3ffe, 0xc000_0000_0000_0000, 0, 1),  // 0.75
        (0x3fff, 0xc000_0000_0000_0000, 1, 2),  // 1.5
        (0x4000, 0xa000_0000_0000_0000, 2, 2),  // 2.5
        (0x4000, 0xe000_0000_0000_0000, 3, 4),  // 3.5
        (0x4002, 0x9800_0000_0000_0000, 9, 10), // 9.5
    ] {
        for negative in [false, true] {
            let source = binary80(exponent | if negative { 0x8000 } else { 0 }, significand);
            for pc in 0..4 {
                for rc in 0..4 {
                    let expected = match rc {
                        0 => nearest,
                        1 if negative => lower + 1,
                        2 if !negative => lower + 1,
                        _ => lower,
                    };
                    let decimal_byte = if expected == 10 { 0x10 } else { expected };
                    let expected_bcd = small_bcd(decimal_byte, negative);
                    for masks in [0, PE, DE | PE, IE | PE] {
                        assert_eq!(
                            store_bcd(source, cw(pc, rc) & !masks).unwrap(),
                            answer(Some(expected_bcd), PE, expected > lower),
                            "source={source:02x?}, PC={pc}, RC={rc}, clear={masks}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn store_tiny_true_and_pseudo_denormals_round_without_de() {
    // FBSTP's instruction-specific exceptions exclude DE. True and pseudo
    // denormals are nonzero values with magnitude less than any positive
    // integer, hence the only possible rounded magnitudes are zero and one.
    for significand in [1, J - 1, J, u64::MAX] {
        for negative in [false, true] {
            let source = binary80(if negative { 0x8000 } else { 0 }, significand);
            for pc in 0..4 {
                for rc in 0..4 {
                    let up = (negative && rc == 1) || (!negative && rc == 2);
                    for masks in [0, DE, PE, DE | PE] {
                        assert_eq!(
                            store_bcd(source, cw(pc, rc) & !masks).unwrap(),
                            answer(Some(small_bcd(u8::from(up), negative)), PE, up)
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn store_range_checked_after_rounding_with_invalid_priority() {
    // Around 10^18 the binary80 exponent is 59 and the ULP is 1/16.
    // M=10^18-1 has significand 0xde0b6b3a763ffff0. The valid bound is
    // odd, so the tie at M+0.5 rounds out in nearest-even, while M-0.5
    // rounds to the even M-1. Invalid conversion takes precedence over PE.
    let m = 0xde0b_6b3a_763f_fff0;
    for (sig, below, nearest, integral) in [
        (m - 16, 0, 0, true),  // M - 1
        (m - 8, 0, 0, false),  // M - 0.5
        (m - 1, 0, 1, false),  // M - 1/16
        (m, 1, 1, true),       // M
        (m + 1, 1, 1, false),  // M + 1/16
        (m + 7, 1, 1, false),  // M + 7/16
        (m + 8, 1, 2, false),  // M + 0.5
        (m + 15, 1, 2, false), // M + 15/16
        (m + 16, 2, 2, true),  // 10^18
        (m + 17, 2, 2, false), // 10^18 + 1/16
    ] {
        for negative in [false, true] {
            let source = binary80(0x403a | if negative { 0x8000 } else { 0 }, sig);
            for pc in 0..4 {
                for rc in 0..4 {
                    let rounded = if integral {
                        below
                    } else {
                        match rc {
                            0 => nearest,
                            1 if negative => below + 1,
                            2 if !negative => below + 1,
                            _ => below,
                        }
                    };
                    for mask in [0, IE, PE, IE | PE] {
                        let expected = match rounded {
                            0 => answer(
                                Some(signed_bcd(BELOW_MAX_BCD, negative)),
                                if integral { 0 } else { PE },
                                rounded > below,
                            ),
                            1 => answer(
                                Some(signed_bcd(MAX_BCD, negative)),
                                if integral { 0 } else { PE },
                                rounded > below,
                            ),
                            _ => answer(
                                if mask & IE == 0 {
                                    Some(INDEFINITE)
                                } else {
                                    None
                                },
                                IE,
                                false,
                            ),
                        };
                        assert_eq!(
                            store_bcd(source, cw(pc, rc) & !mask).unwrap(),
                            expected,
                            "negative={negative}, sig={sig:016x}, PC={pc}, RC={rc}, clear={mask}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn invalid_special_values_and_extreme_finite_store_indefinite_or_suppress() {
    for (exponent, significand) in [
        (0x7fff, J),                     // infinity
        (0x7fff, J + 1),                 // signaling NaN
        (0x7fff, 0xc000_0000_0000_0100), // quiet NaN
        (0x7fff, 0),                     // unsupported pseudo-infinity
        (0x7fff, 1),                     // unsupported pseudo-NaN
        (0x3fff, 1),                     // unsupported unnormal
        (0x403b, J),                     // 2^60, out of range
        (0x7ffe, u64::MAX),              // largest finite magnitude
    ] {
        for negative in [false, true] {
            let input = binary80(exponent | if negative { 0x8000 } else { 0 }, significand);
            for pc in 0..4 {
                for rc in 0..4 {
                    assert_eq!(
                        store_bcd(input, cw(pc, rc)).unwrap(),
                        answer(Some(INDEFINITE), IE, false)
                    );
                    assert_eq!(
                        store_bcd(input, cw(pc, rc) & !IE).unwrap(),
                        answer(None, IE, false)
                    );
                }
            }
        }
    }
}
