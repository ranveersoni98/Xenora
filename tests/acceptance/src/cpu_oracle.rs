// SPDX-License-Identifier: GPL-3.0-or-later

//! Expected V1 results, computed on the host from the guest program's source
//! semantics.
//!
//! Nothing here reads the guest image or calls Xenora's decoder or instruction
//! semantics. Integer and IEEE 754 arithmetic come from Rust on ARM64. Where
//! x86 differs from ARM64 (the default NaN, out-of-range conversions, shift
//! counts and vector lane order) the x86 rule is written out with its source
//! in the Intel SDM.

pub use crate::cpu_oracle_vector::expected_blocked;
use crate::cpu_oracle_vector::{avx2, fma, put, sse2};

/// Number of 64-bit words in the guest output buffer.
pub const OUTPUTS: usize = 64;
/// Value of every output word a workload does not write.
pub const UNWRITTEN: u64 = 0xa5a5_a5a5_a5a5_a5a5;

pub type Inputs = [u64; 16];
pub type Outputs = [u64; OUTPUTS];

/// The x86 default quiet NaN has its sign bit set (Intel SDM Vol. 1,
/// table 4-3). ARM64 hosts generate the positive one.
const DEFAULT_NAN: u64 = 0xfff8_0000_0000_0000;

/// Expected output buffer of the workload with dispatch identifier `id`.
pub fn expected(id: u64, input: &Inputs) -> Outputs {
    let mut out = [UNWRITTEN; OUTPUTS];
    match id {
        0 => integer(input, &mut out),
        1 => branches(input, &mut out),
        2 => calls(input, &mut out),
        3 => addressing(input, &mut out),
        4 => float(input, &mut out),
        5 => sse2(input, &mut out),
        6 => avx2(input, &mut out),
        7 => fma(input, &mut out),
        8 => state(input, &mut out),
        _ => unreachable!("no oracle for workload {id}"),
    }
    out
}

fn integer(input: &Inputs, out: &mut Outputs) {
    let [a, b, c, d] = [input[0], input[1], input[2], input[3]];
    let divisor = ((c & 0x7fff_ffff) | 1) as i64;
    let left = (u128::from(a) << 64) | u128::from(b);
    let right = (u128::from(c) << 64) | u128::from(d);
    let values = [
        a.wrapping_add(b),
        a.wrapping_sub(b),
        a.wrapping_mul(b),
        a / (b | 1),
        a % (b | 1),
        (a as i64 / divisor) as u64,
        (a as i64 % divisor) as u64,
        ((u128::from(a) * u128::from(b)) >> 64) as u64,
        ((i128::from(a as i64) * i128::from(b as i64)) >> 64) as u64,
        a.rotate_left((d & 63) as u32),
        u64::from((b as u32).rotate_right((d & 31) as u32)),
        (a as i64 >> (d & 63)) as u64,
        a >> (c & 63),
        a << (b & 63),
        u64::from(a.count_ones()),
        a.swap_bytes(),
        u64::from((b | (1 << 63)).trailing_zeros()),
        u64::from((b | 1).leading_zeros()),
        u64::from(a.wrapping_mul(3) as u8)
            | (u64::from(b.wrapping_sub(c) as u16) << 8)
            | (u64::from(c.wrapping_mul(d) as u32) << 24),
        (i64::from(a as i8) + i64::from(b as i16) + i64::from(c as i32)) as u64,
        (left.wrapping_add(right) >> 64) as u64,
        left.wrapping_add(right) as u64,
        (left.wrapping_sub(right) >> 64) as u64,
        (a >> (b & 63)) & 1,
        (a | (1 << (c & 63))) & !(1 << (d & 63)),
    ];
    out[..values.len()].copy_from_slice(&values);
}

