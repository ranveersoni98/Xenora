// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in `vop3-compare` fixture covering the
//! twenty-eight implemented integer compare `_e64` encoding variants (eight
//! i32, eight u32, six i16, six u16).
//!
//! The expected words are hand-derived from the fixture listing and the public
//! RDNA 2 ISA definitions, never from the reference interpreter, the compiler
//! or the decoder: each compare writes the wave mask into `vcc_lo`, the mask
//! moves to a VGPR as a uniform value across lanes, and the wave folds
//! `acc = (acc << 1) ^ mask` in program order, so the accumulator is uniform
//! across the wave. The closing reversed compare `0x40000001 > input`
//! (unsigned) feeds `s_cbranch_vccz`: when at least one lane passed, the low
//! accumulator bit flips. 16-bit compares read the low halves of both
//! operands, so the constant participates as `1`.
//!
//! `the_vop3_compare_fixture_matches_the_hand_derived_output` is the headless
//! CPU case; `the_vop3_compare_fixture_matches_on_native_metal` is the ignored
//! Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;
const CONSTANT: u32 = 0x4000_0001;

#[derive(Clone, Copy)]
enum Width {
    W32,
    W16,
}

#[derive(Clone, Copy)]
enum Cmp {
    F,
    Lt,
    Eq,
    Le,
    Gt,
    Ne,
    Ge,
    T,
}

fn bit(cmp: Cmp, width: Width, signed: bool, input: u32, constant: u32) -> bool {
    let (a, b) = match width {
        Width::W32 => (input, constant),
        Width::W16 => (input & 0xffff, constant & 0xffff),
    };
    let (sa, ua) = if signed {
        (
            match width {
                Width::W32 => a as i32 as i64,
                Width::W16 => (a as u16) as i16 as i64,
            },
            u64::from(a),
        )
    } else {
        (0, u64::from(a))
    };
    let (sb, ub) = if signed {
        (
            match width {
                Width::W32 => b as i32 as i64,
                Width::W16 => (b as u16) as i16 as i64,
            },
            u64::from(b),
        )
    } else {
        (0, u64::from(b))
    };
    let (x, y) = if signed {
        (sa, sb)
    } else {
        (ua as i64, ub as i64)
    };
    match cmp {
        Cmp::F => false,
        Cmp::Lt => x < y,
        Cmp::Eq => x == y,
        Cmp::Le => x <= y,
        Cmp::Gt => x > y,
        Cmp::Ne => x != y,
        Cmp::Ge => x >= y,
        Cmp::T => true,
    }
}

fn mask(cmp: Cmp, width: Width, signed: bool, data: &[u32], constant: u32) -> u32 {
    let mut out = 0u32;
    for (lane, &input) in data.iter().enumerate() {
        if bit(cmp, width, signed, input, constant) {
            out |= 1 << lane;
        }
    }
    out
}

/// The lane inputs straddle the constant: lane 16 equals it, lower lanes fall
/// below, higher lanes rise above.
fn input() -> Vec<u32> {
    (0..LANES)
        .map(|lane| CONSTANT.wrapping_add((lane as i32 - 16) as u32))
        .collect()
}

fn expected(data: &[u32]) -> Vec<u32> {
    use Cmp::*;
    use Width::*;
    let steps: [(Cmp, Width, bool); 28] = [
        (F, W32, true),
        (Lt, W32, true),
        (Eq, W32, true),
        (Le, W32, true),
        (Gt, W32, true),
        (Ne, W32, true),
        (Ge, W32, true),
        (T, W32, true),
        (F, W32, false),
        (Lt, W32, false),
        (Eq, W32, false),
        (Le, W32, false),
        (Gt, W32, false),
        (Ne, W32, false),
        (Ge, W32, false),
        (T, W32, false),
        (Lt, W16, true),
        (Eq, W16, true),
        (Le, W16, true),
        (Gt, W16, true),
        (Ne, W16, true),
        (Ge, W16, true),
        (Lt, W16, false),
        (Eq, W16, false),
        (Le, W16, false),
        (Gt, W16, false),
        (Ne, W16, false),
        (Ge, W16, false),
    ];
    let mut acc = 0u32;
    for (cmp, width, signed) in steps {
        acc = acc.wrapping_shl(1) ^ mask(cmp, width, signed, data, CONSTANT);
    }
    // Closing reversed compare: unsigned CONSTANT > input per lane.
    let mut reversed = 0u32;
    for (lane, &input) in data.iter().enumerate() {
        if CONSTANT > input {
            reversed |= 1 << lane;
        }
    }
    if reversed != 0 {
        acc ^= 1;
    }
    vec![acc; LANES as usize]
}

const BYTES: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3-compare.bin");

#[test]
fn the_vop3_compare_fixture_matches_the_hand_derived_output() {
    let data = input();
    let expected = expected(&data);
    let actual = xenora_ref::execute(BYTES, &data).expect("reference execution");
    assert_eq!(actual, expected);
    eprintln!("vop3-compare: {} words", expected.len());
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_vop3_compare_fixture_matches_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    let compiled = compile(Architecture::Gfx1030, BYTES).expect("compile");
    let data = input();
    let expected = expected(&data);
    let actual = gpu
        .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
        .expect("Metal execution");
    assert_eq!(actual, expected);
    eprintln!("vop3-compare: {} Metal words", expected.len());
}
