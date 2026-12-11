// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in VOP1 fixtures.
//!
//! `vector-unary.s` complements the lane, swaps it with the complement in odd
//! lanes under a partial EXEC mask and folds the three bit scans of both values.
//! `vector-round.s` rounds the lane toward zero, up and to nearest even, then
//! rounds it down in even lanes only and folds a rounded literal.
//! `vop1-floor-rpi-cover.s` converts the lane and two literals with floor and
//! nearest-integer rounding. `vop1-f32-fract-frexp.s` folds the fractional
//! part, the binary significant and the free exponent. `vop1-f16-conversions.s`
//! folds the six binary16 conversions and four directed constants.
//! `vop1-half-rounding-cover.s` folds the four binary16 rounding forms, two
//! distinct packed saturations and the three fract/frexp forms.
//!
//! The expected words below come from those listings and the public RDNA 2 ISA
//! guide: 12.8 for VOP1 (printed pages 138-149) and 6.4 for the pinned round
//! and denormal modes. They are not taken from the reference interpreter, the
//! compiler or the decoder. Every fixture writes every lane's dword, so the
//! zeroed output fill cannot leak into an expectation. Inputs avoid NaN, which
//! the guide does not define for these forms and the references refuse.
//!
//! `the_vop1_fixtures_match_the_hand_derived_output` is the headless CPU case;
//! `the_vop1_fixtures_match_on_native_metal` is the ignored Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

/// Exact widening of a binary16 normal, subnormal, zero or infinity.
fn f16_to_f64(half: u16) -> f64 {
    let sign = if half & 0x8000 != 0 { -1.0 } else { 1.0 };
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = f64::from(half & 0x3ff);
    if raw_exp == 0x1f {
        assert_eq!(fraction, 0.0, "NaN input is outside the verified domain");
        return sign * f64::INFINITY;
    }
    if raw_exp == 0 {
        return sign * fraction * 2f64.powi(-24);
    }
    sign * (1024.0 + fraction) * 2f64.powi(i32::from(raw_exp) - 25)
}

/// Binary16 encoding with round-to-nearest-even, from the exact binary64 value.
/// The guide pins round mode 0 (nearest even) and allows denormals (6.4).
fn f64_to_f16_rne(value: f64) -> u16 {
    assert!(!value.is_nan(), "NaN result is outside the verified domain");
    let sign = if value.is_sign_negative() {
        0x8000u16
    } else {
        0
    };
    let magnitude = value.abs();
    if magnitude.is_infinite() || magnitude >= 65520.0 {
        return sign | 0x7c00;
    }
    if magnitude == 0.0 {
        return sign;
    }
    let bits = magnitude.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32 - 1023;
    // A binary16 value is normal from 2^-14 upward. The binary64 exponent of
    // the smallest normal value is -14, so the threshold is the magnitude, not
    // the exponent alone.
    let normal = magnitude >= 2f64.powi(-14);
    let unit_exponent = if normal { exponent } else { -14 } - 10;
    let units = (magnitude / 2f64.powi(unit_exponent)).round_ties_even() as u64;
    if normal {
        if units == 2048 {
            let next = exponent + 1;
            assert!(next <= 15, "binary16 overflow escaped the infinity check");
            return sign | (((next + 15) as u16) << 10);
        }
        return sign | (((exponent + 15) as u16) << 10) | (units as u16 & 0x3ff);
    }
    if units >= 1024 {
        return sign | 0x0400;
    }
    sign | units as u16
}

/// `v_cvt_f16_f32`: round the binary32 lane to binary16.
fn f32_to_f16_rne(bits: u32) -> u16 {
    f64_to_f16_rne(f64::from(f32::from_bits(bits)))
}

/// `v_cvt_f32_f16`: widen the low binary16 half exactly.
fn f16_to_f32_bits(half: u16) -> u32 {
    let sign = u32::from(half & 0x8000) << 16;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        assert_eq!(fraction, 0, "NaN input is outside the verified domain");
        return sign | 0x7f80_0000;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return sign;
        }
        let mut significand = fraction;
        let mut exponent = -24i32;
        while significand % 2 == 0 {
            significand /= 2;
            exponent += 1;
        }
        let top = 31 - significand.leading_zeros();
        let unbiased = exponent + top as i32;
        return sign
            | (((unbiased + 127) as u32) << 23)
            | ((significand << (23 - top)) & 0x7f_ffff);
    }
    sign | ((u32::from(raw_exp) + 112) << 23) | (fraction << 13)
}

