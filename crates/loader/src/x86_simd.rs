// SPDX-License-Identifier: GPL-3.0-or-later

//! Semantic primitives for the SSE to SSE4.2 moves and packed integer forms.
//!
//! Lane 0 is the least significant. Every instruction is all-or-nothing and only
//! PTEST changes RFLAGS here. Floating-point arithmetic is in
//! [`crate::x86_float`], the string compares are in [`crate::x86_strings`].

use crate::cpu::{CpuState, ExitReason, Mxcsr, RFlags};
use crate::x86_avx;
use crate::x86_decode::{Encoding, Insn, RegOperand, RmOperand};
use crate::x86_exec::{
    ExecMemory, address, canonical_access, read_mem, read_reg, rm_operand, write_mem, write_reg,
};
use crate::x86_float;
use crate::x86_strings;
use crate::x86_table::{FORMS, LaneBinaryKind, LaneBinaryRule, Op, lane_binary_rule};

fn lane_mask(bits: u32) -> u128 {
    (1 << bits) - 1
}

pub(crate) fn lane(value: u128, bits: u32, index: u32) -> u64 {
    ((value >> (bits * index)) & lane_mask(bits)) as u64
}

/// Signed value of a lane of `bits`.
fn signed(value: u64, bits: u32) -> i64 {
    (value << (64 - bits)) as i64 >> (64 - bits)
}

/// Build a vector from a function of the lane index.
fn build(bits: u32, f: impl Fn(u32) -> u64) -> u128 {
    (0..128 / bits).fold(0, |out, index| {
        out | (u128::from(f(index)) & lane_mask(bits)) << (bits * index)
    })
}

pub(crate) fn dot_product(
    kind: crate::x86_decode::DotProduct,
    old: u128,
    a: u128,
    b: u128,
) -> u128 {
    use crate::x86_decode::DotProduct::*;
    let bytes = matches!(kind, Vpdpbusd | Vpdpbusds);
    let bits = if bytes { 8 } else { 16 };
    let count = 32 / bits;
    build(32, |i| {
        // Saturate only after adding the accumulator and all products.
        let mut sum = signed(lane(old, 32, i), 32);
        for j in i * count..(i + 1) * count {
            let left = lane(a, bits, j);
            let left = if bytes {
                left as i64
            } else {
                signed(left, bits)
            };
            sum += left * signed(lane(b, bits, j), bits);
        }
        if matches!(kind, Vpdpbusds | Vpdpwssds) {
            sum = sum.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
        }
        sum as u32 as u64
    })
}

fn map(a: u128, b: u128, bits: u32, f: impl Fn(u64, u64) -> u64) -> u128 {
    build(bits, |index| f(lane(a, bits, index), lane(b, bits, index)))
}

fn map_signed(a: u128, b: u128, bits: u32, f: impl Fn(i64, i64) -> i64) -> u128 {
    map(a, b, bits, |x, y| {
        f(signed(x, bits), signed(y, bits)) as u64
    })
}

fn all_ones(condition: bool) -> u64 {
    if condition { u64::MAX } else { 0 }
}

/// Clamp to the signed range of `bits`.
fn saturate(value: i64, bits: u32) -> i64 {
    let limit = 1i64 << (bits - 1);
    value.clamp(-limit, limit - 1)
}

/// Clamp to the unsigned range of `bits`.
fn saturate_unsigned(value: i64, bits: u32) -> i64 {
    value.clamp(0, (1 << bits) - 1)
}

/// Narrow the lanes of `a` then `b`, each `bits` wide, to half width.
fn pack<const BITS: u32>(a: u128, b: u128, narrow: impl Fn(i64, u32) -> i64) -> u128 {
    let width = BITS / 2;
    let mask = lane_mask(width) as u64;
    let half = |source| {
        (0..128 / BITS).fold(0u64, |out, index| {
            let value = signed(lane(source, BITS, index), BITS);
            out | (narrow(value, width) as u64 & mask) << (width * index)
        })
    };
    u128::from(half(a)) | u128::from(half(b)) << 64
}

#[test]
fn packed_signed_dwords_preserve_adjacent_lanes_at_limits() {
    let a = 0xffff_8001_ffff_8000_ffff_7fff_0000_0001;
    let b = 0x0000_8000_0000_7fff_0000_7ffe_ffff_ffff;
    assert_eq!(
        packed(Op::Packssdw, a, b),
        0x7fff7fff7ffeffff_8001800080000001
    );
}

#[test]
fn packed_narrowing_clamps_both_inputs_in_order() {
    let a = 0x0001_0000_ffff_ff80_ff7f_007f_0080_0100;
    let b = 0x7fff_8000_00ff_00fe_0004_0003_0002_0001;
    assert_eq!(
        packed(Op::Packsswb, a, b),
        0x7f807f7f04030201_0100ff80807f7f7f
    );
    assert_eq!(
        packed(Op::Packuswb, a, b),
        0xff00fffe04030201_01000000007f80ff
    );
    let a = 0x00010000_0000ffff_ffff8000_ffff7fff;
    let b = 0x7fffffff_80000000_00008000_00007fff;
    assert_eq!(
        packed(Op::Packssdw, a, b),
        0x7fff80007fff7fff_7fff7fff80008000
    );
    assert_eq!(
        packed(Op::Packusdw, a, b),
        0xffff000080007fff_ffffffff00000000
    );
}

