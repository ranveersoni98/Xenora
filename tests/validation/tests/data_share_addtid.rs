// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;

use xenora_shader::{Architecture, CompileError, ENTRY_POINT, compile};

const READ: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read-addtid-b32-copy.bin");
const WRITE: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-write-addtid-b32-copy.bin");
const M0_LITERAL: u32 = 0xbefc_03ff;
const SIZES: [usize; 13] = [1, 2, 17, 31, 32, 33, 63, 64, 65, 123, 257, 2048, 4096];

fn word_at(code: &[u8], predicate: impl Fn(u32) -> bool) -> usize {
    code.as_chunks::<4>()
        .0
        .iter()
        .position(|word| predicate(u32::from_le_bytes(*word)))
        .unwrap()
        * 4
}

fn ds_at(code: &[u8], opcode: u32) -> usize {
    word_at(code, |word| {
        word >> 26 == 0x36 && ((word >> 18) & 0xff) == opcode
    })
}

fn with_m0(code: &[u8], value: u32) -> Vec<u8> {
    let m0 = word_at(code, |word| word == M0_LITERAL);
    let mut result = code.to_vec();
    result[m0 + 4..m0 + 8].copy_from_slice(&value.to_le_bytes());
    result
}

fn fixtures() -> [(Vec<u8>, bool); 7] {
    let mut last_dword = with_m0(READ, 768);
    let ordinary_ds = ds_at(READ, 13);
    let addtid_ds = ds_at(READ, 177);
    last_dword[ordinary_ds..ordinary_ds + 2].copy_from_slice(&896u16.to_le_bytes());
    last_dword[addtid_ds..addtid_ds + 2].copy_from_slice(&128u16.to_le_bytes());

    let mut overwrite = READ.to_vec();
    let m0 = word_at(READ, |word| word == M0_LITERAL);
    // LLVM gfx1030 encodes `s_mov_b32 m0, 64` with one inline immediate word.
    overwrite.splice(m0..m0, 0xbefc_03c0u32.to_le_bytes());

    let mut through_sgpr = READ.to_vec();
    // LLVM gfx1030 for `s_mov_b32 s9, 0x5a5a0080` and `s_mov_b32 m0, s9`.
    let moves = [0xbe89_03ff_u32, 0x5a5a_0080, 0xbefc_0309];
    through_sgpr.splice(m0..m0 + 8, moves.into_iter().flat_map(u32::to_le_bytes));
    [
        (READ.to_vec(), true),
        (WRITE.to_vec(), false),
        (with_m0(READ, 0x5a5a_0080), true),
        (with_m0(WRITE, 0xffff_0080), false),
        (last_dword, true),
        (overwrite, true),
        (through_sgpr, true),
    ]
}

fn input_and_expected(count: usize, seed: usize, read_addtid: bool) -> (Vec<u32>, Vec<u32>) {
    let mut input = vec![0; count];
    let mut expected = vec![0; count];
    for wave in (0..count).step_by(32) {
        let length = usize::min(32, count - wave);
        let rotation = (seed * 3 + wave / 32 + 1) % length;
        for lane in 0..length {
            let index = wave + lane;
            let peer = (lane + rotation) % length;
            let word =
                (index as u32).wrapping_mul(0x9e37_79b9) ^ (seed as u32).wrapping_mul(0xa511_e9b3);
            // Bits 18..22 choose the ordinary DS dword address within the wave.
            input[index] = (word & !0x007c_0000) | ((peer as u32) << 18);
        }
        for lane in 0..length {
            let index = wave + lane;
            let source = if read_addtid {
                (lane + length - rotation) % length
            } else {
                (lane + rotation) % length
            };
            expected[index] = input[wave + source];
        }
    }
    (input, expected)
}

#[test]
fn addtid_preserves_lane_local_output_contract() {
    for code in [READ, WRITE] {
        let compiled = compile(Architecture::Gfx1030, code).unwrap();
        assert_eq!(
            compiled.compute_output,
            Some(xenora_shader::ComputeOutputMemory::LaneLocal)
        );
    }
}

#[test]
fn addtid_fixtures_match_independent_word_permutations() {
    for (program, read_addtid) in fixtures() {
        assert!(compile(Architecture::Gfx1030, &program).is_ok());
        for count in SIZES {
            for seed in 0..4 {
                let (input, expected) = input_and_expected(count, seed, read_addtid);
                assert_eq!(xenora_ref::execute(&program, &input).unwrap(), expected);
                assert_eq!(
                    independent_ref::execute(&program, &input).unwrap(),
                    expected
                );
            }
        }
    }
}