/// `v_cvt_u16_f16`: truncate toward zero and saturate to 0..65535.
fn f16_to_u16_sat(half: u16) -> u16 {
    let value = f16_to_f64(half);
    if value.is_nan() {
        return 0;
    }
    value.trunc().clamp(0.0, 65535.0) as u16
}

/// `v_cvt_i16_f16`: truncate toward zero and saturate to -32768..32767.
fn f16_to_i16_sat(half: u16) -> u16 {
    let value = f16_to_f64(half);
    if value.is_nan() {
        return 0;
    }
    value.trunc().clamp(-32768.0, 32767.0) as i16 as u16
}

/// One of the four binary16 rounding forms. Every binary16 value at or above
/// 1024 is integral already, so the result stays exact.
fn f16_round(half: u16, mode: u8) -> u16 {
    let value = f16_to_f64(half);
    if value.is_infinite() {
        return half;
    }
    let rounded = match mode {
        0 => value.trunc(),
        1 => value.floor(),
        2 => value.ceil(),
        _ => value.round_ties_even(),
    };
    f64_to_f16_rne(rounded)
}

/// `v_fract_f16`: `S0 - floor(S0)` with the DX rule, encoded back to binary16.
fn f16_fract(half: u16) -> u16 {
    let value = f16_to_f64(half);
    if value.is_infinite() {
        return 0;
    }
    f64_to_f16_rne(value - value.floor())
}

/// `v_frexp_mant_f16`: normalized significant in [-1, -0.5] or [0.5, 1).
fn f16_mant(half: u16) -> u16 {
    let sign = half & 0x8000;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = half & 0x3ff;
    if raw_exp == 0x1f {
        return half;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return half;
        }
        let mut significand = fraction;
        while significand & 0x400 == 0 {
            significand <<= 1;
        }
        return sign | (14 << 10) | (significand & 0x3ff);
    }
    sign | (14 << 10) | fraction
}

/// `v_frexp_exp_i16_f16`: free exponent, zero for zero and infinity, in the
/// low 16 bits of the zero-extended destination.
fn f16_exp(half: u16) -> u16 {
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = half & 0x3ff;
    if raw_exp == 0x1f {
        return 0;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return 0;
        }
        let mut significand = fraction;
        let mut shift = 0i32;
        while significand & 0x400 == 0 {
            significand <<= 1;
            shift += 1;
        }
        return (-13 - shift) as i16 as u16;
    }
    ((raw_exp as i32) - 14) as i16 as u16
}

/// `v_sat_pk_u8_i16`: clamp each packed signed 16-bit lane to [-128, 127] and
/// pack the two bytes with the upper destination half zero.
fn sat_pk(source: u32) -> u32 {
    let saturate =
        |lane: u32| -> u32 { (i32::from(lane as u16 as i16).clamp(-128, 127) as i8 as u8) as u32 };
    saturate(source & 0xffff) | (saturate(source >> 16) << 8)
}

const UNARY_INPUT: [u32; 16] = [
    0,
    u32::MAX,
    1,
    0x8000_0000,
    0x0000_ffff,
    0x1234_5678,
    0x0fff_ffff,
    0xffff_fffe,
    0x4000_0000,
    0x7fff_ffff,
    0x0000_0002,
    0x5555_5555,
    0xaaaa_aaaa,
    0x00ff_ffff,
    0x8000_0001,
    0x0080_0000,
];

fn unary_input(len: usize) -> Vec<u32> {
    UNARY_INPUT.iter().copied().cycle().take(len).collect()
}

fn bfrev(source: u32) -> u32 {
    source.reverse_bits()
}

/// Count leading zeros, or all ones for zero (guide 12.8).
fn ffbh_u32(source: u32) -> u32 {
    if source == 0 {
        u32::MAX
    } else {
        source.leading_zeros()
    }
}

