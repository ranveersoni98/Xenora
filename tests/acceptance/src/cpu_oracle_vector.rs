// SPDX-License-Identifier: GPL-3.0-or-later

//! The packed SSE2, AVX2 and FMA expectations of [`crate::cpu_oracle`], under
//! the same rule: nothing here calls Xenora's decoder or semantics.

use crate::cpu_oracle::{Inputs, OUTPUTS, Outputs, UNWRITTEN, state};

/// Expected output of a blocked workload (dispatch identifiers from 200).
pub fn expected_blocked(id: u64, input: &Inputs) -> Outputs {
    let mut out = [UNWRITTEN; OUTPUTS];
    // Every vector form reads YMM0 from in[0..4] and YMM1 from in[4..8].
    let a = bytes_of(&input[0..4]);
    let b = bytes_of(&input[4..8]);
    match id {
        200 => {
            for i in 0..4 {
                let (x, y) = (input[i], input[4 + i]);
                out[i] = x & y;
                out[4 + i] = !x & y;
                out[8 + i] = x | y;
                out[12 + i] = x ^ y;
            }
        }
        201 => put16(&mut out, 0, a[..16].iter().map(|&v| u16::from(v))),
        202 => put16(&mut out, 0, a[..16].iter().map(|&v| v as i8 as u16)),
        // Each 128-bit half of the first source is the high half of a 32-byte
        // value that is shifted right five bytes (Intel SDM, VPALIGNR).
        203 => put(
            &mut out,
            0,
            [0usize, 16].iter().flat_map(|&lane| {
                let joined = [&b[lane..lane + 16], &a[lane..lane + 16]].concat();
                joined[5..21].to_vec()
            }),
        ),
        204 => {
            let (x, y) = (words16(&a), words16(&b));
            put16(
                &mut out,
                0,
                (0..16).map(|i| if (0xa5 >> (i % 8)) & 1 == 1 { y[i] } else { x[i] } as u16),
            );
        }
        205 => {
            let mut full = [UNWRITTEN; OUTPUTS];
            state(input, &mut full);
            out[..2].copy_from_slice(&full[25..27]);
        }
        _ => unreachable!("no oracle for blocked workload {id}"),
    }
    out
}

fn bytes_of(words: &[u64]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn words16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| i16::from_le_bytes(c))
        .collect()
}

fn words32(bytes: &[u8]) -> Vec<u32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect()
}

/// Write packed bytes into consecutive output words starting at `at`.
pub(crate) fn put(out: &mut Outputs, at: usize, bytes: impl IntoIterator<Item = u8>) {
    let bytes: Vec<u8> = bytes.into_iter().collect();
    for (n, &chunk) in bytes.as_chunks::<8>().0.iter().enumerate() {
        out[at + n] = u64::from_le_bytes(chunk);
    }
}

fn put16(out: &mut Outputs, at: usize, lanes: impl IntoIterator<Item = u16>) {
    put(out, at, lanes.into_iter().flat_map(u16::to_le_bytes));
}

fn put32(out: &mut Outputs, at: usize, lanes: impl IntoIterator<Item = u32>) {
    put(out, at, lanes.into_iter().flat_map(u32::to_le_bytes));
}

fn putf32(out: &mut Outputs, at: usize, lanes: impl IntoIterator<Item = f32>) {
    put32(out, at, lanes.into_iter().map(f32::to_bits));
}

fn saturate_i8(value: i16) -> u8 {
    value.clamp(-128, 127) as i8 as u8
}

fn saturate_i16(value: i32) -> u16 {
    value.clamp(-32768, 32767) as i16 as u16
}

