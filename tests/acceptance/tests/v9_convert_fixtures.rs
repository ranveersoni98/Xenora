// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in VOP1 conversion fixtures.
//!
//! `vop1-int-conversions.s` covers the truncating signed and unsigned
//! conversions (saturation and the guide's NaN-to-zero rule) and the signed
//! 4-bit offset table; `vector-convert.s` covers the integer-to-binary32
//! conversions, including the per-byte forms, the byte-3 partial-EXEC case and
//! the `2^24 + 1 -> 2^24` round-to-nearest-even literal.
//!
//! The expected words below replay those documented rules (`docs/shaders/`
//! conversion notes, AMD RDNA 2 ISA guide section 12.8, printed pages
//! 138-139): truncation toward zero, saturation at the destination bounds, NaN
//! converts to zero, nibble `n` offsets by `n/16`, and integer-to-float uses
//! round-to-nearest-even. They do not come from the reference interpreter, the
//! compiler or the decoder.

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

/// `v_cvt_u32_f32`: truncate toward zero, saturate, NaN becomes zero.
fn cvt_u32_f32(value: f32) -> u32 {
    if value.is_nan() {
        return 0;
    }
    let truncated = value.trunc();
    if truncated <= 0.0 {
        0
    } else if truncated >= 4_294_967_296.0 {
        0xffff_ffff
    } else {
        truncated as u32
    }
}

/// `v_cvt_i32_f32`: truncate toward zero, saturate at both bounds, NaN zero.
fn cvt_i32_f32(value: f32) -> u32 {
    if value.is_nan() {
        return 0;
    }
    let truncated = value.trunc();
    if truncated >= 2_147_483_648.0 {
        0x7fff_ffff
    } else if truncated <= -2_147_483_648.0 {
        0x8000_0000
    } else {
        truncated as i32 as u32
    }
}

fn f32_bits(value: f32) -> u32 {
    value.to_bits()
}

/// `vop1-int-conversions.s`: the lane conversions XOR the constant fold
/// `cvt_i32(-2^31) ^ cvt_u32(2^32) ^ cvt_i32(NaN) ^ (-1/16) ^ (-1/2)`.
fn int_conversion_expected(data: &[u32]) -> Vec<u32> {
    let constant = cvt_i32_f32(-2_147_483_648.0)
        ^ cvt_u32_f32(4_294_967_296.0)
        ^ cvt_i32_f32(f32::from_bits(0x7fc0_0000))
        ^ f32_bits(-1.0 / 16.0)
        ^ f32_bits(-0.5);
    data.iter()
        .map(|&word| {
            let value = f32::from_bits(word);
            cvt_u32_f32(value) ^ cvt_i32_f32(value) ^ constant
        })
        .collect()
}

/// `vector-convert.s`: signed and unsigned integer-to-float, the four byte
/// conversions (byte 3 only in even lanes, where it replaces the byte-2
/// result) and the `2^24 + 1` and `-16` literals, all XOR-folded.
fn vector_conversion_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .enumerate()
        .map(|(lane, &word)| {
            let bytes = word.to_le_bytes();
            let mut fold = f32_bits(word as i32 as f32) ^ f32_bits(word as u32 as f32);
            fold ^= f32_bits(f32::from(bytes[0])) ^ f32_bits(f32::from(bytes[1]));
            // Even lanes ran under EXEC 0x55555555: byte 3 replaced byte 2.
            let third = if lane % 2 == 0 {
                f32_bits(f32::from(bytes[3]))
            } else {
                f32_bits(f32::from(bytes[2]))
            };
            fold ^ third ^ f32_bits(0x0100_0001u32 as f32) ^ f32_bits(-16f32)
        })
        .collect()
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [Case; 2] {
    [
        Case {
            name: "vop1-int-conversions",
            bytes: include_bytes!("../../../fixtures/rdna2/vop1-int-conversions.bin"),
            expected: int_conversion_expected,
        },
        Case {
            name: "vector-convert",
            bytes: include_bytes!("../../../fixtures/rdna2/vector-convert.bin"),
            expected: vector_conversion_expected,
        },
    ]
}

#[test]
fn the_conversion_fixtures_match_the_hand_derived_output() {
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
fn the_conversion_fixtures_match_on_native_metal() {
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
