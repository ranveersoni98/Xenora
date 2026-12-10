// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent Wave32 checks for the five VOP3P packed binary16 forms of AMD
//! RDNA 2 ISA guide §12.10 (printed pages 164-165), encoded per §13.3.6 with
//! the per-half NEG and NEG_HI modifiers. The expected values are computed
//! from an exact integer model of IEEE binary16: operands are converted to
//! exact multiples of 2^-48 (or 2^-96 for products), the operation is carried
//! out exactly in 128-bit integers, and one round-to-nearest-even step
//! produces the binary16 bits on the guide's allow-denormals mode (guide 6.4,
//! printed page 47). Nothing here imports the production decoder, the
//! semantic registry, `xenora-ref`'s binary16 kernels or the independent
//! interpreter's evaluation.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, compile};

/// Opcode and mnemonic of each form, with the number of sources.
const FORMS: [(u32, &str, u32); 5] = [
    (14, "v_pk_fma_f16", 3),
    (15, "v_pk_add_f16", 2),
    (16, "v_pk_mul_f16", 2),
    (17, "v_pk_min_f16", 2),
    (18, "v_pk_max_f16", 2),
];

fn vgpr(index: u32) -> u32 {
    256 + index
}

/// VOP3P binary16 form with the default element-wise fields and the per-half
/// negate masks (`low_neg` bits 0-2 for NEG, `high_neg` bits 0-2 for NEG_HI).
fn packed_f16(op: u32, dst: u32, sources: &[u32], low_neg: u32, high_neg: u32) -> [u32; 2] {
    let src0 = vgpr(sources[0]);
    let src1 = vgpr(sources[1]);
    let src2 = if sources.len() == 3 {
        vgpr(sources[2])
    } else {
        128
    };
    [
        0xcc00_4000 | op << 16 | dst | high_neg << 8,
        src0 | src1 << 9 | src2 << 18 | 3 << 27 | low_neg << 29,
    ]
}

/// VOP3P binary16 form with explicit selection and clamp fields.
#[allow(clippy::too_many_arguments)]
fn packed_f16_select(
    op: u32,
    dst: u32,
    sources: &[u32],
    low_neg: u32,
    high_neg: u32,
    low: u32,
    high: u32,
    clamp: bool,
) -> [u32; 2] {
    let mut first =
        0xcc00_0000 | op << 16 | dst | ((high >> 2) & 1) << 14 | low << 11 | high_neg << 8;
    if clamp {
        first |= 1 << 15;
    }
    let src2 = if sources.len() == 3 {
        vgpr(sources[2])
    } else {
        128
    };
    [
        first,
        vgpr(sources[0])
            | vgpr(sources[1]) << 9
            | src2 << 18
            | ((high >> 1) & 1) << 28
            | (high & 1) << 27
            | low_neg << 29,
    ]
}

fn vmov(dst: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | dst << 17, value]
}

fn program(setup: &[[u32; 2]], alu: [u32; 2]) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    for instruction in setup {
        code.extend_from_slice(instruction);
    }
    code.extend_from_slice(&alu);
    code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
    words(&code)
}

/// The exact value of a finite or zero half in units of 2^-48, or `None` for
/// infinities and NaNs.
fn exact_units(bits: u16) -> Option<(bool, u128)> {
    let sign = bits & 0x8000 != 0;
    let raw_exp = i32::from((bits >> 10) & 0x1f);
    let fraction = u128::from(bits & 0x3ff);
    if raw_exp == 31 {
        return None;
    }
    let (mag, exp) = if raw_exp == 0 {
        (fraction, -24)
    } else {
        (1024 + fraction, raw_exp - 25)
    };
    let shift = exp + 48;
    Some((
        sign,
        if shift >= 0 {
            mag << shift as u32
        } else {
            mag >> (-shift) as u32
        },
    ))
}

/// Round `sign * mag * 2^exp` to binary16 with round-to-nearest-even.
fn round_exact(sign: bool, mag: u128, exp: i32) -> u16 {
    let s = if sign { 0x8000u16 } else { 0 };
    if mag == 0 {
        return s;
    }
    let h = 127 - mag.leading_zeros() as i32;
    let mut e = exp + h;
    if e > 15 {
        return s | 0x7c00;
    }
    if e >= -14 {
        let drop = h - 10;
        let mut mant;
        if drop > 0 {
            let d = drop as u32;
            mant = mag >> d;
            let rem = mag - (mant << d);
            let half = 1u128 << (d - 1);
            if rem > half || (rem == half && mant & 1 == 1) {
                mant += 1;
            }
        } else {
            mant = mag << (-drop) as u32;
        }
        if mant == 0x800 {
            mant = 0x400;
            e += 1;
        }
        if e > 15 {
            return s | 0x7c00;
        }
        return s | (((e + 15) as u16) << 10) | ((mant & 0x3ff) as u16);
    }
    let shift = exp + 24;
    let value;
    if shift >= 0 {
        value = mag << shift as u32;
    } else {
        let d = (-shift) as u32;
        if d >= 128 {
            value = 0;
        } else {
            let mut v = mag >> d;
            let rem = mag - (v << d);
            let half = 1u128 << (d - 1);
            if d > 0 && (rem > half || (rem == half && v & 1 == 1)) {
                v += 1;
            }
            value = v;
        }
    }
    if value > 1023 {
        return s | 0x0400;
    }
    s | (value as u16)
}