pub(crate) fn sse2(input: &Inputs, out: &mut Outputs) {
    let a = bytes_of(&input[0..2]);
    let b = bytes_of(&input[2..4]);
    let (aw, bw) = (words16(&a), words16(&b));
    let (ad, bd) = (words32(&a), words32(&b));
    let pairs8 = || a.iter().copied().zip(b.iter().copied());
    let pairs16 = || aw.iter().copied().zip(bw.iter().copied());
    put(out, 0, pairs8().map(|(x, y)| x.wrapping_add(y)));
    out[2] = input[0].wrapping_sub(input[2]);
    out[3] = input[1].wrapping_sub(input[3]);
    put(out, 4, pairs8().map(|(x, y)| x.saturating_sub(y)));
    put16(out, 6, pairs16().map(|(x, y)| x.saturating_add(y) as u16));
    put16(out, 8, pairs16().map(|(x, y)| x.wrapping_mul(y) as u16));
    put16(
        out,
        10,
        pairs16().map(|(x, y)| ((u32::from(x as u16) * u32::from(y as u16)) >> 16) as u16),
    );
    put32(
        out,
        12,
        (0..4).map(|i| {
            let product = |n: usize| i32::from(aw[n]) * i32::from(bw[n]);
            product(2 * i).wrapping_add(product(2 * i + 1)) as u32
        }),
    );
    for half in 0..2 {
        out[14 + half] = (half * 8..half * 8 + 8)
            .map(|i| u64::from(a[i].abs_diff(b[i])))
            .sum();
    }
    put(out, 16, aw.iter().chain(&bw).map(|&v| saturate_i8(v)));
    put(out, 18, (0..8).flat_map(|i| [a[i], b[i]]));
    put32(out, 20, (0..4).map(|i| ad[(0x1b >> (2 * i)) & 3]));
    put32(out, 22, ad.iter().map(|&v| v << 5));
    put32(out, 24, bd.iter().map(|&v| (v as i32 >> 7) as u32));
    put(
        out,
        26,
        pairs8().map(|(x, y)| if (x as i8) > (y as i8) { 0xff } else { 0 }),
    );
    out[28] = (0..16).map(|i| u64::from(a[i] >> 7) << i).sum();
    put(out, 29, pairs8().map(|(x, y)| x.min(y)));
    put16(out, 31, pairs16().map(|(x, y)| x.max(y) as u16));
    put(
        out,
        33,
        pairs8().map(|(x, y)| (u16::from(x) + u16::from(y)).div_ceil(2) as u8),
    );

    // _mm_set_epi32 lists lane 3 first.
    let lane = |n: usize| (input[n] % 4001) as i32 - 2000;
    let x = [lane(7), lane(6), lane(5), lane(4)].map(|v| v as f32 / 4.0);
    let y = [1.5f32, 7.25, -0.5, 3.0];
    let each = |op: fn(f32, f32) -> f32| (0..4).map(move |i| op(x[i], y[i]));
    putf32(out, 35, each(|x, y| x + y));
    putf32(out, 37, each(|x, y| x * y));
    putf32(out, 39, each(|x, y| x / y));
    putf32(out, 41, x.iter().map(|v| v.abs()));
    putf32(out, 43, each(|x, y| if x < y { x } else { y }));
    putf32(out, 45, each(|x, y| if x > y { x } else { y }));
    put32(out, 47, (0..4).map(|i| if x[i] < y[i] { !0 } else { 0 }));
    put32(out, 49, x.iter().map(|v| v.round_ties_even() as i32 as u32));
    put32(out, 51, x.iter().map(|v| *v as i32 as u32));
    putf32(out, 53, [x[2], x[3], y[0], y[1]]);
}