fn branches(input: &Inputs, out: &mut Outputs) {
    let mut state = input[0];
    let mut acc = 0u64;
    for i in 0..200u64 {
        acc = match state & 7 {
            0 => acc.wrapping_add(state >> 3),
            1 => acc ^ state.wrapping_mul(31),
            2 => acc.rotate_left(7).wrapping_add(i),
            3 => acc.wrapping_sub(i.wrapping_mul(1_000_003)),
            4 => acc | (1 << (i & 63)),
            5 => acc & !(state >> 11),
            6 => acc.wrapping_add(acc << 2),
            _ => !acc,
        };
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state ^= state >> 29;
    }
    let mut n = input[1] % 100_000 + 1;
    let mut steps = 0;
    while n != 1 {
        n = if n & 1 == 1 { 3 * n + 1 } else { n / 2 };
        steps += 1;
    }
    let (c, d) = (input[2], input[3]);
    let order = u64::from((c as i64) < (d as i64))
        | (u64::from(c < d) << 1)
        | (u64::from((c as i32) > (d as i32)) << 2)
        | (u64::from((c as u32) >= (d as u32)) << 3);
    out[..4].copy_from_slice(&[acc, state, steps, order]);
}

fn calls(input: &Inputs, out: &mut Outputs) {
    let (mut previous, mut fib) = (0u64, 1u64);
    for _ in 1..5 + input[0] % 12 {
        (previous, fib) = (fib, previous + fib);
    }
    out[0] = fib;
    // A(2, n) = 2n + 3.
    out[1] = 2 * (input[1] % 32) + 3;
    let mut acc = input[2];
    for i in 0..64 {
        let b = input[3].wrapping_add(i);
        acc = match (acc >> 5) & 3 {
            0 => acc.wrapping_add(b),
            1 => acc ^ b,
            2 => acc.wrapping_mul(b).wrapping_add(1),
            _ => acc.wrapping_sub(b),
        };
    }
    out[2] = acc;
    let weighted = [
        (input[4], 1u64),
        (input[5], 3),
        (input[6], 5),
        (input[7], 7),
        (input[8], 11),
        // (n % 1000) / 2 * 2 and (n % 1000) / 4 * 4 are exact.
        (input[9] % 1000, 1),
        (input[10], 13),
        (input[11] % 1000, 1),
        (u64::from(input[12] as u32), 17),
        (u64::from(input[13] as u16), 19),
    ];
    out[3] = weighted.iter().fold(0u64, |sum, &(value, weight)| {
        sum.wrapping_add(value.wrapping_mul(weight))
    });
    let frame: Vec<u64> = (0..256u64)
        .map(|i| input[(i & 15) as usize].wrapping_add(i))
        .collect();
    out[4] = frame
        .iter()
        .rev()
        .fold(0u64, |sum, &word| sum.rotate_left(1) ^ word);
}

fn addressing(input: &Inputs, out: &mut Outputs) {
    let mut scratch = [0u8; 512];
    for (i, byte) in scratch.iter_mut().enumerate() {
        *byte = ((input[i % 16] >> (8 * (i % 8))) as u8).wrapping_add(i as u8);
    }
    let load = |bytes: &[u8; 512], at: usize, length: usize| -> u64 {
        (0..length).fold(0, |word, n| word | u64::from(bytes[at + n]) << (8 * n))
    };
    let mut acc = 0u64;
    let mut i = 1;
    while i < 480 {
        acc = acc
            .wrapping_add(scratch[i] as i8 as u64)
            .wrapping_add(load(&scratch, i, 2) as u16 as i16 as u64)
            .wrapping_add(load(&scratch, i + 2, 4))
            .wrapping_add(load(&scratch, i + 6, 8));
        i += 13;
    }
    out[0] = acc;
    out[1] = load(&scratch, 24 + (input[0] % 32) as usize * 8, 8);
    scratch[384..424].fill(input[1] as u8);
    scratch.copy_within(64..128, 448);
    out[2] = scratch
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
    // Fetch-add, exchange, a succeeding and then a failing compare-exchange.
    let sum = input[2].wrapping_add(input[3]);
    out[3..9].copy_from_slice(&[input[2], sum, 1, 0, input[5], input[5]]);
}