/// Interleave the low or high halves of `a` and `b`.
fn unpack(a: u128, b: u128, bits: u32, high: bool) -> u128 {
    let start = if high { 64 / bits } else { 0 };
    build(bits, |index| {
        let source = if index % 2 == 0 { a } else { b };
        lane(source, bits, start + index / 2)
    })
}

/// Select lanes of `bits` by two-bit fields of `imm`, reading `a` for the low
/// half of the result and `b` for the high half.
fn shuffle_32(a: u128, b: u128, imm: u64) -> u128 {
    build(32, |index| {
        let source = if index < 2 { a } else { b };
        lane(source, 32, (imm >> (2 * index) & 3) as u32)
    })
}

/// Shuffle the four words starting at word `start`, keeping the other four.
fn shuffle_16(value: u128, imm: u64, start: u32) -> u128 {
    build(16, |index| {
        if (start..start + 4).contains(&index) {
            lane(value, 16, start + (imm >> (2 * (index - start)) & 3) as u32)
        } else {
            lane(value, 16, index)
        }
    })
}

/// Logical or arithmetic shift of every lane; counts past the width give zero
/// or, for arithmetic shifts, copies of the sign.
fn shift(op: Op, value: u128, count: u64) -> u128 {
    let (bits, kind) = match op {
        Op::Psllw => (16, 0),
        Op::Pslld => (32, 0),
        Op::Psllq => (64, 0),
        Op::Psrlw => (16, 1),
        Op::Psrld => (32, 1),
        Op::Psrlq => (64, 1),
        Op::Psraw => (16, 2),
        _ => (32, 2),
    };
    let over = count >= u64::from(bits);
    map(value, 0, bits, |x, _| match kind {
        0 if !over => x << count,
        1 if !over => x >> count,
        2 => (signed(x, bits) >> count.min(u64::from(bits) - 1)) as u64,
        _ => 0,
    })
}

fn shift_bytes(value: u128, count: u64, left: bool) -> u128 {
    if count > 15 {
        0
    } else if left {
        value << (8 * count)
    } else {
        value >> (8 * count)
    }
}

/// Combine neighbouring lanes: those of `a` give the low half of the result,
/// those of `b` the high half. `f` gets the lower lane first.
fn horizontal(a: u128, b: u128, bits: u32, f: impl Fn(i64, i64) -> i64) -> u128 {
    let half = 64 / bits;
    build(bits, |index| {
        let source = if index < half { a } else { b };
        let at = 2 * (index % half);
        let value = |at| signed(lane(source, bits, at), bits);
        f(value(at), value(at + 1)) as u64
    })
}

/// `low` with `high` above it, shifted right by `count` bytes. Zeros follow.
fn align_right(high: u128, low: u128, count: u64) -> u128 {
    match count {
        0 => low,
        1..=15 => low >> (8 * count) | high << (128 - 8 * count),
        _ => shift_bytes(high, count - 16, false),
    }
}

/// Widen the low lanes of `value` from `from` to `to` bits.
fn widen(value: u128, from: u32, to: u32, sign: bool) -> u128 {
    build(to, |index| match lane(value, from, index) {
        low if sign => signed(low, from) as u64,
        low => low,
    })
}

/// Widen consecutive source lanes into the low and high destination halves.
pub(crate) fn widen_pair(value: u128, from: u32, to: u32, sign: bool) -> [u128; 2] {
    [
        widen(value, from, to, sign),
        widen(value >> (128 / to * from), from, to, sign),
    ]
}

/// Eight sums of four byte differences. A block of `b` chosen by the two low bits
/// of `imm` is compared with `a` from byte 0 or, by bit 2, byte 4 onwards.
fn sums_of_differences(a: u128, b: u128, imm: u64) -> u128 {
    let (from_a, from_b) = ((imm as u32 >> 2 & 1) * 4, (imm as u32 & 3) * 4);
    build(16, |index| {
        (0..4)
            .map(|at| lane(a, 8, from_a + index + at).abs_diff(lane(b, 8, from_b + at)))
            .sum()
    })
}

/// Lanes of `source` where the immediate has a bit set, else of `old`.
fn blend(old: u128, source: u128, bits: u32, imm: u64) -> u128 {
    build(bits, |index| {
        let chosen = imm >> index & 1 != 0;
        lane(if chosen { source } else { old }, bits, index)
    })
}

/// Lanes of `source` where the sign bit of the same lane of `control` is set, else
/// of `old`, for the blends by a register.
pub(crate) fn select(op: Op, old: u128, source: u128, control: u128) -> u128 {
    let bits = match op {
        Op::Pblendvb => 8,
        Op::Blendvps => 32,
        _ => 64,
    };
    build(bits, |index| {
        let chosen = lane(control, bits, index) >> (bits - 1) != 0;
        lane(if chosen { source } else { old }, bits, index)
    })
}

/// INSERTPS: `value` in the lane of bits 5:4, then zeros by bits 3:0.
fn insert_single(old: u128, value: u64, imm: u64) -> u128 {
    build(32, |index| {
        if imm >> index & 1 != 0 {
            0
        } else if u64::from(index) == imm >> 4 & 3 {
            value
        } else {
            lane(old, 32, index)
        }
    })
}

/// The smallest word and, above it, the index of its first occurrence.
fn smallest_word(value: u128) -> u128 {
    let least = (0..8).map(|index| (lane(value, 16, index), index)).min();
    least.map_or(0, |(word, index)| {
        u128::from(word) | u128::from(index) << 16
    })
}