pub(crate) fn avx2(input: &Inputs, out: &mut Outputs) {
    let a = bytes_of(&input[0..4]);
    let b = bytes_of(&input[4..8]);
    let order = bytes_of(&input[8..12]);
    let (ad, bd, od) = (words32(&a), words32(&b), words32(&order));
    put32(out, 0, (0..8).map(|i| ad[i].wrapping_add(bd[i])));
    put32(out, 4, (0..8).map(|i| ad[i].wrapping_mul(bd[i])));
    put32(out, 8, (0..8).map(|i| ad[(od[i] & 7) as usize]));
    // A count of 32 or more clears a logical shift and sign-fills an
    // arithmetic one (Intel SDM Vol. 2C, VPSLLVD and VPSRAVD).
    put32(
        out,
        12,
        (0..8).map(|i| ad[i].checked_shl(bd[i] >> 26).unwrap_or(0)),
    );
    put32(
        out,
        16,
        (0..8).map(|i| (ad[i] as i32 >> (bd[i] >> 26).min(31)) as u32),
    );
    put(
        out,
        20,
        (0..32).map(|i| {
            if b[i] & 0x80 != 0 {
                0
            } else {
                a[(i & 16) + usize::from(b[i] & 15)]
            }
        }),
    );
    // VPACKSSDW packs each 128-bit half of both sources separately.
    put16(
        out,
        24,
        [0usize, 4].iter().flat_map(|&base| {
            ad[base..base + 4]
                .iter()
                .chain(&bd[base..base + 4])
                .map(|&v| saturate_i16(v as i32))
                .collect::<Vec<_>>()
        }),
    );
    for i in 0..4 {
        let greater = (input[i] as i64) > (input[4 + i] as i64);
        out[28 + i] = if greater { !0 } else { 0 };
    }
    put(
        out,
        32,
        (0..32).map(|i| if order[i] & 0x80 != 0 { b[i] } else { a[i] }),
    );
    let x: Vec<f32> = ad.iter().map(|&v| (v as i32 >> 12) as f32).collect();
    let y: Vec<f32> = bd.iter().map(|&v| (v as i32 >> 16) as f32 + 0.5).collect();
    putf32(out, 36, (0..8).map(|i| x[i] + y[i]));
    putf32(out, 40, (0..8).map(|i| x[i] / y[i]));
    putf32(out, 44, x[4..8].iter().chain(&y[0..4]).copied());
    put32(
        out,
        48,
        y.iter().map(|v| (v * 0.25).round_ties_even() as i32 as u32),
    );
    putf32(
        out,
        52,
        (0..8).map(|i| if od[i] >> 31 != 0 { y[i] } else { x[i] }),
    );
    put32(out, 56, ad[4..8].iter().copied());
    out[58] = (0..32).map(|i| u64::from(b[i] >> 7) << i).sum();
}

pub(crate) fn fma(input: &Inputs, out: &mut Outputs) {
    // Fused: (1 + e)(1 - e) - 1 = -e^2, with e = 2^-23 and 2^-52.
    out[0] = u64::from((-(2f32.powi(-46))).to_bits());
    out[1] = (-(2f64.powi(-104))).to_bits();
    let lanes = |words: &[u64], shift: u32, divisor: f32| -> Vec<f32> {
        words32(&bytes_of(words))
            .iter()
            .map(|&v| (v as i32 >> shift) as f32 / divisor)
            .collect()
    };
    let a = lanes(&input[0..4], 8, 7.0);
    let b = lanes(&input[4..8], 12, 11.0);
    let c = lanes(&input[8..12], 4, 13.0);
    let mut forms = |at: usize, op: &dyn Fn(usize) -> f32| putf32(out, at, (0..8).map(op));
    forms(2, &|i| a[i].mul_add(b[i], c[i]));
    forms(6, &|i| a[i].mul_add(b[i], -c[i]));
    forms(10, &|i| (-a[i]).mul_add(b[i], c[i]));
    forms(14, &|i| (-a[i]).mul_add(b[i], -c[i]));
    // VFMADDSUB subtracts in even lanes and adds in odd ones; VFMSUBADD is
    // the reverse.
    forms(18, &|i| {
        a[i].mul_add(b[i], if i % 2 == 0 { -c[i] } else { c[i] })
    });
    forms(22, &|i| {
        a[i].mul_add(b[i], if i % 2 == 0 { c[i] } else { -c[i] })
    });
    for i in 0..4 {
        out[26 + i] = f64::from(a[i])
            .mul_add(f64::from(b[i]), 1.0 / 3.0)
            .to_bits();
    }
}