fn is_nan(bits: u16) -> bool {
    (bits >> 10) & 0x1f == 31 && bits & 0x3ff != 0
}
fn is_inf(bits: u16) -> bool {
    (bits >> 10) & 0x1f == 31 && bits & 0x3ff == 0
}
fn is_zero(bits: u16) -> bool {
    bits & 0x7fff == 0
}
fn negate(bits: u16, negate: bool) -> u16 {
    if negate { bits ^ 0x8000 } else { bits }
}

/// Exact addition of two non-NaN halves.
fn oracle_add(a: u16, b: u16) -> Option<u16> {
    if is_nan(a) || is_nan(b) {
        return None;
    }
    if is_inf(a) || is_inf(b) {
        if is_inf(a) && is_inf(b) && (a ^ b) & 0x8000 != 0 {
            return None;
        }
        return Some(if is_inf(a) { a } else { b });
    }
    let (sa, ua) = exact_units(a)?;
    let (sb, ub) = exact_units(b)?;
    if sa == sb {
        Some(round_exact(sa, ua + ub, -48))
    } else if ua == ub {
        Some(0)
    } else if ua > ub {
        Some(round_exact(sa, ua - ub, -48))
    } else {
        Some(round_exact(sb, ub - ua, -48))
    }
}

/// Exact multiplication of two non-NaN halves.
fn oracle_mul(a: u16, b: u16) -> Option<u16> {
    if is_nan(a) || is_nan(b) {
        return None;
    }
    let sign = (a ^ b) & 0x8000 != 0;
    if is_inf(a) || is_inf(b) {
        if is_zero(a) || is_zero(b) {
            return None;
        }
        return Some(if sign { 0xfc00 } else { 0x7c00 });
    }
    if is_zero(a) || is_zero(b) {
        return Some(if sign { 0x8000 } else { 0 });
    }
    let (_, ua) = exact_units(a)?;
    let (_, ub) = exact_units(b)?;
    Some(round_exact(sign, ua * ub, -96))
}

/// Exact fused multiply-add of three non-NaN halves.
fn oracle_fma(a: u16, b: u16, c: u16) -> Option<u16> {
    if is_nan(a) || is_nan(b) || is_nan(c) {
        return None;
    }
    let product_sign = (a ^ b) & 0x8000 != 0;
    if is_inf(a) || is_inf(b) {
        if is_zero(a) || is_zero(b) {
            return None;
        }
        if is_inf(c) && ((c & 0x8000 != 0) != product_sign) {
            return None;
        }
        return Some(if product_sign { 0xfc00 } else { 0x7c00 });
    }
    if is_inf(c) {
        return Some(c);
    }
    if is_zero(a) || is_zero(b) {
        let zero = if product_sign { 0x8000 } else { 0 };
        return oracle_add(zero, c);
    }
    let (_, ua) = exact_units(a)?;
    let (_, ub) = exact_units(b)?;
    let p = ua * ub;
    if is_zero(c) {
        return Some(round_exact(product_sign, p, -96));
    }
    let (sc, uc) = exact_units(c)?;
    let cv = uc << 48;
    if product_sign == sc {
        Some(round_exact(product_sign, p + cv, -96))
    } else if p == cv {
        Some(0)
    } else if p > cv {
        Some(round_exact(product_sign, p - cv, -96))
    } else {
        Some(round_exact(sc, cv - p, -96))
    }
}

/// The guide's minimum: `(S0 < S1) ? S0 : S1` with the MAX-class signed-zero
/// rule for a +0/-0 pair.
fn oracle_min(a: u16, b: u16) -> Option<u16> {
    if is_nan(a) || is_nan(b) {
        return None;
    }
    if is_zero(a) && is_zero(b) {
        return Some(a | b);
    }
    let less = less(a, b)?;
    Some(if less { a } else { b })
}

/// The guide's maximum: `(S0 >= S1) ? S0 : S1` with the signed-zero rule.
fn oracle_max(a: u16, b: u16) -> Option<u16> {
    if is_nan(a) || is_nan(b) {
        return None;
    }
    if is_zero(a) && is_zero(b) {
        return Some(a & b);
    }
    let less = less(a, b)?;
    Some(if less { b } else { a })
}

fn less(a: u16, b: u16) -> Option<bool> {
    let a_inf = is_inf(a);
    let b_inf = is_inf(b);
    if a_inf || b_inf {
        let a_neg = a & 0x8000 != 0;
        let b_neg = b & 0x8000 != 0;
        return Some(match (a_inf, b_inf) {
            (true, true) => !a_neg && b_neg,
            (true, false) => a_neg,
            (false, true) => !b_neg,
            (false, false) => unreachable!(),
        });
    }
    let (sa, ua) = exact_units(a)?;
    let (sb, ub) = exact_units(b)?;
    if is_zero(a) && is_zero(b) {
        return Some(false);
    }
    if sa != sb {
        return Some(sa);
    }
    Some(if sa { ua > ub } else { ua < ub })
}

/// The exact result of one lane of a form with the low/high negate masks.
fn oracle_lane(op: u32, first: u16, second: u16, third: u16, low: bool, high: bool) -> Option<u16> {
    let a = negate(first, low);
    let b = negate(second, low);
    let _ = high; // applied per half by the caller
    match op {
        14 => oracle_fma(a, b, negate(third, low)),
        15 => oracle_add(a, b),
        16 => oracle_mul(a, b),
        17 => oracle_min(a, b),
        _ => oracle_max(a, b),
    }
}

/// Clamp a binary16 result to [0.0, 1.0] through the guide MIN/MAX rules.
fn clamp01(value: u16) -> Option<u16> {
    let raised = oracle_max(0x0000, value)?;
    oracle_min(0x3c00, raised)
}