/// Execute one generated lane-wise packed integer rule.
fn execute_lane_binary(rule: LaneBinaryRule, a: u128, b: u128) -> u128 {
    let bits = u32::from(rule.bits);
    match rule.kind {
        LaneBinaryKind::BitAnd => a & b,
        LaneBinaryKind::BitAndNot => !a & b,
        LaneBinaryKind::BitOr => a | b,
        LaneBinaryKind::BitXor => a ^ b,
        LaneBinaryKind::AddWrap => map(a, b, bits, u64::wrapping_add),
        LaneBinaryKind::SubWrap => map(a, b, bits, u64::wrapping_sub),
        LaneBinaryKind::AddSaturateSigned => {
            map_signed(a, b, bits, |x, y| saturate(x.saturating_add(y), bits))
        }
        LaneBinaryKind::SubSaturateSigned => {
            map_signed(a, b, bits, |x, y| saturate(x.saturating_sub(y), bits))
        }
        LaneBinaryKind::AddSaturateUnsigned => map(a, b, bits, |x, y| {
            let max = lane_mask(bits) as u64;
            if x > max - y { max } else { x + y }
        }),
        LaneBinaryKind::SubSaturateUnsigned => map(a, b, bits, u64::saturating_sub),
        LaneBinaryKind::Equal => map(a, b, bits, |x, y| all_ones(x == y)),
        LaneBinaryKind::GreaterSigned => map_signed(a, b, bits, |x, y| all_ones(x > y) as i64),
        LaneBinaryKind::MinUnsigned => map(a, b, bits, u64::min),
        LaneBinaryKind::MaxUnsigned => map(a, b, bits, u64::max),
        LaneBinaryKind::MinSigned => map_signed(a, b, bits, i64::min),
        LaneBinaryKind::MaxSigned => map_signed(a, b, bits, i64::max),
        LaneBinaryKind::AverageUnsigned => {
            map(a, b, bits, |x, y| (x >> 1) + (y >> 1) + ((x | y) & 1))
        }
        LaneBinaryKind::MultiplyLow => map(a, b, bits, u64::wrapping_mul),
    }
}

/// Result of a two-source packed operation.
pub(crate) fn packed(op: Op, a: u128, b: u128) -> u128 {
    if let Some(rule) = lane_binary_rule(op) {
        return execute_lane_binary(rule, a, b);
    }
    match op {
        Op::Pmulhw => map_signed(a, b, 16, |x, y| (x * y) >> 16),
        Op::Pmulhuw => map(a, b, 16, |x, y| (x * y) >> 16),
        Op::Pmuludq => map(a, b, 64, |x, y| (x & 0xFFFF_FFFF) * (y & 0xFFFF_FFFF)),
        Op::Pmaddwd => build(32, |index| {
            let product = |at| signed(lane(a, 16, at), 16) * signed(lane(b, 16, at), 16);
            (product(2 * index) + product(2 * index + 1)) as u64
        }),
        Op::Pshufb => build(8, |index| match lane(b, 8, index) {
            control if control & 0x80 != 0 => 0,
            control => lane(a, 8, (control & 15) as u32),
        }),
        Op::Phaddw => horizontal(a, b, 16, |x, y| x + y),
        Op::Phaddd => horizontal(a, b, 32, |x, y| x + y),
        Op::Phaddsw => horizontal(a, b, 16, |x, y| saturate(x + y, 16)),
        Op::Phsubw => horizontal(a, b, 16, |x, y| x - y),
        Op::Phsubd => horizontal(a, b, 32, |x, y| x - y),
        Op::Phsubsw => horizontal(a, b, 16, |x, y| saturate(x - y, 16)),
        // Unsigned destination bytes by signed source bytes.
        Op::Pmaddubsw => build(16, |index| {
            let product = |at| lane(a, 8, at) as i64 * signed(lane(b, 8, at), 8);
            saturate(product(2 * index) + product(2 * index + 1), 16) as u64
        }),
        Op::Psignb => map_signed(a, b, 8, |x, y| x * y.signum()),
        Op::Psignw => map_signed(a, b, 16, |x, y| x * y.signum()),
        Op::Psignd => map_signed(a, b, 32, |x, y| x * y.signum()),
        Op::Pmulhrsw => map_signed(a, b, 16, |x, y| (((x * y) >> 14) + 1) >> 1),
        // The most negative value has no positive counterpart and stays.
        Op::Pabsb => map_signed(0, b, 8, |_, y| y.abs()),
        Op::Pabsw => map_signed(0, b, 16, |_, y| y.abs()),
        Op::Pabsd => map_signed(0, b, 32, |_, y| y.abs()),
        Op::Pmuldq => build(64, |index| {
            let low = |value| signed(lane(value, 32, 2 * index), 32);
            (low(a) * low(b)) as u64
        }),
        Op::Packusdw => pack::<32>(a, b, saturate_unsigned),
        Op::Phminposuw => smallest_word(b),
        Op::Pmovsxbw => widen(b, 8, 16, true),
        Op::Pmovsxbd => widen(b, 8, 32, true),
        Op::Pmovsxbq => widen(b, 8, 64, true),
        Op::Pmovsxwd => widen(b, 16, 32, true),
        Op::Pmovsxwq => widen(b, 16, 64, true),
        Op::Pmovsxdq => widen(b, 32, 64, true),
        Op::Pmovzxbw => widen(b, 8, 16, false),
        Op::Pmovzxbd => widen(b, 8, 32, false),
        Op::Pmovzxbq => widen(b, 8, 64, false),
        Op::Pmovzxwd => widen(b, 16, 32, false),
        Op::Pmovzxwq => widen(b, 16, 64, false),
        Op::Pmovzxdq => widen(b, 32, 64, false),
        Op::Psadbw => build(64, |half| {
            (0..8)
                .map(|at| lane(a, 8, 8 * half + at).abs_diff(lane(b, 8, 8 * half + at)))
                .sum()
        }),
        Op::Packsswb => pack::<16>(a, b, saturate),
        Op::Packssdw => pack::<32>(a, b, saturate),
        Op::Packuswb => pack::<16>(a, b, saturate_unsigned),
        Op::Punpcklbw => unpack(a, b, 8, false),
        Op::Punpcklwd => unpack(a, b, 16, false),
        Op::Punpckldq => unpack(a, b, 32, false),
        Op::Punpcklqdq => unpack(a, b, 64, false),
        Op::Punpckhbw => unpack(a, b, 8, true),
        Op::Punpckhwd => unpack(a, b, 16, true),
        Op::Punpckhdq => unpack(a, b, 32, true),
        Op::Punpckhqdq => unpack(a, b, 64, true),
        // Vector counts are the low 64 bits of the source.
        _ => shift(op, a, b as u64),
    }
}

