// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in VOP3P integer and dot-product
//! fixtures.
//!
//! `vop3p-integer.s` folds the fourteen packed 16-bit integer forms and
//! `vop3p-dot.s` folds the six dot-product forms, each against the packed
//! constants `0x3c01b2a1` and `0x80017fff`. The evaluator below replays the
//! documented per-half and per-element semantics from
//! `docs/shaders/packed-math.md` (AMD RDNA 2 ISA guide 12.10, printed pages
//! 162-165): wrapping 16-bit arithmetic, signed or unsigned min/max,
//! per-half four-bit shift counts, and the integer dot products that sum
//! signed or unsigned lanes plus the accumulator. It does not come from the
//! reference interpreter, the compiler or the decoder.
//!
//! `the_vop3p_fixtures_match_the_hand_derived_output` is the headless CPU
//! case; `the_vop3p_fixtures_match_on_native_metal` is the ignored Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: usize = 32;
const C1: u32 = 0x3c01_b2a1; // v2 in both fixtures.
const C2: u32 = 0x8001_7fff; // v3, the dot accumulator seed.

fn input() -> Vec<u32> {
    (0..LANES)
        .map(|index| {
            let index = index as u32;
            index.wrapping_mul(0x9e37_79b9) ^ 0x5a5a_5a5a
        })
        .collect()
}

fn halves(x: u32) -> (u16, u16) {
    (x as u16, (x >> 16) as u16)
}

fn pack(low: u16, high: u16) -> u32 {
    u32::from(low) | (u32::from(high) << 16)
}

fn s16(half: u16) -> i32 {
    half as i16 as i32
}

fn s8(byte: u8) -> i32 {
    byte as i8 as i32
}

fn s4(nibble: u8) -> i32 {
    let value = i32::from(nibble & 0xf);
    if nibble & 0x8 != 0 { value - 16 } else { value }
}

/// Per-half operation helper: `op` receives the low and high halves.
fn per_half(a: u32, b: u32, op: impl Fn(u16, u16) -> u16) -> u32 {
    let (al, ah) = halves(a);
    let (bl, bh) = halves(b);
    pack(op(al, bl), op(ah, bh))
}

/// `vop3p-integer.s`, replaying each packed form over the two constants.
fn integer_expected(x: u32) -> u32 {
    let v3 = per_half(x, C1, |a, b| a.wrapping_add(b)); // pk_add_u16
    let v4 = per_half(v3, C1, |a, b| a.wrapping_add(b)); // pk_add_i16
    let v5 = per_half(v4, C1, |a, b| a.wrapping_sub(b)); // pk_sub_u16
    let v6 = per_half(v5, x, |a, b| a.wrapping_sub(b)); // pk_sub_i16
    let v7 = per_half(v6, C1, |a, b| {
        let product = u32::from(a) * u32::from(b);
        product as u16 // low 16 bits of each unsigned product
    });
    let v8 = per_half(v7, x, |a, b| (a as i16).min(b as i16) as u16);
    let v9 = per_half(v8, C1, |a, b| (a as i16).max(b as i16) as u16);
    let v10 = per_half(v9, x, u16::min);
    let v11 = per_half(v10, C1, u16::max);
    // Shift counts: the low four bits of each count half select its lane.
    let (xl, xh) = halves(x);
    let v12 = per_half(C1, v11, |count, value| {
        value.wrapping_shl(u32::from(count & 0xf))
    });
    let v13 = per_half(x, v12, |count, value| {
        value.wrapping_shr(u32::from(count & 0xf))
    });
    let v14 = per_half(C1, v13, |count, value| {
        ((value as i16).wrapping_shr(u32::from(count & 0xf))) as u16
    });
    // pk_mad_i16 v15, v14, v1, v2: S0 * S1 + S2 per half, wrapping at 16 bits.
    let (l14, h14) = halves(v14);
    let (cl1, ch1) = halves(C1);
    let v15 = pack(
        s16(l14).wrapping_mul(s16(xl)).wrapping_add(s16(cl1)) as u16,
        s16(h14).wrapping_mul(s16(xh)).wrapping_add(s16(ch1)) as u16,
    );
    // pk_mad_u16 v16, v15, v2, v1: S0 * S1 + S2 per half, wrapping at 16 bits.
    let (l15, h15) = halves(v15);
    let v16 = pack(
        (u32::from(l15) * u32::from(cl1) + u32::from(xl)) as u16,
        (u32::from(h15) * u32::from(ch1) + u32::from(xh)) as u16,
    );
    [
        v3, v4, v5, v6, v7, v8, v9, v10, v11, v12, v13, v14, v15, v16,
    ]
    .into_iter()
    .fold(0u32, |fold, value| fold ^ value)
}

/// `vop3p-dot.s`, replaying the six dot products.
fn dot_expected(x: u32) -> u32 {
    let (xl, xh) = halves(x);
    let (cl, ch) = halves(C1);
    let v4 = (C2 as i32)
        .wrapping_add(s16(xl).wrapping_mul(s16(cl)))
        .wrapping_add(s16(xh).wrapping_mul(s16(ch)));
    let v4u = v4 as u32;
    let (l4, h4) = halves(v4u);
    let v5 = C1
        .wrapping_add(u32::from(xl) * u32::from(l4))
        .wrapping_add(u32::from(xh) * u32::from(h4));
    let bytes = |w: u32| w.to_le_bytes();
    let (b5, bx) = (bytes(v5), bytes(x));
    let v6 = (C2 as i32)
        + (0..4)
            .map(|i| s8(b5[i]).wrapping_mul(s8(bx[i])))
            .sum::<i32>();
    let (b6, bc1) = (bytes(v6 as u32), bytes(C1));
    let v7 = x.wrapping_add(
        (0..4)
            .map(|i| u32::from(b6[i]) * u32::from(bc1[i]))
            .sum::<u32>(),
    );
    let nibbles = |w: u32| (0..8).map(move |i| ((w >> (i * 4)) & 0xf) as u8);
    let v8 = (C2 as i32)
        + nibbles(v7)
            .zip(nibbles(x))
            .map(|(a, b)| s4(a).wrapping_mul(s4(b)))
            .sum::<i32>();
    let v9 = x.wrapping_add(
        nibbles(v8 as u32)
            .zip(nibbles(C1))
            .map(|(a, b)| u32::from(a) * u32::from(b))
            .sum::<u32>(),
    );
    [v4u, v5, v6 as u32, v7, v8 as u32, v9]
        .into_iter()
        .fold(0u32, |fold, value| fold ^ value)
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [Case; 2] {
    [
        Case {
            name: "vop3p-integer",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3p-integer.bin"),
            expected: |data: &[u32]| data.iter().map(|&x| integer_expected(x)).collect(),
        },
        Case {
            name: "vop3p-dot",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3p-dot.bin"),
            expected: |data: &[u32]| data.iter().map(|&x| dot_expected(x)).collect(),
        },
    ]
}

#[test]
fn the_vop3p_fixtures_match_the_hand_derived_output() {
    for case in cases() {
        let data = input();
        let expected = (case.expected)(&data);
        let actual = xenora_ref::execute(case.bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_vop3p_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    for case in cases() {
        let compiled = compile(Architecture::Gfx1030, case.bytes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        let data = input();
        let expected = (case.expected)(&data);
        let actual = gpu
            .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} Metal words", case.name, expected.len());
    }
}