/// Count trailing zeros, or all ones for zero (guide 12.8).
fn ffbl_b32(source: u32) -> u32 {
    if source == 0 {
        u32::MAX
    } else {
        source.trailing_zeros()
    }
}

/// Count leading bits equal to the sign bit, all ones if every bit matches.
fn ffbh_i32(source: u32) -> u32 {
    let sign = source >> 31;
    for i in 1..32 {
        if (source >> (31 - i)) & 1 != sign {
            return i;
        }
    }
    u32::MAX
}

/// `vector-unary.s`: odd lanes swap `x` with `~x` under EXEC `0xaaaaaaaa`.
fn unary_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .enumerate()
        .map(|(lane, &x)| {
            let (first, second) = if lane % 2 == 1 { (!x, x) } else { (x, !x) };
            bfrev(first) ^ ffbh_u32(second) ^ ffbl_b32(first) ^ ffbh_i32(second)
        })
        .collect()
}

/// Directed binary32 values without NaN: zeros, ties, subnormals, normals and
/// infinities.
const ROUND_INPUT: [u32; 32] = [
    0x0000_0000,
    0x8000_0000,
    0x3f00_0000,
    0xbf00_0000,
    0x3fc0_0000,
    0xbfc0_0000,
    0x4020_0000,
    0xc020_0000,
    0x4060_0000,
    0xc060_0000,
    0x3f80_0000,
    0xbf80_0000,
    0x4000_0000,
    0xc000_0000,
    0x7149_f2ca,
    0xf149_f2ca,
    0x0080_0000,
    0x8080_0000,
    0x0000_0001,
    0x8000_0001,
    0x0000_0003,
    0x8000_0003,
    0x4b00_0000,
    0x4b00_0001,
    0x0da2_4260,
    0x8da2_4260,
    0x7f80_0000,
    0xff80_0000,
    0x3e80_0000,
    0xbe80_0000,
    0x42c9_0000,
    0xc2c9_0000,
];

fn round_input(len: usize) -> Vec<u32> {
    ROUND_INPUT.iter().copied().cycle().take(len).collect()
}

/// `vector-round.s`: trunc, ceil, then floor in even lanes only and rndne in
/// the rest, folded with `rndne(2.5) = 2.0`.
fn round_expected(data: &[u32]) -> Vec<u32> {
    let constant = f64_to_f32_bits(0.5_f64.floor() + 2.0);
    data.iter()
        .enumerate()
        .map(|(lane, &word)| {
            let value = f64::from(f32::from_bits(word));
            let trunc = f64_to_f32_bits(value.trunc());
            let ceil = f64_to_f32_bits(value.ceil());
            let last = if lane % 2 == 0 {
                f64_to_f32_bits(value.floor())
            } else {
                f64_to_f32_bits(value.round_ties_even())
            };
            trunc ^ ceil ^ last ^ constant
        })
        .collect()
}

/// Exact binary64 to binary32 round-to-nearest-even through the host value,
/// which is exact for the integral results here.
fn f64_to_f32_bits(value: f64) -> u32 {
    (value as f32).to_bits()
}

/// Directed binary32 values for the floor/nearest conversions.
const FLR_INPUT: [u32; 20] = [
    0x0000_0000,
    0x8000_0000,
    0x3f00_0000,
    0xbf00_0000,
    0x3fc0_0000,
    0xbfc0_0000,
    0x4020_0000,
    0xc020_0000,
    0xbe80_0000,
    0x3f40_0000,
    0x7149_f2ca,
    0xf149_f2ca,
    0x0000_0001,
    0x8000_0001,
    0x4f00_0000,
    0xcf00_0000,
    0x4f00_0001,
    0xcf00_0001,
    0x47f1_20c5,
    0xc7f1_20c5,
];

fn flr_input(len: usize) -> Vec<u32> {
    FLR_INPUT.iter().copied().cycle().take(len).collect()
}

/// `v_cvt_flr_i32_f32`: floor, then the bounded saturating integer conversion.
fn cvt_flr(value: f64) -> u32 {
    let floored = value.floor();
    if floored >= 2_147_483_647.0 {
        0x7fff_ffff
    } else if floored <= -2_147_483_648.0 {
        0x8000_0000
    } else {
        floored as i32 as u32
    }
}

