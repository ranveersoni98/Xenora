// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in Wave32 VOPC fixtures.
//!
//! Five fixtures together exercise every implemented VOPC form: the twelve
//! 32-bit integer compares, the F/T integer constants, the twelve 16-bit
//! compares, the sixteen 64-bit compares and the sixteen binary32 compares.
//!
//! The expected words below are derived from the fixture assembly listings
//! and the compare definitions of the public RDNA 2 ISA documentation
//! (VCC_LO[n] = EXEC_LO[n] & test, the mask read back whole through a vector
//! move, F writing zero and T writing exactly the lanes present). They do not
//! come from the reference interpreter, the compiler or the decoder.
//!
//! `the_vopc_fixtures_match_the_hand_derived_output` is the headless CPU case;
//! `the_vopc_fixtures_match_on_native_metal` is the ignored Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;

/// Boundary values for the integer relations each fixture exercises: zero,
/// one, either side of the signed extremes, small negatives and the compare
/// constant `0x0f0f0f0f` itself, varied slightly across lane groups.
const BOUNDARY: [u32; 10] = [
    0,
    1,
    0x7fff_fffe,
    0x7fff_ffff,
    0x8000_0000,
    0x8000_0001,
    0xffff_fff0,
    0xffff_fffe,
    u32::MAX,
    0x0f0f_0f0f,
];

fn input() -> Vec<u32> {
    (0..LANES)
        .map(|lane| BOUNDARY[lane as usize % 10] ^ (lane / 10))
        .collect()
}

/// Bit n of the returned mask is set when lane n of the wave passes `test`.
/// Every lane participates because the fixtures never mask EXEC here.
fn wave_mask(wave: &[u32], exec: u32, test: impl Fn(u32) -> bool) -> u32 {
    wave.iter()
        .enumerate()
        .filter(|&(lane, &x)| exec >> lane & 1 == 1 && test(x))
        .fold(0, |mask, (lane, _)| mask | 1 << lane)
}

/// `vector-compare.s`: ten compares fold into the accumulator as
/// `v2 = (v2 << 1) ^ mask` in listing order, then the partial-EXEC move
/// merges the even-lane mask into the seeded odd-lane constant, and the
/// runtime branch xors `0x0f0f0f0f` when any lane exceeds it unsigned.
fn compare_expected(data: &[u32]) -> Vec<u32> {
    let mut output = Vec::new();
    for wave in data.chunks(32) {
        let full = u32::MAX;
        let rows: [&dyn Fn(u32) -> bool; 10] = [
            // lt_i32 x, -1 then lt_u32 x, 0xffffffff.
            &|x| (x as i32) < -1,
            &|x| x != u32::MAX,
            // eq_i32 0, x then eq_u32 0x80000000, x.
            &|x| x == 0,
            &|x| x == 0x8000_0000,
            // le_i32/le_u32 0x7fffffff, x: the signed relation only holds at
            // the exact maximum, the unsigned one at or above it.
            &|x| x == 0x7fff_ffff,
            &|x| x >= 0x7fff_ffff,
            // gt_i32 -16, x then gt_u32 64, x.
            &|x| (x as i32) < -16,
            &|x| x < 64,
            // ne_i32 x, x is never true, so ne_u32 reads the zero mask.
            &|x| x != 0,
            // ge_i32 0x80000001, x holds exactly at the two smallest ints.
            &|x| x == 0x8000_0000 || x == 0x8000_0001,
        ];
        let folded = rows
            .iter()
            .fold(0u32, |acc, test| (acc << 1) ^ wave_mask(wave, full, test));
        let partial = wave_mask(wave, 0x5555_5555, |x| x >= 0x0f0f_0f0f);
        let runtime = wave_mask(wave, full, |x| x > 0x0f0f_0f0f);
        for lane in 0..wave.len() {
            let seeded = if lane % 2 == 0 { partial } else { 0xa5a5_a5a5 };
            let mut value = folded ^ seeded;
            if runtime != 0 {
                value ^= 0x0f0f_0f0f;
            }
            output.push(value);
        }
    }
    output
}

/// `vector-compare-ft.s`: the F compare clears the stale mask, the first T
/// fold contributes the present lanes, the partial-EXEC T fold contributes
/// the present lanes masked by `0x0f0f0f0f`, the F fold contributes zero,
/// and the never-taken branch leaves the per-lane input xor in place.
fn compare_ft_expected(data: &[u32]) -> Vec<u32> {
    let mut output = Vec::new();
    for wave in data.chunks(32) {
        let present = wave_mask(wave, u32::MAX, |_| true);
        let folded = ((present << 1) ^ (present & 0x0f0f_0f0f)) << 1;
        output.extend(wave.iter().map(|&x| folded ^ x));
    }
    output
}

/// `vector-compare-16.s`: only the last compare of the chain survives in
/// VCC, `ge_u16` against 7 on the low halfword; the whole mask is then read
/// back into every lane.
fn compare16_expected(data: &[u32]) -> Vec<u32> {
    let mut output = Vec::new();
    for wave in data.chunks(32) {
        let mask = wave_mask(wave, u32::MAX, |x| x as u16 >= 7);
        output.extend(wave.iter().map(|_| mask));
    }
    output
}

/// `vector-compare-64.s`: the chain ends in `t_u64`, which writes exactly
/// the lanes present in the wave; the whole mask is read into every lane.
fn compare64_expected(data: &[u32]) -> Vec<u32> {
    let mut output = Vec::new();
    for wave in data.chunks(32) {
        let mask = wave_mask(wave, u32::MAX, |_| true);
        output.extend(wave.iter().map(|_| mask));
    }
    output
}

/// `vector-compare-f32.s`: the chain ends in `neq_f32` of negative zero
/// against a quiet NaN, which is unordered and therefore true in every
/// present lane; the whole mask is read into every lane.
fn compare_f32_expected(data: &[u32]) -> Vec<u32> {
    let mut output = Vec::new();
    for wave in data.chunks(32) {
        let mask = wave_mask(wave, u32::MAX, |_| true);
        output.extend(wave.iter().map(|_| mask));
    }
    output
}

struct Case {
    name: &'static str,
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [(Case, &'static [u8]); 5] {
    [
        (
            Case {
                name: "vector-compare",
                expected: compare_expected,
            },
            include_bytes!("../../../fixtures/rdna2/vector-compare.bin"),
        ),
        (
            Case {
                name: "vector-compare-ft",
                expected: compare_ft_expected,
            },
            include_bytes!("../../../fixtures/rdna2/vector-compare-ft.bin"),
        ),
        (
            Case {
                name: "vector-compare-16",
                expected: compare16_expected,
            },
            include_bytes!("../../../fixtures/rdna2/vector-compare-16.bin"),
        ),
        (
            Case {
                name: "vector-compare-64",
                expected: compare64_expected,
            },
            include_bytes!("../../../fixtures/rdna2/vector-compare-64.bin"),
        ),
        (
            Case {
                name: "vector-compare-f32",
                expected: compare_f32_expected,
            },
            include_bytes!("../../../fixtures/rdna2/vector-compare-f32.bin"),
        ),
    ]
}

#[test]
fn the_vopc_fixtures_match_the_hand_derived_output() {
    for (case, bytes) in cases() {
        let data = input();
        let expected = (case.expected)(&data);
        let actual = xenora_ref::execute(bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_vopc_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    for (case, bytes) in cases() {
        let compiled = compile(Architecture::Gfx1030, bytes)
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
