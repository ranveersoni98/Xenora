// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in scalar-buffer-load fixture.
//!
//! `fixtures/rdna2/scalar-memory.s` performs one `s_buffer_load_dword`, one
//! `s_buffer_load_dwordx2` and one `s_buffer_load_dwordx4`, then mixes all seven
//! loaded words with each lane's own input word. The expected value below
//! replays that mixing with exact integer arithmetic: the scalar loads read
//! input words 1; 2 and 3; and 4 through 7 under the synthetic descriptor
//! (base zero, missing words read as zero), and the lane result is
//! `xnor(s10, s8 + v1)` followed by the same add/xnor chain for s11..s15.
//!
//! `the_smem_fixture_matches_the_hand_derived_output` is the headless CPU case;
//! `the_smem_fixture_matches_on_native_metal` is the ignored Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: usize = 32;

fn input() -> Vec<u32> {
    (0..LANES)
        .map(|index| {
            let index = index as u32;
            index.wrapping_mul(0x9e37_79b9) ^ 0x5a5a_5a5a
        })
        .collect()
}

fn expected(data: &[u32]) -> Vec<u32> {
    let word = |index: usize| data.get(index).copied().unwrap_or(0);
    let s8 = word(1);
    let s10 = word(2);
    let s11 = word(3);
    let s12 = word(4);
    let s13 = word(5);
    let s14 = word(6);
    let s15 = word(7);
    data.iter()
        .map(|&lane| {
            let mut value = s8.wrapping_add(lane);
            value = !(s10 ^ value);
            value = s11.wrapping_add(value);
            value = !(s12 ^ value);
            value = s13.wrapping_add(value);
            value = !(s14 ^ value);
            value = s15.wrapping_add(value);
            value
        })
        .collect()
}

const FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/scalar-memory.bin");

#[test]
fn the_smem_fixture_matches_the_hand_derived_output() {
    let data = input();
    let expected = expected(&data);
    let actual = xenora_ref::execute(FIXTURE, &data)
        .unwrap_or_else(|error| panic!("scalar-memory: {error:?}"));
    assert_eq!(actual, expected, "scalar-memory");
    eprintln!("scalar-memory: {} words", expected.len());
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_smem_fixture_matches_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    let compiled = compile(Architecture::Gfx1030, FIXTURE)
        .unwrap_or_else(|error| panic!("scalar-memory: {error:?}"));
    let data = input();
    let expected = expected(&data);
    let actual = gpu
        .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
        .unwrap_or_else(|error| panic!("scalar-memory: {error:?}"));
    assert_eq!(actual, expected, "scalar-memory");
    eprintln!("scalar-memory: {} Metal words", expected.len());
}