fn check_refusal(code: &[u8], expected_offset: usize) {
    match compile(Architecture::Gfx1030, code).unwrap_err() {
        CompileError::Verify { offset, .. } => assert_eq!(offset, expected_offset),
        CompileError::Decode(error) => assert_eq!(error.offset, expected_offset),
        error => panic!("unexpected compiler rejection: {error}"),
    }
    let (input, _) = input_and_expected(32, 0, true);
    let reference = xenora_ref::execute(code, &input).unwrap_err();
    assert_eq!(reference.offset, expected_offset);
    let independent = independent_ref::execute(code, &input).unwrap_err();
    assert!(
        independent.starts_with(&format!("{expected_offset:#x}:")),
        "{independent}"
    );
}

#[test]
fn addtid_refuses_missing_m0_misalignment_bounds_and_hazards() {
    let addtid = ds_at(READ, 177);
    check_refusal(&with_m0(READ, 3), addtid);
    check_refusal(&with_m0(READ, 644), addtid);

    let mut misaligned_immediate = READ.to_vec();
    misaligned_immediate[addtid] = 1;
    check_refusal(&misaligned_immediate, addtid);

    let mut missing_m0 = READ.to_vec();
    let move_offset = word_at(READ, |word| word == M0_LITERAL);
    missing_m0.drain(move_offset..move_offset + 8);
    check_refusal(&missing_m0, addtid - 8);

    let mut immutable_destination = READ.to_vec();
    immutable_destination[addtid + 7] = 0;
    check_refusal(&immutable_destination, addtid);

    let mut no_wait = READ.to_vec();
    let wait = addtid + 8;
    assert_eq!(&no_wait[wait..wait + 4], &0xbf8c_c07fu32.to_le_bytes());
    no_wait.drain(wait..wait + 4);
    check_refusal(&no_wait, wait);

    let mut partial_exec = WRITE.to_vec();
    let addtid_write = ds_at(WRITE, 176);
    partial_exec.splice(addtid_write..addtid_write, 0xbefe_0383u32.to_le_bytes());
    let after_write = addtid_write + 12;
    partial_exec.splice(after_write..after_write, 0xbefe_03c1u32.to_le_bytes());
    check_refusal(&partial_exec, addtid_write + 4);
}

#[test]
fn addtid_refuses_noncanonical_operand_fields() {
    for (source, opcode, unused) in [(READ, 177, [4, 5, 6]), (WRITE, 176, [4, 6, 7])] {
        let ds = ds_at(source, opcode);
        for field in unused {
            let mut mutated = source.to_vec();
            mutated[ds + field] = 1;
            check_refusal(&mutated, ds);
        }
        for flag in [1, 2] {
            let mut mutated = source.to_vec();
            mutated[ds + 2] |= flag;
            check_refusal(&mutated, ds);
        }
    }
}

#[test]
#[ignore = "requires native Metal with API and shader validation"]
fn translated_addtid_matches_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let metal = xenora_metal::NativeCompute::new().unwrap();
    let compiled = compile(Architecture::Gfx1030, READ).unwrap();
    let rejected = metal
        .run_words_with_group_width(&compiled.msl, ENTRY_POINT, &[0; 4096], 32)
        .unwrap_err();
    assert_eq!(rejected.operation, "dispatch bounds", "{rejected}");
    let mut launches = 0;
    let mut words = 0;
    for (program, read_addtid) in fixtures() {
        let compiled = compile(Architecture::Gfx1030, &program).unwrap();
        for threads_per_group in [32, 64, 96] {
            // The native fixture backend limits the dispatch to 64 groups.
            for count in SIZES
                .into_iter()
                .filter(|count| count.div_ceil(threads_per_group) <= 64)
            {
                for seed in 0..4 {
                    let (input, expected) = input_and_expected(count, seed, read_addtid);
                    let result = metal
                        .run_words_with_group_width(
                            &compiled.msl,
                            ENTRY_POINT,
                            &input,
                            threads_per_group,
                        )
                        .unwrap();
                    assert_eq!(
                        result.output, expected,
                        "group width {threads_per_group}, count {count}, seed {seed}"
                    );
                    launches += 1;
                    words += count;
                }
            }
        }
    }
    eprintln!("{launches} translated ADDTID launches, {words} words compared");
}