/// `v_cvt_rpi_i32_f32`: nearest integer, ties toward +infinity, then saturate.
fn cvt_rpi(value: f64) -> u32 {
    let rounded = (value + 0.5).floor();
    if rounded >= 2_147_483_647.0 {
        0x7fff_ffff
    } else if rounded <= -2_147_483_648.0 {
        0x8000_0000
    } else {
        rounded as i32 as u32
    }
}

/// `vop1-floor-rpi-cover.s`: the lane conversions fold with floor(-3.140625)
/// = -4 and nearest(1.5) = 2.
fn flr_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&word| {
            let value = f64::from(f32::from_bits(word));
            cvt_flr(value) ^ cvt_rpi(value) ^ (-4i32 as u32) ^ 2
        })
        .collect()
}

/// Directed finite binary32 values for the fractional part and frexp forms.
const FRACT_INPUT: [u32; 32] = [
    0x0000_0000,
    0x8000_0000,
    0x3e80_0000,
    0xbe80_0000,
    0x3f00_0000,
    0xbf00_0000,
    0x3fc0_0000,
    0xbfc0_0000,
    0x4010_0000,
    0xc010_0000,
    0x4040_0000,
    0xc040_0000,
    0x0da2_4260,
    0x8da2_4260,
    0x0000_0001,
    0x8000_0001,
    0x007f_ffff,
    0x807f_ffff,
    0x0080_0000,
    0x8080_0000,
    0x3f80_0000,
    0xbf80_0000,
    0x47f1_20c5,
    0xc7f1_20c5,
    0x4b00_0001,
    0x3f40_0000,
    0xbf40_0000,
    0x42c9_0000,
    0xc2c9_0000,
    0x7149_f2ca,
    0xf149_f2ca,
    0x477f_e000,
];

fn fract_input(len: usize) -> Vec<u32> {
    FRACT_INPUT.iter().copied().cycle().take(len).collect()
}

/// `v_fract_f32`: `S0 - floor(S0)` rounded once to binary32.
fn f32_fract(bits: u32) -> u32 {
    let value = f64::from(f32::from_bits(bits));
    f64_to_f32_bits(value - value.floor())
}

/// `v_frexp_mant_f32`: normalized significant in [-1, -0.5] or [0.5, 1).
fn f32_mant(bits: u32) -> u32 {
    let sign = bits & 0x8000_0000;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return bits;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return bits;
        }
        let mut significand = fraction;
        while significand & 0x80_0000 == 0 {
            significand <<= 1;
        }
        return sign | (126 << 23) | (significand & 0x7f_ffff);
    }
    sign | (126 << 23) | fraction
}

/// `v_frexp_exp_i32_f32`: free exponent, zero for zero, infinity and NaN.
fn f32_exp(bits: u32) -> u32 {
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return 0;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return 0;
        }
        let mut significand = fraction;
        let mut shift = 0i32;
        while significand & 0x80_0000 == 0 {
            significand <<= 1;
            shift += 1;
        }
        return (-125 - shift) as u32;
    }
    (raw_exp as i32 - 126) as u32
}

fn fract_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&bits| f32_fract(bits) ^ f32_mant(bits) ^ f32_exp(bits))
        .collect()
}

/// Directed finite binary16 patterns: zeros, ties, subnormals and normals.
/// Infinity is left out because the guide gives no fractional part for it and
/// the reference refuses it.
const HALF_INPUT: [u16; 32] = [
    0x0000, 0x8000, 0x3c00, 0xbc00, 0x4000, 0xc000, 0x3800, 0xb800, 0x0001, 0x8001, 0x03ff, 0x83ff,
    0x0400, 0x8400, 0x7bff, 0xfbff, 0x4580, 0xc580, 0x3555, 0xb555, 0x4900, 0xc900, 0x4200, 0xc200,
    0x3c01, 0xbc01, 0x7bfe, 0xfbfe, 0x0401, 0x8401, 0x7a00, 0xfa00,
];

fn half_input(len: usize) -> Vec<u32> {
    (0..len)
        .map(|lane| u32::from(HALF_INPUT[lane % HALF_INPUT.len()]))
        .collect()
}