/// AES field multiplication in GF(2^8), with the AES polynomial x^8+x^4+x^3+x+1.
fn aes_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    for _ in 0..8 {
        if b & 1 != 0 {
            product ^= a;
        }
        b >>= 1;
        a = (a << 1) ^ (if a & 0x80 != 0 { 0x1B } else { 0 });
    }
    product
}

/// The full polynomial product of two qwords, without reduction.
pub(crate) fn carryless_product(a: u64, b: u64) -> u128 {
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    if std::arch::is_aarch64_feature_detected!("aes")
        && std::arch::is_aarch64_feature_detected!("neon")
    {
        // SAFETY: Rust's AES runtime feature includes PMULL, and NEON was checked.
        return unsafe { carryless_product_arm64(a, b) };
    }

    let mut product = 0u128;
    for index in 0..64 {
        if b >> index & 1 != 0 {
            product ^= u128::from(a) << index;
        }
    }
    product
}

/// The caller must establish AArch64 Advanced SIMD and 64-bit PMULL support.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[target_feature(enable = "aes,neon")]
unsafe fn carryless_product_arm64(a: u64, b: u64) -> u128 {
    // Arm ACLE vmull_p64 uses PMULL with two 64-bit polynomial operands.
    core::arch::aarch64::vmull_p64(a, b)
}

/// SDM Vol. 2, Table 4-13: imm8[0] selects a qword of the first source and
/// imm8[4] selects one of the second. Every other immediate bit is ignored.
pub(crate) fn carryless_multiply_selected(first: u128, source: u128, imm: u64) -> u128 {
    let a = if imm & 0x01 != 0 {
        (first >> 64) as u64
    } else {
        first as u64
    };
    let b = if imm & 0x10 != 0 {
        (source >> 64) as u64
    } else {
        source as u64
    };
    carryless_product(a, b)
}

/// Multiplicative inverse in the AES field. Zero maps to zero, as FIPS 197's
/// S-box definition does.
fn aes_inverse(value: u8) -> u8 {
    if value == 0 {
        return 0;
    }
    let mut result = 1;
    let mut base = value;
    let mut exponent = 254;
    while exponent != 0 {
        if exponent & 1 != 0 {
            result = aes_mul(result, base);
        }
        base = aes_mul(base, base);
        exponent >>= 1;
    }
    result
}

/// FIPS 197 SubBytes transformation: invert in GF(2^8), then apply the affine
/// transform. The inverse table is derived by search, never copied in.
fn aes_sbox(value: u8) -> u8 {
    let inverse = aes_inverse(value);
    inverse
        ^ inverse.rotate_left(1)
        ^ inverse.rotate_left(2)
        ^ inverse.rotate_left(3)
        ^ inverse.rotate_left(4)
        ^ 0x63
}

fn aes_inverse_sbox(value: u8) -> u8 {
    (0..=u8::MAX)
        .find(|&candidate| aes_sbox(candidate) == value)
        .expect("every AES byte has an S-box preimage")
}

/// The 16 bytes are a column-major 4x4 state. Row r moves r columns left on
/// ShiftRows and right on InvShiftRows.
fn aes_shift_rows(state: [u8; 16], inverse: bool) -> [u8; 16] {
    let mut out = [0; 16];
    for row in 0..4 {
        for column in 0..4 {
            let from = (column + if inverse { 4 - row } else { row }) % 4;
            out[row + 4 * column] = state[row + 4 * from];
        }
    }
    out
}

fn aes_sub_bytes(state: [u8; 16], inverse: bool) -> [u8; 16] {
    let mut out = state;
    for byte in &mut out {
        *byte = if inverse {
            aes_inverse_sbox(*byte)
        } else {
            aes_sbox(*byte)
        };
    }
    out
}

fn aes_mix_columns(state: [u8; 16], inverse: bool) -> [u8; 16] {
    // Rows of the forward and inverse column matrices, where 1, 2 and 3 are
    // field elements and 9, 11, 13 and 14 come from the inverse polynomial.
    const FORWARD: [[u8; 4]; 4] = [[2, 3, 1, 1], [1, 2, 3, 1], [1, 1, 2, 3], [3, 1, 1, 2]];
    const INVERSE: [[u8; 4]; 4] = [
        [14, 11, 13, 9],
        [9, 14, 11, 13],
        [13, 9, 14, 11],
        [11, 13, 9, 14],
    ];
    let matrix = if inverse { INVERSE } else { FORWARD };
    let mut out = [0; 16];
    for column in 0..4 {
        for row in 0..4 {
            let mut value = 0;
            for index in 0..4 {
                value ^= aes_mul(matrix[row][index], state[4 * column + index]);
            }
            out[4 * column + row] = value;
        }
    }
    out
}

