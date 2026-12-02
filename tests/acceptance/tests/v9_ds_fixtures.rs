// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in data-share (DS/LDS) fixtures.
//!
//! The inputs are chosen so every lane touches a distinct LDS word, which keeps
//! the expected values independent of write ordering. The expected words are
//! derived from the fixture assembly and the guide's LDS semantics: the
//! synthetic data share starts zeroed, `ds_write_b32` stores one dword at the
//! lane byte address, `ds_write2_b32` stores at the two scale-one offsets,
//! `ds_add_u32`/`ds_add_rtn_u32` wrap-add, and the reads observe the state after
//! the barrier.
//!
//! `the_ds_fixtures_match_the_hand_derived_output` is the headless CPU case;
//! `the_ds_fixtures_match_on_native_metal` is the ignored Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    data: fn() -> Vec<u32>,
    expected: fn() -> Vec<u32>,
}

/// `data-share.s`: address `4*lane` stores `4*lane + 1`; the read address is
/// `4*lane ^ 4 = 4*(lane^1)`, so a lane reads its neighbour's value.
fn data_share_data() -> Vec<u32> {
    (0..LANES).map(|lane| lane * 4).collect()
}

fn data_share_expected() -> Vec<u32> {
    (0..LANES).map(|lane| (lane ^ 1) * 4 + 1).collect()
}

/// `data-share-atomic.s`: 32 non-returning adds and 32 returning adds of one to
/// the zeroed word at address 0, then one read: the word is 64 for every lane.
fn atomic_data() -> Vec<u32> {
    vec![0; LANES as usize]
}

fn atomic_expected() -> Vec<u32> {
    vec![64; LANES as usize]
}

/// `data-share-pair.s`: address `8*lane` stores `8*lane + 1` and `+2` at the
/// two dwords; the pair read returns both and the sum is `16*lane + 3`.
fn pair_data() -> Vec<u32> {
    (0..LANES).map(|lane| lane * 8).collect()
}

fn pair_expected() -> Vec<u32> {
    (0..LANES).map(|lane| lane * 16 + 3).collect()
}

fn cases() -> [Case; 3] {
    [
        Case {
            name: "data-share",
            bytes: include_bytes!("../../../fixtures/rdna2/data-share.bin"),
            data: data_share_data,
            expected: data_share_expected,
        },
        Case {
            name: "data-share-atomic",
            bytes: include_bytes!("../../../fixtures/rdna2/data-share-atomic.bin"),
            data: atomic_data,
            expected: atomic_expected,
        },
        Case {
            name: "data-share-pair",
            bytes: include_bytes!("../../../fixtures/rdna2/data-share-pair.bin"),
            data: pair_data,
            expected: pair_expected,
        },
    ]
}

#[test]
fn the_ds_fixtures_match_the_hand_derived_output() {
    for case in cases() {
        let data = (case.data)();
        let expected = (case.expected)();
        let actual = xenora_ref::execute(case.bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_ds_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    for case in cases() {
        let compiled = compile(Architecture::Gfx1030, case.bytes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        let data = (case.data)();
        let expected = (case.expected)();
        let actual = gpu
            .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} Metal words", case.name, expected.len());
    }
}