/// `vop1-half-rounding-cover.s`: four rounding forms, the two packed
/// saturations of `0x7fff0080` and `0xff808001`, and the three fract/frexp
/// forms.
fn half_rounding_expected(data: &[u32]) -> Vec<u32> {
    let saturated = sat_pk(0x7fff_0080) ^ sat_pk(0xff80_8001);
    data.iter()
        .map(|&word| {
            let half = word as u16;
            u32::from(f16_round(half, 0))
                ^ u32::from(f16_round(half, 1))
                ^ u32::from(f16_round(half, 2))
                ^ u32::from(f16_round(half, 3))
                ^ saturated
                ^ u32::from(f16_fract(half))
                ^ u32::from(f16_mant(half))
                ^ u32::from(f16_exp(half))
        })
        .collect()
}

/// Directed binary16 patterns with the same shape for the conversion fixture.
const CONVERT_INPUT: [u16; 32] = [
    0x0000, 0x8000, 0x3c00, 0xbc00, 0x4000, 0xc000, 0x3800, 0xb800, 0x7bff, 0xfbff, 0x0400, 0x8400,
    0x0001, 0x8001, 0x3555, 0xb555, 0x4200, 0xc200, 0x4900, 0xc900, 0x3c01, 0xbc01, 0x7a00, 0xfa00,
    0x3e00, 0xbe00, 0x2000, 0xa000, 0x7c00, 0xfc00, 0x3400, 0xb400,
];

/// The lane word is a normal binary32 near 1.0 whose low half is the chosen
/// binary16 pattern, so both source classes stay inside their verified domain.
fn convert_input(len: usize) -> Vec<u32> {
    (0..len)
        .map(|lane| 0x3f80_0000 | u32::from(CONVERT_INPUT[lane % CONVERT_INPUT.len()]))
        .collect()
}

/// `vop1-f16-conversions.s`: the six conversions fold with the four directed
/// constants built into the listing.
fn f16_conversions_expected(data: &[u32]) -> Vec<u32> {
    let constants = u32::from(f64_to_f16_rne(65520.0))
        ^ u32::from(f64_to_f16_rne(2f64.powi(-24)))
        ^ u32::from(f64_to_f16_rne(1.0))
        ^ u32::from(f64_to_f16_rne(65535.0))
        ^ u32::from(f64_to_f16_rne(-32768.0));
    data.iter()
        .map(|&word| {
            let half = word as u16;
            let from_binary32 = u32::from(f32_to_f16_rne(word));
            let widen = f16_to_f32_bits(half);
            let unsigned = u32::from(f16_to_u16_sat(half));
            let signed = u32::from(f16_to_i16_sat(half));
            from_binary32 ^ widen ^ unsigned ^ signed ^ constants
        })
        .collect()
}

/// The lane input is not read by `vop1-operand-sources.s`, which folds only
/// operand-selector results.
fn operand_input(len: usize) -> Vec<u32> {
    vec![0; len]
}

/// `vop1-operand-sources.s`, derived from guide Table 20 and section 12.8:
/// `~0x00ff00ff` (vcc_hi) = 0xff00ff00, `brev(0xdeadbeef)` (m0) = 0xf77db57b,
/// `~0` (NULL) = 0xffffffff, trunc(0.5) = 0, ceil(-0.5) = 0x80000000,
/// floor(1.0) = 0x3f800000, rndne(-1.0) = 0xbf800000, fract(2.0) = 0,
/// cvt_f32_f16(4.0) = 0x40800000, cvt_f16_f32(1.0) = 0x3c00 and
/// trunc_f16(-0.5) = -0.0h = 0x8000. Their XOR is 0xb7020984.
fn operand_sources_expected(data: &[u32]) -> Vec<u32> {
    vec![0xb702_0984; data.len()]
}

