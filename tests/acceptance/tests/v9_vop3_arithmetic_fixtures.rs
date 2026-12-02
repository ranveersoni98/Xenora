// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in `vop3-int-ternary`, `vop3-integer`
//! and `vop3-mul32` fixtures.
//!
//! The expected words are hand-derived from the fixture listings and the
//! public RDNA 2 ISA definitions, never from the reference interpreter, the
//! compiler or the decoder. Every lane is independent: the fixtures chain the
//! three-input integer forms, the seventeen per-lane integer encoding
//! variants or the full-width multiplies, and xor-fold the intermediate
//! results in program order. The oracle replicates each chain bit-exactly,
//! including the mid-chain overwrite of the input register in `vop3-integer`.
//!
//! Guide semantics applied: 24-bit multiplies sign- or zero-truncate both
//! sources to 24 bits before forming the 48-bit product; shift amounts take
//! the low five bits; `bfe` reads a five-bit offset and width with the
//! zero-width case producing zero; `bfi` inserts under the mask as
//! `(mask & a) | (!mask & b)`; `alignbit`/`alignbyte` shift the 64-bit pair
//! `{src0, src1}` right by the bit or byte amount.
//!
//! `the_vop3_arithmetic_fixtures_match_the_hand_derived_output` is the
//! headless CPU case; `the_vop3_arithmetic_fixtures_match_on_native_metal` is
//! the ignored Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;

fn input() -> Vec<u32> {
    (0..LANES)
        .map(|lane| lane.wrapping_mul(0x9e37_79b9).wrapping_add(0x7f4a_7c15))
        .collect()
}

fn sh(amount: u32) -> u32 {
    amount & 31
}

fn bfe_u32(value: u32, offset: u32, width: u32) -> u32 {
    let offset = offset & 31;
    let width = width & 31;
    if width == 0 {
        return 0;
    }
    (value >> offset) & ((1u32 << width) - 1)
}

fn bfe_i32(value: u32, offset: u32, width: u32) -> u32 {
    let offset = offset & 31;
    let width = width & 31;
    if width == 0 {
        return 0;
    }
    // The guide extracts through an arithmetic shift of the signed source, so
    // when offset + width exceeds 32 the field's upper bits replicate the
    // source sign rather than zero-filling.
    let field = (((value as i32) >> offset) as u32) & ((1u32 << width) - 1);
    let sign = 1u32 << (width - 1);
    (field ^ sign).wrapping_sub(sign)
}

fn mul_i24(a: u32, b: u32) -> i64 {
    let x = ((a << 8) as i32) >> 8;
    let y = ((b << 8) as i32) >> 8;
    i64::from(x) * i64::from(y)
}

fn mul_u24(a: u32, b: u32) -> u64 {
    u64::from(a & 0x00ff_ffff) * u64::from(b & 0x00ff_ffff)
}

fn min3_i32(a: u32, b: u32, c: u32) -> u32 {
    (a as i32).min(b as i32).min(c as i32) as u32
}
fn max3_i32(a: u32, b: u32, c: u32) -> u32 {
    (a as i32).max(b as i32).max(c as i32) as u32
}
fn med3_i32(a: u32, b: u32, c: u32) -> u32 {
    let mut v = [a as i32, b as i32, c as i32];
    v.sort();
    v[1] as u32
}
fn min3_u32(a: u32, b: u32, c: u32) -> u32 {
    a.min(b).min(c)
}
fn max3_u32(a: u32, b: u32, c: u32) -> u32 {
    a.max(b).max(c)
}
fn med3_u32(a: u32, b: u32, c: u32) -> u32 {
    let mut v = [a, b, c];
    v.sort();
    v[1]
}