/// The packed result of a two-source form for both halves.
#[allow(clippy::too_many_arguments)]
fn oracle_two(
    op: u32,
    first: u32,
    second: u32,
    low_neg: u8,
    high_neg: u8,
    select_low: u8,
    select_high: u8,
    clamp: bool,
) -> Option<u32> {
    let mut result = 0;
    for half in 0..2u32 {
        let shift = 16 * half;
        let neg = if half == 0 { low_neg } else { high_neg };
        let select = if half == 0 { select_low } else { select_high };
        let pick = |word: u32, source: u8| {
            let chosen = if select & (1 << source) != 0 { 16 } else { 0 };
            ((word >> chosen) & 0xffff) as u16
        };
        let a = pick(first, 0);
        let b = pick(second, 1);
        let mut value = oracle_lane(
            op,
            negate(a, neg & 1 != 0),
            negate(b, neg & 2 != 0),
            0,
            false,
            false,
        )?;
        if clamp {
            value = clamp01(value)?;
        }
        result |= u32::from(value) << shift;
    }
    Some(result)
}

/// The packed result of the fused multiply-add for both halves.
#[allow(clippy::too_many_arguments)]
fn oracle_fma_packed(
    first: u32,
    second: u32,
    third: u32,
    low_neg: u8,
    high_neg: u8,
    select_low: u8,
    select_high: u8,
    clamp: bool,
) -> Option<u32> {
    let mut result = 0;
    for half in 0..2u32 {
        let shift = 16 * half;
        let neg = if half == 0 { low_neg } else { high_neg };
        let select = if half == 0 { select_low } else { select_high };
        let pick = |word: u32, source: u8| {
            let chosen = if select & (1 << source) != 0 { 16 } else { 0 };
            ((word >> chosen) & 0xffff) as u16
        };
        let a = pick(first, 0);
        let b = pick(second, 1);
        let c = pick(third, 2);
        let mut value = oracle_lane(
            14,
            negate(a, neg & 1 != 0),
            negate(b, neg & 2 != 0),
            negate(c, neg & 4 != 0),
            false,
            false,
        )?;
        if clamp {
            value = clamp01(value)?;
        }
        result |= u32::from(value) << shift;
    }
    Some(result)
}

/// VOP2 binary16 arithmetic forms (guide 12.7, printed page 135).
const VOP2_F16: [(u32, &str); 7] = [
    (50, "v_add_f16"),
    (51, "v_sub_f16"),
    (52, "v_subrev_f16"),
    (53, "v_mul_f16"),
    (57, "v_max_f16"),
    (58, "v_min_f16"),
    (54, "v_fmac_f16"),
];

/// VOP3 encoding: encoding 0b110101 in bits 31-26, VDST 7:0 and OP 25:16 in
/// the first word; SRC0, SRC1 and inline-zero SRC2 in the second.
fn vop3_f16(op: u32, dst: u32, src0: u32, src1: u32) -> [u32; 2] {
    [
        0xd400_0000 | (op << 16) | dst,
        src0 | (src1 << 9) | (128 << 18),
    ]
}

/// VOP3 three-source encoding: encoding 0b110101 in bits 31-26, VDST 7:0 and
/// OP 25:16 in the first word; SRC0/SRC1/SRC2 in the second.
fn vop3_f16_ternary(op: u32, dst: u32, src0: u32, src1: u32, src2: u32) -> [u32; 2] {
    [
        0xd400_0000 | (op << 16) | dst,
        src0 | (src1 << 9) | (src2 << 18),
    ]
}

/// VOP3 bitwise pack encoding: VDST 7:0, OP 25:16 and the two sources.
fn vop3_pack(op: u32, dst: u32, src0: u32, src1: u32) -> [u32; 2] {
    [
        0xd400_0000 | (op << 16) | dst,
        src0 | (src1 << 9) | (128 << 18),
    ]
}

/// Independent integer model of the binary16 power-of-two scaling.
fn ldexp_expected(bits: u16, exponent_bits: u16) -> Option<u16> {
    let sign = u16::from(bits & 0x8000 != 0) << 15;
    let raw = (bits >> 10) & 0x1f;
    let fraction = bits & 0x3ff;
    if raw == 31 {
        return (fraction == 0).then_some(bits);
    }
    if raw == 0 && fraction == 0 {
        return Some(sign);
    }
    let mut mag = u32::from(if raw == 0 { fraction } else { 1024 + fraction });
    let mut exp =
        if raw == 0 { -24 } else { i32::from(raw) - 25 } + i32::from(exponent_bits as i16);
    if exp > 5 {
        return Some(sign | 0x7c00);
    }
    while mag < 1024 && exp > -24 {
        mag *= 2;
        exp -= 1;
    }
    if mag >= 1024 && exp >= -24 {
        return Some(sign | (((exp + 25) as u16) << 10) | ((mag - 1024) as u16));
    }
    let shift = (-(exp + 24)) as u32;
    let mut q = 0u32;
    if shift == 0 {
        q = mag;
    } else if shift < 32 {
        q = mag / (1u32 << shift);
        let remainder = mag % (1u32 << shift);
        let halfway = 1u32 << (shift - 1);
        if remainder > halfway || (remainder == halfway && q % 2 == 1) {
            q += 1;
        }
    }
    Some(sign | if q >= 1024 { 0x0400 } else { q as u16 })
}

/// VOP2 encoding: OP bits 25-30, VDST 24:17, VSRC1 16:9, SRC0 8:0.
fn vop2(op: u32, dst: u32, src0: u32, vsrc1: u32) -> u32 {
    (dst << 17) | (vsrc1 << 9) | (op << 25) | (src0 & 0x1ff)
}