fn float(input: &Inputs, out: &mut Outputs) {
    let x = ((input[0] % 2_000_003) as i64 - 1_000_001) as f64 / 997.0;
    let y = ((input[1] % 2_000_003) as i64 - 1_000_001) as f64 / 991.0;
    let (fx, fy) = (x as f32, y as f32);
    let single = |value: f32| u64::from(value.to_bits());
    let values = [
        (x + y).to_bits(),
        (x - y).to_bits(),
        (x * y).to_bits(),
        (x / y).to_bits(),
        x.abs().sqrt().to_bits(),
        single(fx + fy),
        single(fx * fy),
        single(fx / fy),
        single(fx.abs().sqrt()),
        x as i64 as u64,
        i64::from(fy as i32) as u64,
        u64::from(x < y) | (u64::from(x == y) << 1) | (u64::from(fx > fy) << 2),
        if x < y { x } else { y }.to_bits(),
        if x > y { x } else { y }.to_bits(),
        (input[2] as i64 as f64).to_bits(),
        single(input[3] as i64 as f32),
        f64::from(fx).to_bits(),
        // +0 + -0, -0 + -0 and -1 / +0.
        0,
        0x8000_0000_0000_0000,
        0xfff0_0000_0000_0000,
        DEFAULT_NAN, // inf - inf
        DEFAULT_NAN, // 0 * inf
        DEFAULT_NAN, // sqrt(-1)
        // DBL_MIN / 4 is the subnormal 2^-1024; times 4 is DBL_MIN again.
        0x0004_0000_0000_0000,
        0x0010_0000_0000_0000,
        // The quieted signalling NaN keeps its payload.
        0x7ff8_0000_0000_0123,
    ];
    out[..values.len()].copy_from_slice(&values);
}

pub(crate) fn state(input: &Inputs, out: &mut Outputs) {
    // Windows and reset default: all exceptions masked, round to nearest.
    out[0] = 0x1f80;
    // 1/3, -1/3, cvtsd2si(2.5) and cvtsd2si(-2.5) under each rounding mode:
    // nearest-even, toward -inf, toward +inf, toward zero.
    let third: [u64; 4] = [
        0x3fd5_5555_5555_5555,
        0x3fd5_5555_5555_5555,
        0x3fd5_5555_5555_5556,
        0x3fd5_5555_5555_5555,
    ];
    let negative_third: [u64; 4] = [
        0xbfd5_5555_5555_5555,
        0xbfd5_5555_5555_5556,
        0xbfd5_5555_5555_5555,
        0xbfd5_5555_5555_5555,
    ];
    let half: [i64; 4] = [2, 2, 3, 2];
    let negative_half: [i64; 4] = [-2, -3, -2, -2];
    for mode in 0..4 {
        out[1 + mode * 4..5 + mode * 4].copy_from_slice(&[
            third[mode],
            negative_third[mode],
            half[mode] as u64,
            negative_half[mode] as u64,
        ]);
    }
    let mut carry = 0u64;
    for i in 0..4 {
        let sum = u128::from(input[i]) + u128::from(input[4 + i]) + u128::from(carry);
        out[17 + i] = sum as u64;
        carry = (sum >> 64) as u64;
    }
    out[21] = carry;
    let (low, first) = input[0].overflowing_sub(input[4]);
    let (middle, second) = input[1].overflowing_sub(input[5]);
    let (high, third_borrow) = middle.overflowing_sub(u64::from(first));
    out[22] = low;
    out[23] = high;
    out[24] = u64::from(second || third_borrow);
    let (a, b) = (input[8], input[9]);
    let sum = a.wrapping_add(b);
    out[25] = sum;
    let carry_flag = a.checked_add(b).is_none();
    let parity = (sum as u8).count_ones().is_multiple_of(2);
    let adjust = (a & 15) + (b & 15) > 15;
    let overflow = (a as i64).checked_add(b as i64).is_none();
    out[26] = u64::from(carry_flag)
        | (u64::from(parity) << 2)
        | (u64::from(adjust) << 4)
        | (u64::from(sum == 0) << 6)
        | ((sum >> 63) << 7)
        | (u64::from(overflow) << 11);
    // STD; REP MOVSB copies twelve bytes downwards from source[15] to
    // target[11], so target[0..12] = source[4..16].
    let mut target = [0u8; 16];
    for (i, byte) in target.iter_mut().take(12).enumerate() {
        let n = i + 4;
        *byte = ((input[10] >> (n % 8 * 8)) as u8) ^ (n as u8).wrapping_mul(17);
    }
    put(out, 27, target);
}
