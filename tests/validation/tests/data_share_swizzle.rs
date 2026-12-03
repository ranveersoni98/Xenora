// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;

use xenora_shader::{
    Architecture, CompileError, CompileOptions, ComputeOutputMemory, ENTRY_POINT, compile,
    compile_with,
};

const BITMASK: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-swizzle-bitmask.bin");
const QUAD: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-swizzle-quad.bin");
const FFT: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-swizzle-fft.bin");
const ROTATE: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-swizzle-rotate.bin");
const PARTIAL: u32 = 0x5555_5555;
const PREVIOUS: u32 = 0x9753_1031;
const SIZES: [usize; 12] = [1, 2, 17, 31, 32, 33, 63, 64, 65, 123, 2048, 4096];

// Source lanes derived from the worked examples in AMD guide section 12.13.1.
const REVERSE_FIVE: [usize; 32] = [
    0, 16, 8, 24, 4, 20, 12, 28, 2, 18, 10, 26, 6, 22, 14, 30, 1, 17, 9, 25, 5, 21, 13, 29, 3, 19,
    11, 27, 7, 23, 15, 31,
];
const FFT_HIGH_BIT: [usize; 32] = [
    0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15, 16, 24, 20, 28, 18, 26, 22, 30, 17, 25,
    21, 29, 19, 27, 23, 31,
];

#[derive(Clone, Copy)]
struct Mapping {
    pattern: u16,
    sources: [usize; 32],
}

struct Fixture {
    code: Vec<u8>,
    mask: u32,
    mapping: Mapping,
    followup: Option<Mapping>,
    alias_source: bool,
}

fn word_at(code: &[u8], predicate: impl Fn(u32) -> bool) -> usize {
    code.as_chunks::<4>()
        .0
        .iter()
        .position(|word| predicate(u32::from_le_bytes(*word)))
        .unwrap()
        * 4
}

fn swizzle_at(code: &[u8]) -> usize {
    word_at(code, |word| word >> 26 == 0x36 && (word >> 18) & 255 == 53)
}

fn fixture(
    source: &[u8],
    mask: u32,
    mapping: Mapping,
    followup: Option<Mapping>,
    alias_source: bool,
) -> Fixture {
    let mut code = source.to_vec();
    let swizzle = swizzle_at(source);
    let exec = word_at(source, |word| word == 0xbefe_03ff);
    assert_eq!(source[exec + 4..exec + 8], PARTIAL.to_le_bytes());
    code[exec + 4..exec + 8].copy_from_slice(&mask.to_le_bytes());
    code[swizzle..swizzle + 2].copy_from_slice(&mapping.pattern.to_le_bytes());
    if alias_source {
        assert!(followup.is_none());
        code[swizzle + 7] = 5;
        let store_vdata = swizzle + 16 + 5;
        assert_eq!(code[store_vdata], 8);
        code[store_vdata] = 5;
    }
    if let Some(next) = followup {
        // After the first wait, gather from v8 and overwrite it at the next wait.
        let words = [
            0xd8d4_0000 | u32::from(next.pattern),
            0x0800_0008,
            0xbf8c_c07f,
        ];
        code.splice(
            swizzle + 12..swizzle + 12,
            words.into_iter().flat_map(u32::to_le_bytes),
        );
    }
    Fixture {
        code,
        mask,
        mapping,
        followup,
        alias_source,
    }
}

fn fixtures() -> [Fixture; 13] {
    let identity = std::array::from_fn(|lane| lane);
    let left = Mapping {
        pattern: 0xc020,
        sources: std::array::from_fn(|lane| (lane + 1) % 32),
    };
    let right = Mapping {
        pattern: 0xc420,
        sources: std::array::from_fn(|lane| (lane + 31) % 32),
    };
    let reverse_quad = Mapping {
        pattern: 0x801b,
        sources: std::array::from_fn(|lane| lane ^ 3),
    };
    let swap = Mapping {
        pattern: 0x041f,
        sources: std::array::from_fn(|lane| lane ^ 1),
    };
    let fft_high = Mapping {
        pattern: 0xe010,
        sources: FFT_HIGH_BIT,
    };
    [
        fixture(BITMASK, u32::MAX, swap, None, false),
        fixture(BITMASK, PARTIAL, swap, None, false),
        fixture(
            BITMASK,
            u32::MAX,
            Mapping {
                pattern: 0x043f,
                sources: std::array::from_fn(|lane| lane / 2 * 2),
            },
            None,
            false,
        ),
        fixture(QUAD, 0, reverse_quad, None, false),
        fixture(QUAD, u32::MAX, reverse_quad, None, false),
        fixture(
            QUAD,
            0x8000_0001,
            Mapping {
                pattern: 0xb01b,
                ..reverse_quad
            },
            None,
            true,
        ),
        fixture(ROTATE, u32::MAX, left, None, false),
        fixture(ROTATE, 0xaaaa_aaaa, right, None, false),
        fixture(
            ROTATE,
            u32::MAX,
            Mapping {
                pattern: 0xd020,
                ..left
            },
            None,
            false,
        ),
        fixture(FFT, PARTIAL, fft_high, None, false),
        fixture(
            FFT,
            u32::MAX,
            Mapping {
                pattern: 0xe000,
                sources: REVERSE_FIVE,
            },
            Some(left),
            false,
        ),
        fixture(
            FFT,
            u32::MAX,
            Mapping {
                pattern: 0xffff,
                sources: identity,
            },
            None,
            false,
        ),
        fixture(
            FFT,
            0x5a5a_a5a5,
            Mapping {
                pattern: 0xfff0,
                ..fft_high
            },
            Some(reverse_quad),
            false,
        ),
    ]
}