/// Program with a single-word ALU instruction.
fn program_word(setup: &[[u32; 2]], alu: u32) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    for instruction in setup {
        code.extend_from_slice(instruction);
    }
    code.push(alu);
    code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
    words(&code)
}

fn case(
    form: &'static str,
    label: String,
    setup: &[[u32; 2]],
    alu: [u32; 2],
    input: Vec<u32>,
    expected: Vec<u32>,
) -> Case {
    Case {
        form,
        family: "vop3p f16",
        label,
        code: program(setup, alu),
        input,
        expected,
    }
}

fn all_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let second = 0x3c01_b2a1; // two ordinary finite halves
    let third = 0x8001_7bff; // negative subnormal low half, maximum finite high half
    for (op, name, sources) in FORMS {
        let setup = [vmov(3, second), vmov(4, third)];
        // Lane word in SRC0 and in SRC1, no negate modifiers.
        for (label, srcs, swap) in [
            (format!("{name} v1, {second:#x}"), [1, 3, 4], false),
            (format!("{name} {second:#x}, v1"), [3, 1, 4], true),
        ] {
            let alu = packed_f16(op, 2, &srcs[..sources as usize], 0, 0);
            let input: Vec<u32> = (0..4096u32).collect();
            let expected = input
                .iter()
                .map(|&lane| {
                    let fail = || {
                        panic!(
                            "{name} op={op} lane={lane:#x} second={second:#x} third={third:#x} sources={sources} swap={swap}"
                        )
                    };
                    if swap {
                        if sources == 3 {
                            oracle_fma_packed(second, lane, third, 0, 0, 0, 0b111, false).unwrap_or_else(fail)
                        } else {
                            oracle_two(op, second, lane, 0, 0, 0, 0b111, false).unwrap_or_else(fail)
                        }
                    } else if sources == 3 {
                        oracle_fma_packed(lane, second, third, 0, 0, 0, 0b111, false).unwrap_or_else(fail)
                    } else {
                        oracle_two(op, lane, second, 0, 0, 0, 0b111, false).unwrap_or_else(fail)
                    }
                })
                .collect();
            cases.push(case(name, label, &setup, alu, input, expected));
        }
        // Directed infinities, signed zeros, subnormals and the finite
        // extremes, packed lane by lane.
        let directed = [
            0x7c00u16, 0xfc00, 0x0000, 0x8000, 0x7bff, 0xfbff, 0x0001, 0x8001,
        ];
        let mut input = Vec::new();
        for pair in 0..4 {
            let low = directed[pair * 2] as u32;
            let high = directed[pair * 2 + 1] as u32;
            input.push(low | (high << 16));
        }
        let expected = input
            .iter()
            .map(|&lane| {
                if sources == 3 {
                    oracle_fma_packed(lane, second, third, 0, 0, 0, 0b111, false).unwrap()
                } else {
                    oracle_two(op, lane, second, 0, 0, 0, 0b111, false).unwrap()
                }
            })
            .collect();
        cases.push(case(
            name,
            format!("{name} directed special values"),
            &setup,
            packed_f16(op, 2, &[1, 3, 4][..sources as usize], 0, 0),
            input,
            expected,
        ));

        // OP_SEL/OP_SEL_HI selection across both result halves.
        for (low, high) in [(0b1, 0b101), (0b10, 0b110), (0b11, 0b111), (0b01, 0b100)] {
            let alu = if sources == 3 {
                packed_f16_select(op, 2, &[1, 3, 4], 0, 0, low, high, false)
            } else {
                packed_f16_select(op, 2, &[1, 3], 0, 0, low, high, false)
            };
            let input: Vec<u32> = (0..512u32)
                .map(|lane| {
                    let value = (lane.wrapping_mul(47) % 0x7c00) as u16;
                    u32::from(value | (((lane & 1) as u16) << 15))
                })
                .collect();
            let expected = input
                .iter()
                .map(|&lane| {
                    if sources == 3 {
                        oracle_fma_packed(lane, second, third, 0, 0, low as u8, high as u8, false)
                            .unwrap()
                    } else {
                        oracle_two(op, lane, second, 0, 0, low as u8, high as u8, false).unwrap()
                    }
                })
                .collect();
            cases.push(case(
                name,
                format!("{name} op_sel={low:#b} op_sel_hi={high:#b}"),
                &setup,
                alu,
                input,
                expected,
            ));
        }
        // CLAMP to [0.0, 1.0], including negative, -0, 2.0, infinity and
        // in-range values in both halves.
        let clamp_values = [
            0x0000u32, 0x8000, 0x3c00, 0x4000, 0xbc00, 0x7c00, 0x3800, 0xc000,
        ];
        let mut input = Vec::new();
        for pair in 0..4 {
            input.push(clamp_values[pair * 2] | (clamp_values[pair * 2 + 1] << 16));
        }
        let alu = if sources == 3 {
            packed_f16_select(op, 2, &[1, 3, 4], 0, 0, 0, 0b111, true)
        } else {
            packed_f16_select(op, 2, &[1, 3], 0, 0, 0, 0b111, true)
        };
        let expected = input
            .iter()
            .map(|&lane| {
                if sources == 3 {
                    oracle_fma_packed(lane, second, third, 0, 0, 0, 0b111, true).unwrap()
                } else {
                    oracle_two(op, lane, second, 0, 0, 0, 0b111, true).unwrap()
                }
            })
            .collect();
        cases.push(case(
            name,
            format!("{name} clamp"),
            &setup,
            alu,
            input,
            expected,
        ));

        // Negate masks on every source, with fixed operands.
        for (low, high) in [(0b1, 0b0), (0b10, 0b0), (0b11, 0b11), (0b100, 0b100)] {
            if sources == 2 && (low & 0b100 != 0 || high & 0b100 != 0) {
                continue;
            }
            let srcs = [1, 3, 4];
            let alu = packed_f16(op, 2, &srcs[..sources as usize], low, high);
            let input: Vec<u32> = (0..1024u32)
                .map(|lane| {
                    let value = (lane.wrapping_mul(61) % 0x7c00) as u16;
                    u32::from(value | (((lane & 1) as u16) << 15))
                })
                .collect();
            let expected = input
                .iter()
                .map(|&lane| {
                    if sources == 3 {
                        oracle_fma_packed(
                            lane, second, third, low as u8, high as u8, 0, 0b111, false,
                        )
                        .unwrap()
                    } else {
                        oracle_two(op, lane, second, low as u8, high as u8, 0, 0b111, false)
                            .unwrap()
                    }
                })
                .collect();
            cases.push(case(
                name,
                format!("{name} neg_lo={low:#b} neg_hi={high:#b}"),
                &setup,
                alu,
                input,
                expected,
            ));
        }
    }
    // VOP2 binary16 arithmetic: a lane SRC0 against a directed VSRC1 constant.
    // NaN patterns are outside the verified domain and replaced by infinity;
    // the constants stay finite and nonzero so no 0*inf or inf-inf occurs.
    let constants = [
        0x3c00u32, 0xbc00, 0x3800, 0xb800, 0x7bff, 0xfbff, 0x0001, 0x8001,
    ];
    for (op, name) in VOP2_F16 {
        if op == 54 {
            continue;
        }
        for constant in constants {
            let setup = [vmov(3, constant)];
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let half = lane as u16;
                    u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                        0x7c00
                    } else {
                        half
                    })
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&lane| {
                    let a = (lane & 0xffff) as u16;
                    let b = (constant & 0xffff) as u16;
                    let value = match op {
                        50 => oracle_lane(15, a, b, 0, false, false),
                        51 => oracle_lane(15, a, b ^ 0x8000, 0, false, false),
                        52 => oracle_lane(15, b, a ^ 0x8000, 0, false, false),
                        53 => oracle_lane(16, a, b, 0, false, false),
                        57 => oracle_lane(18, a, b, 0, false, false),
                        58 => oracle_lane(17, a, b, 0, false, false),
                        _ => unreachable!(),
                    }
                    .expect("finite constants keep the VOP2 binary16 domain");
                    u32::from(value)
                })
                .collect();
            cases.push(Case {
                form: name,
                family: "vop2 f16",
                label: format!("{name} constant {constant:#06x}"),
                code: program_word(&setup, vop2(op, 2, vgpr(1), 3)),
                input,
                expected,
            });
        }
    }
    // V_FMAC_F16 reads the old destination as the addend.
    let accumulators = [
        0x0000u32, 0x8000, 0x3c00, 0xbc00, 0x3800, 0xb800, 0x7bff, 0x0001,
    ];
    for accumulator in accumulators {
        let setup = [vmov(2, accumulator), vmov(3, 0x3c00)];
        let input: Vec<u32> = (0..4096u32)
            .map(|lane| {
                let half = lane as u16;
                u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                    0x7c00
                } else {
                    half
                })
            })
            .collect();
        let expected: Vec<u32> = input
            .iter()
            .map(|&lane| {
                let a = (lane & 0xffff) as u16;
                let b = 0x3c00u16;
                let c = (accumulator & 0xffff) as u16;
                u32::from(oracle_lane(14, a, b, c, false, false).expect("finite fmac domain"))
            })
            .collect();
        cases.push(Case {
            form: "v_fmac_f16",
            family: "vop2 f16",
            label: format!("v_fmac_f16 accumulator {accumulator:#06x}"),
            code: program_word(&setup, vop2(54, 2, vgpr(1), 3)),
            input,
            expected,
        });
    }
    // VOP3 binary16 arithmetic: the same four forms with the narrowed VOP3
    // source domain and default modifier fields.
    for (op, name) in [
        (306u32, "v_add_f16_e64"),
        (307, "v_sub_f16_e64"),
        (308, "v_subrev_f16_e64"),
        (309, "v_mul_f16_e64"),
        (313, "v_max_f16_e64"),
        (314, "v_min_f16_e64"),
    ] {
        for constant in constants {
            let setup = [vmov(3, constant)];
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let half = lane as u16;
                    u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                        0x7c00
                    } else {
                        half
                    })
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&lane| {
                    let a = (lane & 0xffff) as u16;
                    let b = (constant & 0xffff) as u16;
                    let value = match op {
                        306 => oracle_lane(15, a, b, 0, false, false),
                        307 => oracle_lane(15, a, b ^ 0x8000, 0, false, false),
                        308 => oracle_lane(15, b, a ^ 0x8000, 0, false, false),
                        313 => oracle_lane(18, a, b, 0, false, false),
                        314 => oracle_lane(17, a, b, 0, false, false),
                        _ => oracle_lane(16, a, b, 0, false, false),
                    }
                    .expect("finite constants keep the VOP3 binary16 domain");
                    u32::from(value)
                })
                .collect();
            cases.push(Case {
                form: name,
                family: "vop3 f16",
                label: format!("{name} constant {constant:#06x}"),
                code: program(&setup, vop3_f16(op, 2, vgpr(1), vgpr(3))),
                input,
                expected,
            });
        }
    }
    // VOP3 V_MIN3_F16 (849) and V_MAX3_F16 (852): three-source reductions.
    for (op, name, oracle) in [
        (849u32, "v_min3_f16_e64", 17u32),
        (852, "v_max3_f16_e64", 18),
    ] {
        for constant in constants {
            let setup = [vmov(3, 0x3c00_3c00), vmov(4, constant)];
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let half = lane as u16;
                    u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                        0x7c00
                    } else {
                        half
                    })
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&lane| {
                    let a = (lane & 0xffff) as u16;
                    let c = (constant & 0xffff) as u16;
                    let inner = oracle_lane(oracle, a, 0x3c00, 0, false, false)
                        .expect("finite reduction domain");
                    u32::from(
                        oracle_lane(oracle, inner, c, 0, false, false)
                            .expect("finite reduction domain"),
                    )
                })
                .collect();
            cases.push(Case {
                form: name,
                family: "vop3 f16",
                label: format!("{name} third {constant:#06x}"),
                code: program(&setup, vop3_f16_ternary(op, 2, vgpr(1), vgpr(3), vgpr(4))),
                input,
                expected,
            });
        }
    }
    // VOP3 V_MED3_F16 (855): median of three low halves.
    for constant in constants {
        let setup = [vmov(3, 0x3c00_3c00), vmov(4, constant)];
        let input: Vec<u32> = (0..4096u32)
            .map(|lane| {
                let half = lane as u16;
                u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                    0x7c00
                } else {
                    half
                })
            })
            .collect();
        let expected: Vec<u32> = input
            .iter()
            .map(|&lane| {
                let a = (lane & 0xffff) as u16;
                let b = 0x3c00u16;
                let c = (constant & 0xffff) as u16;
                let max = |x: u16, y: u16| {
                    oracle_lane(18, x, y, 0, false, false).expect("finite med3 domain")
                };
                let high = max(max(a, b), c);
                let value = if high == a {
                    max(b, c)
                } else if high == b {
                    max(a, c)
                } else {
                    max(a, b)
                };
                u32::from(value)
            })
            .collect();
        cases.push(Case {
            form: "v_med3_f16_e64",
            family: "vop3 f16",
            label: format!("v_med3_f16_e64 third {constant:#06x}"),
            code: program(&setup, vop3_f16_ternary(855, 2, vgpr(1), vgpr(3), vgpr(4))),
            input,
            expected,
        });
    }
    // VOP3 V_LDEXP_F16 (315): scale by a signed power-of-two exponent.
    for exponent in [30i16, 15, 10, 4, 1, 0, -1, -4, -10, -15, -25, -30] {
        let setup = [vmov(3, u32::from(exponent as u16))];
        let input: Vec<u32> = (0..4096u32)
            .map(|lane| {
                let half = lane as u16;
                u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                    0x7c00
                } else {
                    half
                })
            })
            .collect();
        let expected: Vec<u32> = input
            .iter()
            .map(|&lane| {
                u32::from(ldexp_expected((lane & 0xffff) as u16, exponent as u16).unwrap())
            })
            .collect();
        cases.push(Case {
            form: "v_ldexp_f16_e64",
            family: "vop3 f16",
            label: format!("v_ldexp_f16_e64 exponent {exponent}"),
            code: program(&setup, vop3_f16(315, 2, vgpr(1), vgpr(3))),
            input,
            expected,
        });
    }
    // VOP3 V_PACK_B32_F16 (785): bitwise pack of two low halves.
    for constant in constants {
        let setup = [vmov(3, constant)];
        let input: Vec<u32> = (0..4096u32)
            .map(|lane| {
                let half = lane as u16;
                u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                    0x7c00
                } else {
                    half
                })
            })
            .collect();
        let expected: Vec<u32> = input
            .iter()
            .map(|&lane| (lane & 0xffff) | ((constant & 0xffff) << 16))
            .collect();
        cases.push(Case {
            form: "v_pack_b32_f16",
            family: "vop3 f16",
            label: format!("v_pack_b32_f16 constant {constant:#06x}"),
            code: program(&setup, vop3_pack(785, 2, vgpr(1), vgpr(3))),
            input,
            expected,
        });
    }
    // VOP3 V_FMA_F16 (843): explicit third source.
    let third_sources = [
        0x3c00u32, 0xbc00, 0x3800, 0xb800, 0x3c01, 0x0001, 0x7bff, 0x8001,
    ];
    for third in third_sources {
        let setup = [vmov(3, 0x3c00_3c00), vmov(4, third)];
        let input: Vec<u32> = (0..4096u32)
            .map(|lane| {
                let half = lane as u16;
                u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                    0x7c00
                } else {
                    half
                })
            })
            .collect();
        let expected: Vec<u32> = input
            .iter()
            .map(|&lane| {
                let a = (lane & 0xffff) as u16;
                let c = (third & 0xffff) as u16;
                u32::from(oracle_lane(14, a, 0x3c00, c, false, false).expect("finite fma domain"))
            })
            .collect();
        cases.push(Case {
            form: "v_fma_f16_e64",
            family: "vop3 f16",
            label: format!("v_fma_f16_e64 third {third:#06x}"),
            code: program(&setup, vop3_f16_ternary(843, 2, vgpr(1), vgpr(3), vgpr(4))),
            input,
            expected,
        });
    }
    // VOP3 V_FMAC_F16: the old destination is the fused addend.
    let accumulators = [
        0x0000u32, 0x8000, 0x3c00, 0xbc00, 0x3800, 0xb800, 0x7bff, 0x0001,
    ];
    for accumulator in accumulators {
        let setup = [vmov(2, accumulator), vmov(3, 0x3c00)];
        let input: Vec<u32> = (0..4096u32)
            .map(|lane| {
                let half = lane as u16;
                u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                    0x7c00
                } else {
                    half
                })
            })
            .collect();
        let expected: Vec<u32> = input
            .iter()
            .map(|&lane| {
                let a = (lane & 0xffff) as u16;
                let c = (accumulator & 0xffff) as u16;
                u32::from(oracle_lane(14, a, 0x3c00, c, false, false).expect("finite fmac domain"))
            })
            .collect();
        cases.push(Case {
            form: "v_fmac_f16_e64",
            family: "vop3 f16",
            label: format!("v_fmac_f16_e64 accumulator {accumulator:#06x}"),
            code: program(&setup, vop3_f16(310, 2, vgpr(1), vgpr(3))),
            input,
            expected,
        });
    }
    cases
}