/// AESENC and AESDEC and their last-round forms, in the SDM's operation order.
fn aes_round(op: Op, state: u128, round_key: u128) -> u128 {
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    if std::arch::is_aarch64_feature_detected!("aes") {
        // SAFETY: the runtime feature check covers the Arm AES intrinsics.
        return unsafe {
            match op {
                Op::Aesenc => aes_round_arm64::<false, true>(state, round_key),
                Op::Aesenclast => aes_round_arm64::<false, false>(state, round_key),
                Op::Aesdec => aes_round_arm64::<true, true>(state, round_key),
                Op::Aesdeclast => aes_round_arm64::<true, false>(state, round_key),
                _ => unreachable!("not an AES round"),
            }
        };
    }

    aes_round_portable(op, state, round_key)
}

/// The caller must establish the Arm AES feature before calling this function.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[target_feature(enable = "aes")]
unsafe fn aes_round_arm64<const INVERSE: bool, const MIX_COLUMNS: bool>(
    state: u128,
    round_key: u128,
) -> u128 {
    use core::arch::aarch64::{
        vaesdq_u8, vaeseq_u8, vaesimcq_u8, vaesmcq_u8, vdupq_n_u8, vld1q_u8, vst1q_u8,
    };

    let mut bytes = state.to_le_bytes();
    // SAFETY: the local array provides all 16 bytes, with byte alignment.
    let state = unsafe { vld1q_u8(bytes.as_ptr()) };
    let zero = vdupq_n_u8(0);

    // AESE/AESD apply their key before the row shift and substitution.
    // The x86 round XORs the key after the optional column mix instead.
    let mut result = if INVERSE {
        vaesdq_u8(state, zero)
    } else {
        vaeseq_u8(state, zero)
    };
    if MIX_COLUMNS {
        result = if INVERSE {
            vaesimcq_u8(result)
        } else {
            vaesmcq_u8(result)
        };
    }
    // SAFETY: the result fits in the same 16-byte local array.
    unsafe { vst1q_u8(bytes.as_mut_ptr(), result) };
    u128::from_le_bytes(bytes) ^ round_key
}

fn aes_round_portable(op: Op, state: u128, round_key: u128) -> u128 {
    let inverse = matches!(op, Op::Aesdec | Op::Aesdeclast);
    let mut bytes = aes_shift_rows(state.to_le_bytes(), inverse);
    bytes = aes_sub_bytes(bytes, inverse);
    if matches!(op, Op::Aesenc | Op::Aesdec) {
        bytes = aes_mix_columns(bytes, inverse);
    }
    let key = round_key.to_le_bytes();
    for (byte, key_byte) in bytes.iter_mut().zip(&key) {
        *byte ^= key_byte;
    }
    u128::from_le_bytes(bytes)
}

/// AESKEYGENASSIST takes X1 and X3 from the source, as the SDM names them.
fn aes_keygen_assist(source: u128, imm: u64) -> u128 {
    let source = source.to_le_bytes();
    let x1: [u8; 4] = source[4..8].try_into().expect("four bytes");
    let x3: [u8; 4] = source[12..16].try_into().expect("four bytes");
    let sub_word = |word: [u8; 4]| word.map(aes_sbox);
    let rot_word = |word: [u8; 4]| [word[1], word[2], word[3], word[0]];
    let rcon = [imm as u8, 0, 0, 0];
    let mut out = [0; 16];
    out[..4].copy_from_slice(&sub_word(x1));
    for (at, (value, constant)) in rot_word(sub_word(x1)).iter().zip(&rcon).enumerate() {
        out[4 + at] = value ^ constant;
    }
    out[8..12].copy_from_slice(&sub_word(x3));
    for (at, (value, constant)) in rot_word(sub_word(x3)).iter().zip(&rcon).enumerate() {
        out[12 + at] = value ^ constant;
    }
    u128::from_le_bytes(out)
}

/// Result of an AES-NI operation. No AES form reads or writes RFLAGS.
pub(crate) fn aes(op: Op, old: u128, source: u128, imm: u64) -> u128 {
    match op {
        Op::Aesenc | Op::Aesenclast | Op::Aesdec | Op::Aesdeclast => aes_round(op, old, source),
        Op::Aesimc => u128::from_le_bytes(aes_mix_columns(source.to_le_bytes(), true)),
        Op::Aeskeygenassist => aes_keygen_assist(source, imm),
        _ => unreachable!("not an AES operation"),
    }
}

/// Result of a shuffle, blend or similar operation controlled by an immediate.
pub(crate) fn controlled(op: Op, old: u128, source: u128, imm: u64) -> u128 {
    match op {
        Op::Pshufd => shuffle_32(source, source, imm),
        Op::Pshuflw => shuffle_16(source, imm, 0),
        Op::Pshufhw => shuffle_16(source, imm, 4),
        Op::Shufps => shuffle_32(old, source, imm),
        Op::Palignr => align_right(old, source, imm),
        Op::Pblendw => blend(old, source, 16, imm),
        Op::Blendps => blend(old, source, 32, imm),
        Op::Blendpd => blend(old, source, 64, imm),
        Op::Insertps => insert_single(old, lane(source, 32, imm as u32 >> 6 & 3), imm),
        Op::Mpsadbw => sums_of_differences(old, source, imm),
        _ => build(64, |index| {
            let from = if index == 0 { old } else { source };
            lane(from, 64, (imm >> index & 1) as u32)
        }),
    }
}

