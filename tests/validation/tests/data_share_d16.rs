// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;

use xenora_shader::{
    Architecture, CompileOptions, CompiledShader, ENTRY_POINT, compile, compile_with,
};

type Fixture = (&'static str, &'static [u8], fn(u32) -> u32);
const PREVIOUS: u32 = 0x1122_3344;
const SIZES: [usize; 12] = [1, 2, 17, 31, 32, 33, 63, 64, 65, 123, 2048, 4096];
const U16_HIGH: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read-u16-d16-hi-copy.bin");
const B8_HIGH_STORE: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-write-b8-d16-hi-copy.bin");
const FIXTURES: [Fixture; 9] = [
    (
        "U8 low",
        include_bytes!("../../../fixtures/rdna2/ds-read-u8-d16-copy.bin"),
        |input| 0x1122_0000 | u32::from(input.to_le_bytes()[1]),
    ),
    (
        "U8 high",
        include_bytes!("../../../fixtures/rdna2/ds-read-u8-d16-hi-copy.bin"),
        |input| (u32::from(input.to_le_bytes()[1]) << 16) | 0x3344,
    ),
    (
        "I8 low",
        include_bytes!("../../../fixtures/rdna2/ds-read-i8-d16-copy.bin"),
        |input| 0x1122_0000 | u32::from(i16::from(input.to_le_bytes()[1] as i8) as u16),
    ),
    (
        "I8 high",
        include_bytes!("../../../fixtures/rdna2/ds-read-i8-d16-hi-copy.bin"),
        |input| (u32::from(i16::from(input.to_le_bytes()[1] as i8) as u16) << 16) | 0x3344,
    ),
    (
        "U16 low",
        include_bytes!("../../../fixtures/rdna2/ds-read-u16-d16-copy.bin"),
        |input| 0x1122_0000 | (input >> 16),
    ),
    ("U16 high", U16_HIGH, |input| (input & 0xffff_0000) | 0x3344),
    (
        "U16 high with aliased address and destination",
        include_bytes!("../../../fixtures/rdna2/ds-read-u16-d16-hi-alias.bin"),
        |input| (input & 0xffff_0000) | ((input >> 25) & 0x7c),
    ),
    ("B8 high store", B8_HIGH_STORE, |input| {
        u32::from(input.to_le_bytes()[2])
    }),
    (
        "B16 high store",
        include_bytes!("../../../fixtures/rdna2/ds-write-b16-d16-hi-copy.bin"),
        |input| input >> 16,
    ),
];

fn input(count: usize, seed: u32) -> Vec<u32> {
    let boundary_bytes = [0x7f, 0x80, 0xff, 0x00, 0x01, 0x81, 0xfe, 0x12];
    (0..count)
        .map(|index| {
            let index = index as u32;
            let other = ((index.wrapping_mul(0x9e37_789b) ^ seed) & 0x07ff_00ff).to_le_bytes();
            u32::from_le_bytes([
                other[0],
                boundary_bytes[(index as usize) % boundary_bytes.len()],
                other[2],
                ((index % 32) as u8) << 3 | other[3],
            ])
        })
        .collect()
}

fn compiled(fixture: Fixture, optimize: bool) -> CompiledShader {
    let (name, code, _) = fixture;
    let shader = compile_with(
        Architecture::Gfx1030,
        code,
        CompileOptions {
            fold_constants: optimize,
            eliminate_common_subexpressions: optimize,
        },
    )
    .unwrap_or_else(|error| panic!("{name}: {error}"));
    assert!(shader.msl.contains("threadgroup atomic_uint xenora_lds"));
    shader
}

#[test]
fn d16_fixtures_match_both_cpu_references() {
    for fixture @ (name, code, expected) in FIXTURES {
        compiled(fixture, false);
        compiled(fixture, true);
        for size in SIZES {
            let input = input(size, 0x8675_4321);
            let output: Vec<_> = input.iter().copied().map(expected).collect();
            assert_eq!(xenora_ref::execute(code, &input).unwrap(), output, "{name}");
            assert_eq!(
                independent_ref::execute(code, &input).unwrap(),
                output,
                "{name}"
            );
        }
    }
}

fn ds_at(code: &[u8], opcode: u32) -> usize {
    code.as_chunks::<4>()
        .0
        .iter()
        .position(|word| {
            let word = u32::from_le_bytes(*word);
            word >> 26 == 0x36 && ((word >> 18) & 255) == opcode
        })
        .unwrap()
        * 4
}

fn reject(code: &[u8], at: usize) {
    let error = compile(Architecture::Gfx1030, code).unwrap_err();
    let actual = match error {
        xenora_shader::CompileError::Verify { offset, .. } => offset,
        xenora_shader::CompileError::Decode(error) => error.offset,
        error => panic!("unexpected error: {error}"),
    };
    assert_eq!(actual, at);
    let input = input(32, 0x8675_4321);
    assert_eq!(xenora_ref::execute(code, &input).unwrap_err().offset, at);
    let error = independent_ref::execute(code, &input).unwrap_err();
    assert!(error.starts_with(&format!("{at:#x}:")), "{error}");
}

#[test]
fn d16_rejects_bad_addresses_unused_fields_and_return_hazards() {
    let at = ds_at(U16_HIGH, 167);
    for (byte, bit) in [(0, 1), (2, 1), (2, 2), (5, 1), (6, 1)] {
        let mut code = U16_HIGH.to_vec();
        code[at + byte] |= bit;
        reject(&code, at);
    }

    let mut immutable = U16_HIGH.to_vec();
    immutable[at + 7] = 0;
    reject(&immutable, at);

    let mut uninitialized = U16_HIGH.to_vec();
    assert_eq!(uninitialized[at - 4..at], PREVIOUS.to_le_bytes());
    uninitialized.drain(at - 8..at);
    reject(&uninitialized, at - 8);

    let mut pending = U16_HIGH.to_vec();
    assert_eq!(pending[at + 8..at + 12], 0xbf8c_c07f_u32.to_le_bytes());
    pending.drain(at + 8..at + 12);
    reject(&pending, at + 8);

    let mut partial_exec = U16_HIGH.to_vec();
    let reduce_exec = [0xbefe_03ff_u32, 0x5555_5555];
    partial_exec.splice(at..at, reduce_exec.into_iter().flat_map(u32::to_le_bytes));
    reject(&partial_exec, at + 8);

    let at = ds_at(B8_HIGH_STORE, 160);
    for byte in [6, 7] {
        let mut code = B8_HIGH_STORE.to_vec();
        code[at + byte] = 1;
        reject(&code, at);
    }
}

#[test]
#[ignore = "requires native Metal with API and shader validation"]
fn d16_fixtures_match_translated_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let metal = xenora_metal::NativeCompute::new().unwrap();
    let mut launches = 0;
    let mut words = 0;
    for fixture @ (name, _, expected) in FIXTURES {
        let shader = compiled(fixture, true);
        for width in [32, 64, 96, 512] {
            for size in SIZES.into_iter().filter(|size| size.div_ceil(width) <= 64) {
                let input = input(size, 0x8675_4321);
                let output: Vec<_> = input.iter().copied().map(expected).collect();
                let actual = metal
                    .run_words_with_group_width(&shader.msl, ENTRY_POINT, &input, width)
                    .unwrap();
                assert_eq!(actual.output, output, "{name}, size {size}, width {width}");
                launches += 1;
                words += size;
            }
        }
    }
    eprintln!(
        "D16: {launches} Metal launches, {words} result words on {}",
        metal.device_name()
    );
}