fn failures(
    cases: &[Case],
    execute: impl Fn(&[u8], &[u32]) -> Result<Vec<u32>, String>,
) -> Vec<String> {
    cases
        .iter()
        .filter_map(|case| {
            let output = execute(&case.code, &case.input);
            (output.as_deref().ok() != Some(case.expected.as_slice()))
                .then(|| format!("  {}: {output:?}, expected {:?}", case.label, case.expected))
        })
        .collect()
}

/// Expected terms of the assembled vop3-f16 fixture, derived from the exact
/// binary16 oracles above and the guide's bitwise pack rule.
fn fixture_terms(a: u16) -> [u32; 13] {
    let one = 0x3c00;
    let half = 0x3800;
    let fused = u32::from(oracle_fma(a, one, half).unwrap());
    let min = oracle_min(a, one).unwrap();
    let max = oracle_max(a, one).unwrap();
    let min3 = oracle_min(min, half).unwrap();
    let max3 = oracle_max(max, half).unwrap();
    let med3 = oracle_max(min, oracle_min(max, half).unwrap()).unwrap();
    [
        u32::from(oracle_add(a, one).unwrap()),
        u32::from(oracle_add(a, one ^ 0x8000).unwrap()),
        u32::from(oracle_add(one, a ^ 0x8000).unwrap()),
        u32::from(oracle_mul(a, one).unwrap()),
        fused, // FMAC reads the old destination, 0.5.
        fused, // FMA reads the explicit third source, 0.5.
        u32::from(max),
        u32::from(min),
        u32::from(a) | (u32::from(one) << 16),
        u32::from(ldexp_expected(a, 4).unwrap()),
        u32::from(min3),
        u32::from(max3),
        u32::from(med3),
    ]
}