/// Result of a shift by an immediate.
pub(crate) fn shift_by(op: Op, value: u128, count: u64) -> u128 {
    match op {
        Op::Psrldq => shift_bytes(value, count, false),
        Op::Pslldq => shift_bytes(value, count, true),
        op => shift(op, value, count),
    }
}

/// `old` with the lane that the immediate selects, modulo their number, taken from a
/// general register or memory.
pub(crate) fn insert_general<M: ExecMemory>(
    cpu: &CpuState,
    memory: &mut M,
    insn: &Insn,
    old: u128,
) -> Result<u128, ExitReason> {
    let width = insn.rm_size;
    let value = match rm_operand(insn)? {
        RmOperand::Reg(source) => read_reg(cpu, source, width.max(4)),
        RmOperand::Mem(operand) => read_mem(memory, address(cpu, &operand), width)?,
    };
    let bits = 8 * u64::from(width);
    let shift = bits * (insn.imm & (128 / bits - 1));
    let mask = low_mask(width);
    Ok(old & !(mask << shift) | (u128::from(value) & mask) << shift)
}

fn low_mask(size: u8) -> u128 {
    if size == 16 {
        u128::MAX
    } else {
        (1 << (8 * u32::from(size))) - 1
    }
}

/// Address of the memory operand, checked for 16-byte alignment where required.
fn aligned_address(cpu: &CpuState, insn: &Insn) -> Result<Option<u64>, ExitReason> {
    let Some(operand) = insn.memory() else {
        return Ok(None);
    };
    let address = address(cpu, &operand);
    let unaligned = FORMS[usize::from(insn.form)].unaligned;
    if insn.rm_size == 16 && !unaligned && !address.is_multiple_of(16) {
        return Err(ExitReason::GeneralProtection);
    }
    Ok(Some(address))
}

fn read_vector<M: ExecMemory>(memory: &mut M, address: u64, size: u8) -> Result<u128, ExitReason> {
    if size < 16 {
        return read_mem(memory, address, size).map(u128::from);
    }
    if !canonical_access(address, size) {
        return Err(ExitReason::GeneralProtection);
    }
    let mut bytes = [0; 16];
    memory
        .guest_read_bytes(address, &mut bytes)
        .map_err(ExitReason::MemoryFault)?;
    Ok(u128::from_le_bytes(bytes))
}

fn write_vector<M: ExecMemory>(
    memory: &mut M,
    address: u64,
    size: u8,
    value: u128,
) -> Result<(), ExitReason> {
    if size < 16 {
        return write_mem(memory, address, size, value as u64);
    }
    if !canonical_access(address, size) {
        return Err(ExitReason::GeneralProtection);
    }
    memory
        .guest_write_bytes(address, &value.to_le_bytes())
        .map_err(ExitReason::MemoryFault)
}

fn xmm(reg: RegOperand) -> usize {
    usize::from(reg.index)
}

/// Full XMM register, or zero-extended memory, named by ModRM `rm`.
pub(crate) fn read_rm<M: ExecMemory>(
    cpu: &CpuState,
    memory: &mut M,
    insn: &Insn,
) -> Result<u128, ExitReason> {
    match (aligned_address(cpu, insn)?, rm_operand(insn)?) {
        (Some(address), _) => read_vector(memory, address, insn.rm_size),
        (None, RmOperand::Reg(reg)) => Ok(cpu.xmm[xmm(reg)]),
        (None, RmOperand::Mem(_)) => Err(ExitReason::IllegalInstruction(0)),
    }
}

/// The immediate. INSERTPS ignores its source lane for memory, which has one lane.
pub(crate) fn lane_immediate(insn: &Insn) -> u64 {
    if insn.op == Op::Insertps && insn.memory().is_some() {
        insn.imm & 0x3F
    } else {
        insn.imm
    }
}

/// Execute a vector instruction. RIP is advanced by the caller.
pub(crate) fn execute<M: ExecMemory>(
    cpu: &mut CpuState,
    memory: &mut M,
    insn: &Insn,
) -> Result<(), ExitReason> {
    match insn.vex {
        Some(vex) => x86_avx::execute(cpu, memory, insn, vex),
        None => execute_legacy(cpu, memory, insn),
    }
}

/// These bit copies must complete all fault checks before changing registers:
/// the execution transaction omits its extended snapshot for these forms.
#[inline]
pub(crate) fn move_commits_after_read(insn: &Insn) -> bool {
    matches!(
        (insn.op, insn.encoding),
        (
            Op::Movaps | Op::Movups | Op::Movdqa | Op::Movdqu | Op::Movss | Op::Movsd | Op::Movq,
            Encoding::XmmRm | Encoding::RmXmm
        ) | (Op::Movd, Encoding::XmmGpr | Encoding::GprXmm)
    )
}