fn golden(fixture: &Fixture, size: usize, seed: u32) -> (Vec<u32>, Vec<u32>) {
    let input: Vec<_> = (0..size)
        .map(|index| (index as u32).wrapping_mul(0x9e37_79b9) ^ seed)
        .collect();
    let mut expected = Vec::with_capacity(size);
    for wave in input.chunks(32) {
        let active = |lane: usize| fixture.mask & (1u32 << lane) != 0;
        let gather = |values: &[u32], source: usize| {
            if active(source) {
                values.get(source).copied().unwrap_or(0)
            } else {
                0
            }
        };
        let first: Vec<_> = wave
            .iter()
            .enumerate()
            .map(|(lane, &payload)| {
                if active(lane) {
                    gather(wave, fixture.mapping.sources[lane])
                } else if fixture.alias_source {
                    payload
                } else {
                    PREVIOUS
                }
            })
            .collect();
        if let Some(next) = fixture.followup {
            expected.extend(first.iter().enumerate().map(|(lane, &previous)| {
                if active(lane) {
                    gather(&first, next.sources[lane])
                } else {
                    previous
                }
            }));
        } else {
            expected.extend(first);
        }
    }
    (input, expected)
}

fn compiled(fixture: &Fixture) -> xenora_shader::CompiledShader {
    let optimize = fixture.followup.is_some();
    let options = CompileOptions {
        fold_constants: optimize,
        eliminate_common_subexpressions: optimize,
    };
    let shader = compile_with(Architecture::Gfx1030, &fixture.code, options).unwrap();
    assert_eq!(shader.compute_output, Some(ComputeOutputMemory::LaneLocal));
    assert!(!shader.msl.contains("threadgroup atomic_uint xenora_lds"));
    shader
}

#[test]
fn swizzle_modes_match_both_cpu_references() {
    for fixture in fixtures() {
        compiled(&fixture);
        for size in SIZES {
            for seed in [0x3451_be90, 0x8000_ffff] {
                let (input, expected) = golden(&fixture, size, seed);
                assert_eq!(
                    xenora_ref::execute(&fixture.code, &input).unwrap(),
                    expected
                );
                assert_eq!(
                    independent_ref::execute(&fixture.code, &input).unwrap(),
                    expected
                );
            }
        }
    }
}

fn rejects_at(code: &[u8], expected_offset: usize) {
    match compile(Architecture::Gfx1030, code).unwrap_err() {
        CompileError::Verify { offset, .. } => assert_eq!(offset, expected_offset),
        CompileError::Decode(error) => assert_eq!(error.offset, expected_offset),
        error => panic!("Unexpected compiler error: {error}"),
    }
    assert_eq!(
        xenora_ref::execute(code, &[0; 32]).unwrap_err().offset,
        expected_offset
    );
    let independent = independent_ref::execute(code, &[0; 32]).unwrap_err();
    assert!(
        independent.starts_with(&format!("{expected_offset:#x}:")),
        "{independent}"
    );
}

#[test]
fn swizzle_rejects_unproven_rotate_masks_and_invalid_operands() {
    let at = swizzle_at(ROTATE);
    let mut masked_rotate = ROTATE.to_vec();
    masked_rotate[at..at + 2].copy_from_slice(&0xc021_u16.to_le_bytes());
    rejects_at(&masked_rotate, at);

    for (byte, bits) in [(2, 1), (2, 2), (5, 1), (6, 1)] {
        let mut mutated = ROTATE.to_vec();
        mutated[at + byte] |= bits;
        rejects_at(&mutated, at);
    }
    let mut writes_index = ROTATE.to_vec();
    writes_index[at + 7] = 0;
    rejects_at(&writes_index, at);

    let mut missing_wait = ROTATE.to_vec();
    assert_eq!(missing_wait[at + 8..at + 12], 0xbf8c_c07f_u32.to_le_bytes());
    missing_wait.drain(at + 8..at + 12);
    rejects_at(&missing_wait, at + 12);
}

#[test]
#[ignore = "requires native Metal with API and shader validation"]
fn swizzle_modes_match_translated_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let metal = xenora_metal::NativeCompute::new().unwrap();
    let mut launches = 0;
    let mut words = 0;
    for fixture in fixtures() {
        let shader = compiled(&fixture);
        for width in [32, 64, 96] {
            for size in SIZES.into_iter().filter(|size| size.div_ceil(width) <= 64) {
                for seed in [0x3451_be90, 0x8000_ffff] {
                    let (input, expected) = golden(&fixture, size, seed);
                    let actual = metal
                        .run_words_with_group_width(&shader.msl, ENTRY_POINT, &input, width)
                        .unwrap();
                    assert_eq!(
                        actual.output, expected,
                        "pattern {:#06x}, mask {:#010x}, size {size}, width {width}",
                        fixture.mapping.pattern, fixture.mask
                    );
                    launches += 1;
                    words += size;
                }
            }
        }
    }
    eprintln!("{launches} translated Wave32 swizzle launches, {words} words compared");
}