fn fixture_readback_cases() -> Vec<Case> {
    // Both references accept at most 4096 input words per invocation. Cover
    // every encoding of magnitude <= 8, including signed zeros and subnormals.
    let input: Vec<u32> = [0, 0x8000]
        .into_iter()
        .flat_map(|sign| (0..=0x4800).map(move |bits| sign | bits))
        .collect();
    assert_eq!(input.len(), 36_866);
    let code = include_bytes!("../../../fixtures/rdna2/vop3-f16.bin");
    input
        .chunks(4096)
        .enumerate()
        .map(|(chunk, input)| Case {
            form: "vop3-f16",
            family: "vop3 f16",
            label: format!("vop3-f16 fixture chunk {chunk}"),
            code: code.to_vec(),
            input: input.to_vec(),
            expected: input
                .iter()
                .map(|&bits| {
                    fixture_terms(bits as u16)
                        .into_iter()
                        .fold(0u32, u32::wrapping_add)
                })
                .collect(),
        })
        .collect()
}

#[test]
fn vop3_f16_fixture_matches_the_exact_oracle_on_both_cpu_interpreters() {
    check_cpu_interpreters(&fixture_readback_cases());
    // An omitted term must change an expected output somewhere in the
    // directed inputs. This checks the aggregation, not source mutation.
    let inputs = [
        0x0000, 0x8000, 0x0001, 0x8001, 0x3400, 0xb400, 0x3800, 0xb800, 0x3c00, 0xbc00, 0x4800,
        0xc800,
    ];
    for term in 0..13 {
        assert!(
            inputs
                .into_iter()
                .any(|bits| fixture_terms(bits)[term] != 0),
            "fixture term {term} is insensitive to omission"
        );
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn vop3_f16_fixture_matches_the_exact_oracle_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = fixture_readback_cases();
    let (failures, _) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the fixture oracle");
}

fn check_cpu_interpreters(cases: &[Case]) {
    let failed = failures(cases, |code, input| {
        xenora_ref::execute(code, input).map_err(|error| format!("{error:?}"))
    });
    assert!(
        failed.is_empty(),
        "reference disagrees:\n{}",
        failed.join("\n")
    );
    let failed = failures(cases, independent_ref::execute);
    assert!(
        failed.is_empty(),
        "independent interpreter disagrees:\n{}",
        failed.join("\n")
    );
}

#[test]
fn packed_f16_forms_match_the_exact_oracle_on_both_cpu_interpreters() {
    let cases = all_cases();
    assert_eq!(
        cases.len(),
        5 * 3 + 4 * 3 + 4 + 5 * 4 + 5 + 6 * 8 + 8 + 4 * 8 + 8 + 8 + 2 * 8 + 8 + 12 + 2 * 8 + 8
    );
    check_cpu_interpreters(&cases);
    eprintln!("vop3p_f16: {} CPU cases per interpreter", cases.len());
}

#[test]
fn compiler_accepts_the_packed_f16_domain() {
    for case in all_cases() {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
    }
}

fn assert_rejected(code: &[u8], offset: usize, label: &str) {
    let compiler = compile(Architecture::Gfx1030, code).expect_err(label);
    let compiler_offset = match &compiler {
        xenora_shader::CompileError::Verify { offset: at, .. } => *at,
        xenora_shader::CompileError::Decode(error) => error.offset,
        other => panic!("{label}: unexpected compiler error {other:?}"),
    };
    assert_eq!(compiler_offset, offset, "{label}: compiler {compiler:?}");
    let error = xenora_ref::execute(code, &[0, 1]).expect_err(label);
    assert_eq!(error.offset, offset, "{label}: reference {error:?}");
    let error = independent_ref::execute(code, &[0, 1]).expect_err(label);
    assert!(
        error.starts_with(&format!("{offset:#x}:")),
        "{label}: independent {error}"
    );
}

/// The values outside the verified domain are refused by both CPU references
/// at the instruction's offset, while the compiler still translates the
/// program (the result depends on run-time lane values).
#[test]
fn nan_operands_and_results_are_refused_at_run_time() {
    let quiet_nan = 0x7e00u32;
    let positive_inf = 0x7c00u32;
    let negative_inf = 0xfc00u32;
    let setup = [vmov(3, quiet_nan), vmov(4, positive_inf)];
    let offset = 12 + setup.len() * 8;
    let mut count = 0;
    let mut refuse = |label: String, alu: [u32; 2], input: u32| {
        let code = program(&setup, alu);
        assert!(
            compile(Architecture::Gfx1030, &code).is_ok(),
            "{label}: compiler"
        );
        let reference = xenora_ref::execute(&code, &[input]).expect_err(&label);
        assert_eq!(reference.offset, offset, "{label}: reference {reference:?}");
        let independent = independent_ref::execute(&code, &[input]).expect_err(&label);
        assert!(
            independent.starts_with(&format!("{offset:#x}:")),
            "{label}: independent {independent}"
        );
        count += 1;
    };
    // NaN operand on each source position.
    refuse(
        "add NaN SRC1".into(),
        packed_f16(15, 2, &[1, 3], 0, 0),
        0x3c00_3c00,
    );
    refuse(
        "add NaN lane SRC0".into(),
        packed_f16(15, 2, &[1, 3], 0, 0),
        0x7e00_0000,
    );
    // inf + -inf and 0 * inf produce a NaN result.
    refuse(
        "add inf + -inf".into(),
        packed_f16(15, 2, &[1, 3], 0, 0),
        negative_inf | (negative_inf << 16),
    );
    refuse(
        "mul zero * inf".into(),
        packed_f16(16, 2, &[1, 3], 0, 0),
        0x0000_0000,
    );
    // fma 0 * inf + finite.
    refuse(
        "fma zero * inf".into(),
        packed_f16(14, 2, &[1, 3, 4], 0, 0),
        0x0000_0000,
    );
    // min/max with a NaN operand.
    refuse(
        "min NaN".into(),
        packed_f16(17, 2, &[1, 3], 0, 0),
        0x3c00_0000,
    );
    assert_eq!(count, 6);
    eprintln!("vop3p_f16: {count} domain refusals checked");
}

#[test]
fn unsupported_packed_f16_encodings_are_refused() {
    let setup = [vmov(3, 0x3c01_b2a1), vmov(4, 0x8001_7bff)];
    let offset = 12 + setup.len() * 8;
    let mut count = 0;
    let mut reject = |label: String, alu: [u32; 2]| {
        assert_rejected(&program(&setup, alu), offset, &label);
        count += 1;
    };
    let base = packed_f16(15, 2, &[1, 3], 0, 0);
    // Every source must be a VGPR.
    for (shift, name) in [(0, "SRC0"), (9, "SRC1")] {
        for selector in [0, 8, 106, 128, 160, 240, 255] {
            reject(
                format!("{name} selector {selector}"),
                [base[0], (base[1] & !(0x1ff << shift)) | selector << shift],
            );
        }
    }
    // Two-source forms require the unused SRC2 field at inline integer zero or the zero selector.
    for src2 in [1u32, 106, 129, 255, 256] {
        reject(
            format!("two-source SRC2 selector {src2}"),
            [base[0], (base[1] & !(0x1ff << 18)) | src2 << 18],
        );
    }
    // The fused multiply-add needs a third VGPR source.
    let fma = packed_f16(14, 2, &[1, 3, 4], 0, 0);
    for src2 in [0u32, 106, 128, 255] {
        reject(
            format!("fma SRC2 selector {src2}"),
            [fma[0], (fma[1] & !(0x1ff << 18)) | src2 << 18],
        );
    }
    // The integer packed forms still refuse the negate bits.
    let integer = [0xcc0a_4002u32, 0x1a02_0501];
    for (label, alu) in [
        (
            "integer add refuses NEG_LO",
            [integer[0], integer[1] | 1 << 29],
        ),
        (
            "integer add refuses NEG_HI",
            [integer[0] | 1 << 8, integer[1]],
        ),
    ] {
        reject(label.into(), alu);
    }
    // Opcodes outside the binary16 batch.
    for opcode in [19u32, 26, 32, 34] {
        reject(
            format!("opcode {opcode}"),
            [base[0] & !(0x7f << 16) | opcode << 16, base[1]],
        );
    }
    assert_eq!(count, 14 + 5 + 4 + 2 + 4);
    eprintln!("vop3p_f16: {count} controlled rejections");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn packed_f16_forms_match_the_oracle_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = all_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the exact oracle");
    eprintln!(
        "vop3p_f16: {} Metal cases in {programs} programs",
        cases.len()
    );
}