/// Execute a legacy instruction, or a VEX-encoded one whose result is not a vector.
pub(crate) fn execute_legacy<M: ExecMemory>(
    cpu: &mut CpuState,
    memory: &mut M,
    insn: &Insn,
) -> Result<(), ExitReason> {
    if !move_commits_after_read(insn) && x86_float::execute(cpu, memory, insn)? {
        return Ok(());
    }
    let reg = xmm(insn.reg);
    let in_memory = insn.memory().is_some();
    match (insn.op, insn.encoding) {
        (Op::Ldmxcsr, _) => {
            let value = read_rm(cpu, memory, insn)? as u32;
            if value & !Mxcsr::WRITABLE != 0 {
                return Err(ExitReason::GeneralProtection);
            }
            cpu.mxcsr = Mxcsr(value);
        }
        (Op::Stmxcsr, _) => {
            if let Some(address) = aligned_address(cpu, insn)? {
                write_mem(memory, address, 4, u64::from(cpu.mxcsr.0))?;
            }
        }
        (Op::Movd, Encoding::XmmGpr) => {
            let value = match rm_operand(insn)? {
                RmOperand::Reg(source) => read_reg(cpu, source, insn.size),
                RmOperand::Mem(operand) => read_mem(memory, address(cpu, &operand), insn.size)?,
            };
            cpu.xmm[reg] = u128::from(value);
        }
        (Op::Movd, _) => {
            let value = cpu.xmm[reg] as u64;
            match rm_operand(insn)? {
                RmOperand::Reg(target) => write_reg(cpu, target, insn.size, value),
                RmOperand::Mem(operand) => {
                    write_mem(memory, address(cpu, &operand), insn.size, value)?;
                }
            }
        }
        (_, Encoding::XmmGprImm) => {
            cpu.xmm[reg] = insert_general(cpu, memory, insn, cpu.xmm[reg])?;
        }
        (_, Encoding::GprXmmImm) => {
            let width = insn.rm_size;
            let bits = 8 * u32::from(width);
            let value = lane(cpu.xmm[reg], bits, insn.imm as u32 & (128 / bits - 1));
            match rm_operand(insn)? {
                // The rest of the register is cleared.
                RmOperand::Reg(target) => write_reg(cpu, target, width.max(4), value),
                RmOperand::Mem(operand) => {
                    write_mem(memory, address(cpu, &operand), width, value)?;
                }
            }
        }
        (Op::Pcmpestri | Op::Pcmpestrm | Op::Pcmpistri | Op::Pcmpistrm, _) => {
            x86_strings::execute(cpu, memory, insn)?;
        }
        (Op::Ptest, _) => {
            let source = read_rm(cpu, memory, insn)?;
            let value = cpu.xmm[reg];
            cpu.flags = RFlags {
                zf: value & source == 0,
                cf: !value & source == 0,
                ..RFlags::default()
            };
        }
        // The implicit address is RDI or zero-extended EDI according to the
        // address size. The sign bit of each mask byte decides whether it is
        // stored. Xenora's memory policy does not access unselected bytes;
        // hardware can vary in its masked-off addressing faults. The
        // non-temporal hint is an ordinary store here.
        (Op::Maskmovdqu, _) => {
            let RmOperand::Reg(mask_register) = rm_operand(insn)? else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let data = cpu.xmm[reg];
            let mask = cpu.xmm[xmm(mask_register)];
            let base = if insn.addr32 {
                u64::from(cpu.gpr[7] as u32)
            } else {
                cpu.gpr[7]
            };
            for byte in 0..16u128 {
                if mask >> (byte * 8 + 7) & 1 == 1 {
                    write_mem(
                        memory,
                        base.wrapping_add(byte as u64),
                        1,
                        (data >> (byte * 8)) as u64 & 0xFF,
                    )?;
                }
            }
        }
        // The sign bits of XMM0's lanes select the source.
        (Op::Pblendvb | Op::Blendvps | Op::Blendvpd, _) => {
            let source = read_rm(cpu, memory, insn)?;
            cpu.xmm[reg] = select(insn.op, cpu.xmm[reg], source, cpu.xmm[0]);
        }
        (Op::Pextrw, _) => {
            let value = lane(read_rm(cpu, memory, insn)?, 16, (insn.imm & 7) as u32);
            write_reg(cpu, insn.reg, insn.size, value);
        }
        (Op::Movmskps | Op::Movmskpd | Op::Pmovmskb, _) => {
            let bits = match insn.op {
                Op::Movmskps => 32,
                Op::Movmskpd => 64,
                _ => 8,
            };
            let value = read_rm(cpu, memory, insn)?;
            let signs = (0..128 / bits).fold(0, |out, index| {
                out | (lane(value, bits, index) >> (bits - 1)) << index
            });
            write_reg(cpu, insn.reg, insn.size, signs);
        }
        // MOVHLPS and MOVLHPS are the register forms of these opcodes.
        (Op::Movlps, Encoding::XmmRm) => {
            let source = read_rm(cpu, memory, insn)?;
            let low = if in_memory { source } else { source >> 64 };
            cpu.xmm[reg] = cpu.xmm[reg] & !low_mask(8) | low;
        }
        (Op::Movhps, Encoding::XmmRm) => {
            let source = read_rm(cpu, memory, insn)?;
            cpu.xmm[reg] = cpu.xmm[reg] & low_mask(8) | source << 64;
        }
        (Op::Movhps, _) => {
            if let Some(address) = aligned_address(cpu, insn)? {
                write_vector(memory, address, 8, cpu.xmm[reg] >> 64)?;
            }
        }
        // Scalar loads from memory clear the rest of the register; between
        // registers MOVSS and MOVSD merge and MOVQ clears.
        (Op::Movss | Op::Movsd, Encoding::XmmRm) if !in_memory => {
            let mask = low_mask(insn.rm_size);
            let source = read_rm(cpu, memory, insn)?;
            cpu.xmm[reg] = cpu.xmm[reg] & !mask | source & mask;
        }
        (
            Op::Movaps
            | Op::Movups
            | Op::Movdqa
            | Op::Movdqu
            | Op::Movntdqa
            | Op::Movss
            | Op::Movsd
            | Op::Movq,
            Encoding::XmmRm,
        ) => {
            cpu.xmm[reg] = read_rm(cpu, memory, insn)? & low_mask(insn.rm_size);
        }
        (_, Encoding::RmXmm) => {
            let mask = low_mask(insn.rm_size);
            let value = cpu.xmm[reg] & mask;
            match (aligned_address(cpu, insn)?, rm_operand(insn)?) {
                (Some(address), _) => write_vector(memory, address, insn.rm_size, value)?,
                (None, RmOperand::Reg(target)) => {
                    let target = &mut cpu.xmm[xmm(target)];
                    *target = match insn.op {
                        Op::Movq => value,
                        _ => *target & !mask | value,
                    };
                }
                (None, RmOperand::Mem(_)) => return Err(ExitReason::IllegalInstruction(0)),
            }
        }
        (_, Encoding::RmImmXmm) => {
            if let RmOperand::Reg(target) = rm_operand(insn)? {
                let target = &mut cpu.xmm[xmm(target)];
                *target = shift_by(insn.op, *target, insn.imm);
            }
        }
        (Op::Aeskeygenassist, Encoding::XmmRmImm) => {
            let source = read_rm(cpu, memory, insn)?;
            cpu.xmm[reg] = aes(insn.op, cpu.xmm[reg], source, insn.imm);
        }
        (
            Op::Aesenc | Op::Aesenclast | Op::Aesdec | Op::Aesdeclast | Op::Aesimc,
            Encoding::XmmRm,
        ) => {
            let source = read_rm(cpu, memory, insn)?;
            cpu.xmm[reg] = aes(insn.op, cpu.xmm[reg], source, 0);
        }
        (Op::Pclmulqdq, Encoding::XmmRmImm) => {
            // The first source is the destination register in the legacy form.
            let source = read_rm(cpu, memory, insn)?;
            cpu.xmm[reg] = carryless_multiply_selected(cpu.xmm[reg], source, insn.imm);
        }
        (_, Encoding::XmmRmImm) => {
            let source = read_rm(cpu, memory, insn)?;
            cpu.xmm[reg] = controlled(insn.op, cpu.xmm[reg], source, lane_immediate(insn));
        }
        (op, _) => {
            let source = read_rm(cpu, memory, insn)?;
            cpu.xmm[reg] = packed(op, cpu.xmm[reg], source);
        }
    }
    Ok(())
}

