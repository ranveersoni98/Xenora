// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in `vop3-carry` fixture covering the
//! explicit-mask carry forms (`v_cndmask_b32`, `v_add_co_ci_u32`,
//! `v_sub_co_ci_u32`, `v_subrev_co_ci_u32` in their `_e64` VOP3SDST encodings).
//!
//! The expected words are hand-derived from the fixture listing and the
//! public RDNA 2 ISA definitions, never from the reference interpreter, the
//! compiler or the decoder. Per lane with input x:
//!
//! - the compare sets the lane's VCC bit when x is zero;
//! - `cndmask` yields x in the zero lanes and `0xffffffff` otherwise;
//! - the carry-in add produces `1` (no carry) in the zero lanes and `x - 1`
//!   with carry set otherwise;
//! - the carry-in subtract produces `1` (no borrow) in the zero lanes and
//!   `0xfffffffe` with borrow set otherwise;
//! - the reversed carry-in subtract consumes the chain and leaves the final
//!   VCC bit clear exactly in the zero lanes;
//! - the output is the final uniform VCC mask: bits set exactly where the
//!   lane input is nonzero.
//!
//! `the_vop3_carry_fixture_matches_the_hand_derived_output` is the headless
//! CPU case; `the_vop3_carry_fixture_matches_on_native_metal` is the ignored
//! Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;

/// Lane inputs: multiples of three are zero, the rest nonzero.
fn input() -> Vec<u32> {
    (0..LANES)
        .map(|lane| {
            if lane % 3 == 0 {
                0
            } else {
                lane.wrapping_mul(0x9e37_79b9) | 1
            }
        })
        .collect()
}

fn expected(data: &[u32]) -> Vec<u32> {
    let mut mask = 0u32;
    for (lane, &x) in data.iter().enumerate() {
        // Replay the carry chain bit-exactly; only the final carry-out bit
        // is observable.
        let c0 = x == 0;
        let v2 = if c0 { x } else { 0xffff_ffff };
        let cin = u64::from(c0);
        let sum = u64::from(v2) + u64::from(x) + cin;
        let v2 = sum as u32;
        let cout_add = sum >> 32 != 0;
        // subtract: dst = s0 - s1 - cin, borrow when s0 < s1 + cin.
        let total = u64::from(x) + u64::from(cout_add);
        let v3 = v2.wrapping_sub(x).wrapping_sub(cout_add as u32);
        let cout_sub = u64::from(v2) < total;
        // reversed: dst = src1 - src0 - cin with src0 = v3, src1 = v2.
        let total = u64::from(v3) + u64::from(cout_sub);
        let _dst = v2.wrapping_sub(v3).wrapping_sub(cout_sub as u32);
        let cout_final = u64::from(v2) < total;
        if cout_final {
            mask |= 1 << lane;
        }
    }
    vec![mask; LANES as usize]
}

const BYTES: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3-carry.bin");

#[test]
fn the_vop3_carry_fixture_matches_the_hand_derived_output() {
    let data = input();
    let expected = expected(&data);
    let actual = xenora_ref::execute(BYTES, &data).expect("reference execution");
    assert_eq!(actual, expected);
    eprintln!("vop3-carry: {} words", expected.len());
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_vop3_carry_fixture_matches_on_native_metal() {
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
    eprintln!("vop3-carry: {} Metal words", expected.len());
}
