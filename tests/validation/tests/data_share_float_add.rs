// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;

use xenora_shader::{
    Architecture, CompileError, CompileOptions, CompiledShader, ENTRY_POINT, compile, compile_with,
};

const COPY: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-add-f32-copy.bin");
const ALIAS: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-add-rtn-f32-alias.bin");
const REDUCTION: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-add-f32-reduction.bin");
const SIZES: [usize; 7] = [1, 32, 33, 65, 123, 1024, 4096];
type Case = (u32, &'static [(u32, u32)]);

// Each pair gives the original and expected updated word for the fixed addend.
const CASES: &[Case] = &[
    (
        0x0000_0000,
        &[
            (0x8000_0000, 0x0000_0000),
            (0x0000_0001, 0x0000_0001),
            (0x8000_0001, 0x8000_0001),
            (0x7f80_0000, 0x7f80_0000),
            (0xff80_0137, 0xffc0_0137),
        ],
    ),
    (0x8000_0000, &[(0x8000_0000, 0x8000_0000), (0, 0), (1, 1)]),
    (
        0x0000_0001,
        &[
            (1, 2),
            (0x8000_0001, 0),
            (0x007f_ffff, 0x0080_0000),
            (0x0080_0000, 0x0080_0001),
            (0x8080_0000, 0x807f_ffff),
        ],
    ),
    (
        0x807f_ffff,
        &[
            (0x0080_0000, 1),
            (0x007f_ffff, 0),
            (0x8000_0001, 0x8080_0000),
        ],
    ),
    (
        0x3380_0000,
        &[
            (0x3f80_0000, 0x3f80_0000),
            (0x3f80_0001, 0x3f80_0002),
            (0x3f7f_ffff, 0x3f80_0000),
            (0xbf80_0000, 0xbf7f_ffff),
        ],
    ),
    (
        0xb380_0000,
        &[
            (0xbf80_0000, 0xbf80_0000),
            (0xbf80_0001, 0xbf80_0002),
            (0x3f80_0000, 0x3f7f_ffff),
            (0xbf7f_ffff, 0xbf80_0000),
        ],
    ),
    (
        0x7f7f_ffff,
        &[
            (0x7f7f_ffff, 0x7f80_0000),
            (0xff7f_ffff, 0),
            (0xff80_0000, 0xff80_0000),
        ],
    ),
    (
        0xff7f_ffff,
        &[
            (0xff7f_ffff, 0xff80_0000),
            (0x7f7f_ffff, 0),
            (0x7f80_0000, 0x7f80_0000),
        ],
    ),
    (
        0x7f80_0000,
        &[
            (0xff80_0000, 0xffc0_0000),
            (0x7f80_0000, 0x7f80_0000),
            (0xff80_0040, 0xffc0_0040),
            (0, 0x7f80_0000),
        ],
    ),
    (
        0xff80_0000,
        &[
            (0x7f80_0000, 0xffc0_0000),
            (0xff80_0000, 0xff80_0000),
            (1, 0xff80_0000),
        ],
    ),
    (
        0xff80_0099,
        &[
            (0x3f80_0000, 0xffc0_0099),
            (0x7f80_0001, 0x7fc0_0001),
            (0x7fc0_0042, 0x7fc0_0042),
            (0xff80_0000, 0xffc0_0099),
        ],
    ),
];

#[derive(Clone, Copy, Debug)]
enum Output {
    Updated,
    OldAndUpdatedXor,
    Old,
}

const OUTPUTS: [Output; 3] = [Output::Updated, Output::OldAndUpdatedXor, Output::Old];

fn add_at(code: &[u8]) -> usize {
    code.as_chunks::<4>()
        .0
        .iter()
        .position(|word| {
            let word = u32::from_le_bytes(*word);
            word >> 26 == 0x36 && matches!((word >> 18) & 255, 21 | 85)
        })
        .unwrap()
        * 4
}

fn fixture(output: Output, addend: u32) -> Vec<u8> {
    let mut code = match output {
        Output::Updated => COPY,
        Output::OldAndUpdatedXor | Output::Old => ALIAS,
    }
    .to_vec();
    let at = add_at(&code);
    assert_eq!(code[at - 4..at], 0x3f80_0001_u32.to_le_bytes());
    code[at - 4..at].copy_from_slice(&addend.to_le_bytes());
    if matches!(output, Output::Old) {
        // Drop the LDS read, its wait and the XOR. Store the returned old word.
        code.drain(at + 12..at + 28);
        assert_eq!(code[at + 17], 8);
        code[at + 17] = 9;
    }
    code
}

fn arrays(output: Output, pairs: &[(u32, u32)], size: usize) -> (Vec<u32>, Vec<u32>) {
    pairs
        .iter()
        .copied()
        .cycle()
        .take(size)
        .map(|(old, updated)| {
            (
                old,
                match output {
                    Output::Updated => updated,
                    Output::OldAndUpdatedXor => old ^ updated,
                    Output::Old => old,
                },
            )
        })
        .unzip()
}

fn compiled(code: &[u8]) -> CompiledShader {
    let shader = compile_with(
        Architecture::Gfx1030,
        code,
        CompileOptions {
            fold_constants: true,
            eliminate_common_subexpressions: true,
        },
    )
    .unwrap();
    assert!(shader.msl.contains("xenora_lds_f32_add(expected, operand)"));
    shader
}

#[test]
fn float_add_matches_both_cpu_references() {
    for &(addend, pairs) in CASES {
        for output in OUTPUTS {
            let code = fixture(output, addend);
            compiled(&code);
            let (input, expected) = arrays(output, pairs, 129);
            assert_eq!(xenora_ref::execute(&code, &input).unwrap(), expected);
            assert_eq!(independent_ref::execute(&code, &input).unwrap(), expected);
        }
    }
}

// Equal contributions keep the wave sum invariant under any atomic lane order.
fn reduction_answer(addend: u32, size: usize) -> Vec<u32> {
    (0..size)
        .map(|index| {
            let count = 32.min(size - (index & !31));
            match addend {
                1 => count as u32,
                0x3f80_0000 => (count as f32).to_bits(),
                0xbf80_0000 => (-(count as f32)).to_bits(),
                _ => unreachable!("reduction test inputs are fixed"),
            }
        })
        .collect()
}

#[test]
fn float_add_accumulates_contended_wave_updates() {
    compiled(REDUCTION);
    for addend in [1, 0x3f80_0000, 0xbf80_0000] {
        for size in SIZES {
            let input = vec![addend; size];
            let expected = reduction_answer(addend, size);
            assert_eq!(xenora_ref::execute(REDUCTION, &input).unwrap(), expected);
            assert_eq!(
                independent_ref::execute(REDUCTION, &input).unwrap(),
                expected
            );
        }
    }
}

fn rejects_at(code: &[u8], at: usize) {
    let error = compile(Architecture::Gfx1030, code).unwrap_err();
    let actual = match error {
        CompileError::Verify { offset, .. } => offset,
        CompileError::Decode(error) => error.offset,
        error => panic!("unexpected error: {error}"),
    };
    assert_eq!(actual, at);
    let input = [0x3f80_0000; 32];
    assert_eq!(xenora_ref::execute(code, &input).unwrap_err().offset, at);
    let error = independent_ref::execute(code, &input).unwrap_err();
    assert!(error.starts_with(&format!("{at:#x}:")), "{error}");
}

#[test]
fn float_add_respects_lds_encoding_and_return_checks() {
    let at = add_at(COPY);
    for (byte, bit) in [(0, 1), (2, 1), (2, 2), (6, 1), (7, 1)] {
        let mut code = COPY.to_vec();
        code[at + byte] |= bit;
        rejects_at(&code, at);
    }
    let at = add_at(ALIAS);
    let mut code = ALIAS.to_vec();
    code[at + 7] = 0;
    rejects_at(&code, at);

    let mut pending = fixture(Output::Old, 0x3f80_0001);
    assert_eq!(pending[at + 8..at + 12], 0xbf8c_c07f_u32.to_le_bytes());
    pending.drain(at + 8..at + 12);
    rejects_at(&pending, at + 8);

    let mut partial = ALIAS.to_vec();
    let set_exec = [0xbefe_03ff_u32, 0x5555_5555];
    partial.splice(at..at, set_exec.into_iter().flat_map(u32::to_le_bytes));
    rejects_at(&partial, at + 8);
}

#[test]
#[ignore = "requires native Metal with API and shader validation"]
fn float_add_matches_translated_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let metal = xenora_metal::NativeCompute::new().unwrap();
    let mut launches = 0;
    let mut words = 0;
    for &(addend, pairs) in CASES {
        for output in OUTPUTS {
            let shader = compiled(&fixture(output, addend));
            for width in [32, 64, 96, 512] {
                for size in SIZES.into_iter().filter(|size| size.div_ceil(width) <= 64) {
                    let (input, expected) = arrays(output, pairs, size);
                    let actual = metal
                        .run_words_with_group_width(&shader.msl, ENTRY_POINT, &input, width)
                        .unwrap();
                    assert_eq!(
                        actual.output, expected,
                        "{output:?}, addend {addend:#010x}, width {width}, size {size}"
                    );
                    launches += 1;
                    words += size;
                }
            }
        }
    }
    eprintln!(
        "ADD F32: {launches} launches and {words} words on {}",
        metal.device_name()
    );

    let shader = compiled(REDUCTION);
    let mut launches = 0;
    let mut words = 0;
    for addend in [1, 0x3f80_0000, 0xbf80_0000] {
        for width in [32, 64, 96, 512] {
            for size in SIZES.into_iter().filter(|size| size.div_ceil(width) <= 64) {
                let actual = metal
                    .run_words_with_group_width(
                        &shader.msl,
                        ENTRY_POINT,
                        &vec![addend; size],
                        width,
                    )
                    .unwrap();
                assert_eq!(actual.output, reduction_answer(addend, size));
                launches += 1;
                words += size;
            }
        }
    }
    eprintln!("ADD F32 contended: {launches} launches and {words} words");
}
