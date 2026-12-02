// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the MUBUF multi-word and atomic checked-in fixtures.
//!
//! Each case executes one fixture from `fixtures/rdna2/` over a deterministic
//! input image. The expected output words are derived by hand from the fixture
//! assembly and the synthetic buffer ABI in `docs/shaders/buffer-memory.md`:
//! lane `l` reads or writes the words named by the fixture, missing words read
//! as zero, the shared output image starts zeroed, and a compare-and-swap only
//! writes when the old word equals the compare operand.
//!
//! `the_mubuf_fixtures_match_the_hand_derived_output` runs the production
//! reference interpreter and needs no GPU. The ignored
//! `the_mubuf_fixtures_match_on_native_metal` compiles each fixture and runs
//! its MSL on a native Metal device (`MTL_DEBUG_LAYER=1
//! MTL_SHADER_VALIDATION=1`, one workload at a time).

use xenora_shader::{Architecture, ENTRY_POINT, compile};

fn input(len: usize) -> Vec<u32> {
    (0..len)
        .map(|index| {
            let index = index as u32;
            index.wrapping_mul(0x9e37_79b9) ^ 0x5a5a_5a5a
        })
        .collect()
}

/// `buffer_load_dwordx2`: word `2*lane` and `2*lane+1` are summed and stored at
/// word `lane`; the output starts zeroed.
fn load_x2_expected(data: &[u32]) -> Vec<u32> {
    let mut out = vec![0u32; data.len()];
    for (lane, slot) in out.iter_mut().take(32).enumerate() {
        *slot = data
            .get(2 * lane)
            .copied()
            .unwrap_or(0)
            .wrapping_add(data.get(2 * lane + 1).copied().unwrap_or(0));
    }
    out
}

/// `buffer_load_dwordx4`: the four words at `4*lane` are summed and stored at
/// word `lane`.
fn load_x4_expected(data: &[u32]) -> Vec<u32> {
    let mut out = vec![0u32; data.len()];
    for (lane, slot) in out.iter_mut().take(32).enumerate() {
        *slot = (0..4).fold(0u32, |sum, component| {
            sum.wrapping_add(data.get(4 * lane + component).copied().unwrap_or(0))
        });
    }
    out
}

/// `buffer_store_dwordx2`: words `2*lane`, `2*lane+1` receive `lane`, `lane+1`.
fn store_x2_expected(data: &[u32]) -> Vec<u32> {
    let mut out = vec![0u32; data.len()];
    for lane in 0..32usize {
        if let Some(word) = out.get_mut(2 * lane) {
            *word = lane as u32;
        }
        if let Some(word) = out.get_mut(2 * lane + 1) {
            *word = lane as u32 + 1;
        }
    }
    out
}

/// `buffer_store_dwordx4`: words `4*lane + k` receive `lane + k`.
fn store_x4_expected(data: &[u32]) -> Vec<u32> {
    let mut out = vec![0u32; data.len()];
    for lane in 0..32usize {
        for component in 0..4usize {
            if let Some(word) = out.get_mut(4 * lane + component) {
                *word = lane as u32 + component as u32;
            }
        }
    }
    out
}

/// `mubuf-atomic.s`: per lane, `4*lane + 1` becomes `0 + 1`, the compare-and-
/// swap at `4*lane + 2` compares against zero and stores `lane + 1`, and the
/// returned old word (zero) is stored at `4*lane`. Lanes far enough out that a
/// word is missing drop the component.
fn atomic_expected(data: &[u32]) -> Vec<u32> {
    let mut out = vec![0u32; data.len()];
    for lane in 0..32usize {
        let base = 4 * lane;
        if let Some(word) = out.get_mut(base) {
            *word = 0;
        }
        if let Some(word) = out.get_mut(base + 1) {
            *word = 1;
        }
        if let Some(word) = out.get_mut(base + 2) {
            *word = lane as u32 + 1;
        }
    }
    out
}

struct Case {
    name: &'static str,
    len: usize,
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [(Case, &'static [u8]); 5] {
    [
        (
            Case {
                name: "mubuf-load-x2",
                len: 64,
                expected: load_x2_expected,
            },
            include_bytes!("../../../fixtures/rdna2/mubuf-load-x2.bin"),
        ),
        (
            Case {
                name: "mubuf-load-x4",
                len: 128,
                expected: load_x4_expected,
            },
            include_bytes!("../../../fixtures/rdna2/mubuf-load-x4.bin"),
        ),
        (
            Case {
                name: "mubuf-store-x2",
                len: 64,
                expected: store_x2_expected,
            },
            include_bytes!("../../../fixtures/rdna2/mubuf-store-x2.bin"),
        ),
        (
            Case {
                name: "mubuf-store-x4",
                len: 128,
                expected: store_x4_expected,
            },
            include_bytes!("../../../fixtures/rdna2/mubuf-store-x4.bin"),
        ),
        (
            Case {
                name: "mubuf-atomic",
                len: 128,
                expected: atomic_expected,
            },
            include_bytes!("../../../fixtures/rdna2/mubuf-atomic.bin"),
        ),
    ]
}

#[test]
fn the_mubuf_fixtures_match_the_hand_derived_output() {
    for (case, bytes) in cases() {
        let data = input(case.len);
        let expected = (case.expected)(&data);
        let actual = xenora_ref::execute(bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_mubuf_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    for (case, bytes) in cases() {
        let compiled = compile(Architecture::Gfx1030, bytes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        let data = input(case.len);
        let expected = (case.expected)(&data);
        // The shared output image starts zeroed under the synthetic buffer ABI;
        // `run_words` fills it with a diagnostic poison pattern, so the zeroed
        // entry point is the matching Metal contract here.
        let actual = gpu
            .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} Metal words", case.name, expected.len());
    }
}