struct Case {
    name: &'static str,
    forms: &'static [&'static str],
    len: usize,
    input: fn(usize) -> Vec<u32>,
    expected: fn(&[u32]) -> Vec<u32>,
    bytes: &'static [u8],
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "vector-unary",
            forms: &[
                "v_not_b32",
                "v_bfrev_b32",
                "v_ffbh_u32",
                "v_ffbl_b32",
                "v_ffbh_i32",
                "v_swap_b32",
            ],
            len: 64,
            input: unary_input,
            expected: unary_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vector-unary.bin"),
        },
        Case {
            name: "vector-round",
            forms: &["v_trunc_f32", "v_ceil_f32", "v_rndne_f32", "v_floor_f32"],
            len: 64,
            input: round_input,
            expected: round_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vector-round.bin"),
        },
        Case {
            name: "vop1-floor-rpi-cover",
            forms: &["v_cvt_flr_i32_f32", "v_cvt_rpi_i32_f32"],
            len: 64,
            input: flr_input,
            expected: flr_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vop1-floor-rpi-cover.bin"),
        },
        Case {
            name: "vop1-f32-fract-frexp",
            forms: &["v_fract_f32", "v_frexp_mant_f32", "v_frexp_exp_i32_f32"],
            len: 64,
            input: fract_input,
            expected: fract_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vop1-f32-fract-frexp.bin"),
        },
        Case {
            name: "vop1-half-rounding-cover",
            forms: &[
                "v_trunc_f16",
                "v_floor_f16",
                "v_ceil_f16",
                "v_rndne_f16",
                "v_sat_pk_u8_i16",
                "v_fract_f16",
                "v_frexp_mant_f16",
                "v_frexp_exp_i16_f16",
            ],
            len: 64,
            input: half_input,
            expected: half_rounding_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vop1-half-rounding-cover.bin"),
        },
        Case {
            name: "vop1-operand-sources",
            forms: &[
                "v_not_b32",
                "v_bfrev_b32",
                "v_trunc_f32",
                "v_ceil_f32",
                "v_floor_f32",
                "v_rndne_f32",
                "v_fract_f32",
                "v_cvt_f32_f16",
                "v_cvt_f16_f32",
                "v_trunc_f16",
            ],
            len: 64,
            input: operand_input,
            expected: operand_sources_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vop1-operand-sources.bin"),
        },
        Case {
            name: "vop1-f16-conversions",
            forms: &[
                "v_cvt_f16_f32",
                "v_cvt_f32_f16",
                "v_cvt_f16_u16",
                "v_cvt_f16_i16",
                "v_cvt_u16_f16",
                "v_cvt_i16_f16",
            ],
            len: 64,
            input: convert_input,
            expected: f16_conversions_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vop1-f16-conversions.bin"),
        },
    ]
}

/// Every promoted row is exercised by at least one case.
fn covered_forms() -> Vec<&'static str> {
    let mut forms: Vec<&'static str> = cases()
        .iter()
        .flat_map(|case| case.forms)
        .copied()
        .collect();
    forms.sort_unstable();
    forms.dedup();
    forms
}

#[test]
fn the_vop1_fixtures_match_the_hand_derived_output() {
    assert_eq!(
        covered_forms(),
        [
            "v_bfrev_b32",
            "v_ceil_f16",
            "v_ceil_f32",
            "v_cvt_f16_f32",
            "v_cvt_f16_i16",
            "v_cvt_f16_u16",
            "v_cvt_f32_f16",
            "v_cvt_flr_i32_f32",
            "v_cvt_i16_f16",
            "v_cvt_rpi_i32_f32",
            "v_cvt_u16_f16",
            "v_ffbh_i32",
            "v_ffbh_u32",
            "v_ffbl_b32",
            "v_floor_f16",
            "v_floor_f32",
            "v_fract_f16",
            "v_fract_f32",
            "v_frexp_exp_i16_f16",
            "v_frexp_exp_i32_f32",
            "v_frexp_mant_f16",
            "v_frexp_mant_f32",
            "v_not_b32",
            "v_rndne_f16",
            "v_rndne_f32",
            "v_sat_pk_u8_i16",
            "v_swap_b32",
            "v_trunc_f16",
            "v_trunc_f32",
        ]
    );
    for case in cases() {
        let data = (case.input)(case.len);
        let expected = (case.expected)(&data);
        let actual = xenora_ref::execute(case.bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_vop1_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    for case in cases() {
        let compiled = compile(Architecture::Gfx1030, case.bytes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        let data = (case.input)(case.len);
        let expected = (case.expected)(&data);
        let actual = gpu
            .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} Metal words", case.name, expected.len());
    }
}