#[cfg(all(test, target_arch = "aarch64", target_endian = "little"))]
mod tests {
    use super::{
        Op, aes_round, aes_round_arm64, aes_round_portable, carryless_multiply_selected,
        carryless_product_arm64,
    };

    #[test]
    fn arm64_pmull_matches_polynomial_products() {
        if !std::arch::is_aarch64_feature_detected!("aes")
            || !std::arch::is_aarch64_feature_detected!("neon")
        {
            eprintln!("Arm PMULL unavailable; intrinsic comparison skipped");
            return;
        }

        // Multiplication adds the degrees of monomials, even above bit 63.
        for a in 0..64 {
            for b in 0..64 {
                // SAFETY: both native features were checked before the loop.
                let product = unsafe { carryless_product_arm64(1 << a, 1 << b) };
                assert_eq!(product, 1u128 << (a + b), "degrees {a}, {b}");
            }
        }

        let first = (1u128 << (64 + 11)) | (1 << 1);
        let source = (1u128 << (64 + 27)) | (1 << 3);
        for imm in 0..=255 {
            let degree = match imm & 0x11 {
                0x00 => 4,
                0x01 => 14,
                0x10 => 28,
                _ => 38,
            };
            assert_eq!(carryless_multiply_selected(first, source, imm), 1 << degree);
        }
        eprintln!("verified Arm PMULL across 4096 monomial pairs and 256 immediates");
    }

    #[test]
    fn arm64_aes_rounds_match_portable_rounds() {
        if !std::arch::is_aarch64_feature_detected!("aes") {
            eprintln!("Arm AES unavailable; intrinsic comparison skipped");
            return;
        }

        type NativeRound = unsafe fn(u128, u128) -> u128;
        let rounds: [(Op, NativeRound); 4] = [
            (Op::Aesenc, aes_round_arm64::<false, true>),
            (Op::Aesenclast, aes_round_arm64::<false, false>),
            (Op::Aesdec, aes_round_arm64::<true, true>),
            (Op::Aesdeclast, aes_round_arm64::<true, false>),
        ];

        let mut seed = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128;
        let mut next = || {
            seed ^= seed << 23;
            seed ^= seed >> 17;
            seed ^= seed << 26;
            seed
        };
        let inputs = [
            (0, 0),
            (0, u128::MAX),
            (u128::MAX, 0),
            (u128::MAX, u128::MAX),
        ]
        .into_iter()
        .chain((0..256).map(|_| (next(), next())));
        for (index, (state, key)) in inputs.enumerate() {
            for (op, native) in rounds {
                let expected = aes_round_portable(op, state, key);
                // SAFETY: the test checks the AES feature before calling any round.
                assert_eq!(
                    unsafe { native(state, key) },
                    expected,
                    "{op:?} case {index}"
                );
                assert_eq!(aes_round(op, state, key), expected, "{op:?} case {index}");
            }
        }
        eprintln!("verified all four Arm AES rounds across 260 input pairs");
    }
}
