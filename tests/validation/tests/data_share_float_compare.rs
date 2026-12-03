// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;

use xenora_shader::{
    Architecture, CompileOptions, CompiledShader, ENTRY_POINT, compile, compile_with,
};

const COPY: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-cmpst-f32-copy.bin");
const ALIAS: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-cmpst-rtn-f32-alias.bin");
const SIZES: [usize; 7] = [1, 32, 33, 65, 123, 1024, 4096];
const INPUTS: [u32; 18] = [
    0x0000_0000, // +0
    0x8000_0000, // -0
    0x0000_0001, // positive and negative smallest subnormals
    0x8000_0001,
    0x0000_0002,
    0x007f_ffff, // largest subnormal adjacent to the smallest normal
    0x0080_0000,
    0x8080_0000,
    0x3f80_0000,
    0xbf80_0000,
    0x7f7f_ffff,
    0x7f80_0000, // +infinity
    0xff80_0000, // -infinity
    0x7fc0_0001, // quiet NaN
    0xffc0_0002,
    0x7f80_0001, // signalling NaN
    0xff80_0040,
    0x3f80_0001, // adjacent normal to 1.0
];

// Expected matches are written directly rather than invoking a float compare.
const CASES: [(u32, u32, &[u32]); 10] = [
    (0x0000_0000, 0x8000_0001, &[0x0000_0000, 0x8000_0000]),
    (0x8000_0000, 0x7f80_0137, &[0x0000_0000, 0x8000_0000]),
    (0x0000_0001, 0xffc0_0005, &[0x0000_0001]),
    (0x8000_0001, 0x7f80_0000, &[0x8000_0001]),
    (0x0080_0000, 0x8000_0000, &[0x0080_0000]),
    (0x3f80_0000, 0x3f80_0003, &[0x3f80_0000]),
    (0x7f80_0000, 0xff80_0000, &[0x7f80_0000]),
    (0xff80_0000, 0x7f80_0000, &[0xff80_0000]),
    (0x7fc0_0001, 0x3f80_0010, &[]),
    (0x7f80_0001, 0x3f80_0010, &[]),
];

#[derive(Clone, Copy, Debug)]
enum Output {
    Updated,
    OldAndUpdatedXor,
    Old,
}

fn cmpst_at(code: &[u8]) -> usize {
    code.as_chunks::<4>()
        .0
        .iter()
        .position(|word| {
            let word = u32::from_le_bytes(*word);
            word >> 26 == 0x36 && matches!((word >> 18) & 255, 17 | 49)
        })
        .unwrap()
        * 4
}

fn fixture(output: Output, comparator: u32, replacement: u32) -> Vec<u8> {
    let mut code = match output {
        Output::Updated => COPY,
        Output::OldAndUpdatedXor | Output::Old => ALIAS,
    }
    .to_vec();
    let at = cmpst_at(&code);
    assert_eq!(code[at - 12..at - 8], 0x8000_0000_u32.to_le_bytes());
    assert_eq!(code[at - 4..at], 0x3f80_100f_u32.to_le_bytes());
    code[at - 12..at - 8].copy_from_slice(&comparator.to_le_bytes());
    code[at - 4..at].copy_from_slice(&replacement.to_le_bytes());
    if matches!(output, Output::Old) {
        // Drop the LDS read, its wait and the XOR. Store the returned old word.
        code.drain(at + 12..at + 28);
        assert_eq!(code[at + 17], 8);
        code[at + 17] = 10;
    }
    code
}

fn answer(output: Output, input: &[u32], replacement: u32, matching: &[u32]) -> Vec<u32> {
    input
        .iter()
        .map(|&old| {
            let updated = if matching.contains(&old) {
                replacement
            } else {
                old
            };
            match output {
                Output::Updated => updated,
                Output::OldAndUpdatedXor => old ^ updated,
                Output::Old => old,
            }
        })
        .collect()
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
    assert!(shader.msl.contains("atomic_compare_exchange_weak_explicit"));
    shader
}

#[test]
fn float_compare_store_matches_both_cpu_references() {
    let input: Vec<_> = INPUTS.into_iter().cycle().take(129).collect();
    for (comparator, replacement, matching) in CASES {
        for output in [Output::Updated, Output::OldAndUpdatedXor, Output::Old] {
            let code = fixture(output, comparator, replacement);
            compiled(&code);
            let expected = answer(output, &input, replacement, matching);
            assert_eq!(xenora_ref::execute(&code, &input).unwrap(), expected);
            assert_eq!(independent_ref::execute(&code, &input).unwrap(), expected);
        }
    }
}

fn rejects_at(code: &[u8], at: usize) {
    let error = compile(Architecture::Gfx1030, code).unwrap_err();
    let actual = match error {
        xenora_shader::CompileError::Verify { offset, .. } => offset,
        xenora_shader::CompileError::Decode(error) => error.offset,
        error => panic!("unexpected error: {error}"),
    };
    assert_eq!(actual, at);
    assert_eq!(xenora_ref::execute(code, &INPUTS).unwrap_err().offset, at);
    let error = independent_ref::execute(code, &INPUTS).unwrap_err();
    assert!(error.starts_with(&format!("{at:#x}:")), "{error}");
}

#[test]
fn float_compare_store_refuses_reserved_fields_and_pending_returns() {
    let at = cmpst_at(COPY);
    for (byte, bit) in [(0, 1), (2, 1), (2, 2), (7, 1)] {
        let mut code = COPY.to_vec();
        code[at + byte] |= bit;
        rejects_at(&code, at);
    }
    let at = cmpst_at(ALIAS);
    let mut code = ALIAS.to_vec();
    code[at + 7] = 0;
    rejects_at(&code, at);

    let mut pending = fixture(Output::Old, 0x8000_0000, 0x3f80_100f);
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
fn float_compare_store_matches_translated_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let metal = xenora_metal::NativeCompute::new().unwrap();
    let mut launches = 0;
    let mut words = 0;
    for (comparator, replacement, matching) in CASES {
        for output in [Output::Updated, Output::OldAndUpdatedXor, Output::Old] {
            let shader = compiled(&fixture(output, comparator, replacement));
            for width in [32, 64, 96, 512] {
                for size in SIZES.into_iter().filter(|size| size.div_ceil(width) <= 64) {
                    let input: Vec<_> = INPUTS.into_iter().cycle().take(size).collect();
                    let expected = answer(output, &input, replacement, matching);
                    let result = metal
                        .run_words_with_group_width(&shader.msl, ENTRY_POINT, &input, width)
                        .unwrap();
                    assert_eq!(
                        result.output, expected,
                        "{output:?}, width {width}, size {size}"
                    );
                    launches += 1;
                    words += size;
                }
            }
        }
    }
    eprintln!(
        "CMPST F32: {launches} launches and {words} words on {}",
        metal.device_name()
    );
}