fn ternary_one(x: u32) -> u32 {
    let v2 = x.wrapping_add(x).wrapping_add(x);
    let v3 = x.wrapping_shl(sh(v2)) | x;
    let v4 = (v2 & v3) | x;
    let v5 = v4 | v3 | v2;
    let v6 = bfe_u32(x, x, v2);
    let v7 = bfe_i32(x, v2, x);
    let v8 = (x & v6) | (!x & v7);
    let v9 = x.wrapping_shl(sh(v7)).wrapping_add(v8);
    let v10 = v8.wrapping_add(v9).wrapping_shl(sh(x));
    let pair = ((u64::from(v10)) << 32) | u64::from(v9);
    let v11 = (pair >> sh(x)) as u32;
    let pair = ((u64::from(x)) << 32) | u64::from(v10);
    let byte_shift = (v2 & 31) * 8;
    let v12 = if byte_shift >= 64 {
        0
    } else {
        (pair >> byte_shift) as u32
    };
    let v14 = min3_i32(x, v2, v3);
    let v15 = min3_u32(x, v2, v3);
    let v16 = max3_i32(x, v2, v3);
    let v17 = max3_u32(x, v2, v3);
    let v18 = med3_i32(x, v2, v3);
    let v19 = med3_u32(x, v2, v3);
    let mut acc = v2 ^ v3;
    for v in [
        v4, v5, v6, v7, v8, v9, v10, v11, v12, v14, v15, v16, v17, v18, v19,
    ] {
        acc ^= v;
    }
    acc
}

fn integer_one(x: u32) -> u32 {
    let v2 = mul_i24(x, x) as u32;
    let v3 = (mul_i24(v2, x) >> 32) as u32;
    let v4 = mul_u24(v2, x) as u32;
    let v255 = (mul_u24(v4, x) >> 32) as u32;
    let v6 = (x as i32).min(v2 as i32) as u32;
    let v7 = (x as i32).max(v4 as i32) as u32;
    let v8 = v3.min(x);
    let v9 = v255.max(v2);
    let v10 = !(x ^ v255);
    let v11 = v6.wrapping_sub(v10);
    let v1 = v9.wrapping_sub(x);
    let v14 = v2 >> sh(v1);
    let v15 = ((v3 as i32) >> sh(v1)) as u32;
    let v16 = v4.wrapping_shl(sh(v1));
    let v17 = v6 & v10;
    let v18 = v7 | v11;
    let v19 = v8 ^ v9;
    let mut acc = v2 ^ v3;
    for v in [
        v4, v255, v6, v7, v8, v9, v10, v11, v1, v14, v15, v16, v17, v18, v19,
    ] {
        acc ^= v;
    }
    acc
}

fn mul32_one(x: u32) -> u32 {
    let m = 0x8100_0001u32;
    let lo = x.wrapping_mul(m);
    let hi_u = ((u64::from(x) * u64::from(m)) >> 32) as u32;
    let hi_i = (((x as i32) as i64 * (m as i32) as i64) >> 32) as u32;
    hi_i ^ (lo ^ hi_u)
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    one: fn(u32) -> u32,
}

fn cases() -> [Case; 3] {
    [
        Case {
            name: "vop3-int-ternary",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3-int-ternary.bin"),
            one: ternary_one,
        },
        Case {
            name: "vop3-integer",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3-integer.bin"),
            one: integer_one,
        },
        Case {
            name: "vop3-mul32",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3-mul32.bin"),
            one: mul32_one,
        },
    ]
}

#[test]
fn the_vop3_arithmetic_fixtures_match_the_hand_derived_output() {
    let data = input();
    for case in cases() {
        let expected: Vec<u32> = data.iter().map(|&x| (case.one)(x)).collect();
        let actual = xenora_ref::execute(case.bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_vop3_arithmetic_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    let data = input();
    for case in cases() {
        let compiled = compile(Architecture::Gfx1030, case.bytes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        let expected: Vec<u32> = data.iter().map(|&x| (case.one)(x)).collect();
        let actual = gpu
            .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} Metal words", case.name, expected.len());
    }
}
