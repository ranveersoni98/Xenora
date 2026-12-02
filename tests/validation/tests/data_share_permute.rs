// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;

use xenora_shader::{
    Architecture, CompileError, CompileOptions, ComputeOutputMemory, ENTRY_POINT, compile,
    compile_with,
};

const BACKWARD: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-bpermute-masked.bin");
const FORWARD: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-permute-masked.bin");
const PARTIAL: u32 = 0x5555_5555;
const PREVIOUS: u32 = 0x9753_1031;
const GROUP_LIMIT: usize = 64;
const SIZES: [usize; 13] = [1, 2, 17, 31, 32, 33, 63, 64, 65, 123, 257, 2048, 4096];

#[derive(Clone, Copy, Debug)]
enum Direction {
    Forward,
    Backward,
}

struct Fixture {
    code: Vec<u8>,
    offset: u16,
    mask: u32,
    direction: Direction,
    chained_backward: bool,
}

fn word_at(code: &[u8], predicate: impl Fn(u32) -> bool) -> usize {
    code.as_chunks::<4>()
        .0
        .iter()
        .position(|word| predicate(u32::from_le_bytes(*word)))
        .unwrap()
        * 4
}

fn permutation_at(code: &[u8]) -> usize {
    word_at(code, |word| {
        word >> 26 == 0x36 && matches!((word >> 18) & 255, 178 | 179)
    })
}

fn fixture(direction: Direction, mask: u32, offset: u16, chained_backward: bool) -> Fixture {
    let mut code = match direction {
        Direction::Forward => FORWARD.to_vec(),
        Direction::Backward => BACKWARD.to_vec(),
    };
    let at = permutation_at(&code);
    let exec = word_at(&code, |word| word == 0xbefe_03ff);
    assert_eq!(&code[exec + 4..exec + 8], &PARTIAL.to_le_bytes());
    code[exec + 4..exec + 8].copy_from_slice(&mask.to_le_bytes());
    code[at..at + 2].copy_from_slice(&offset.to_le_bytes());
    if chained_backward {
        // After the first LGKM wait: `ds_bpermute_b32 v8, v2, v8 offset:N`
        // followed by another wait. The destination aliases the incoming data.
        let next = [0xdacc_0000 | u32::from(offset), 0x0800_0802, 0xbf8c_c07f];
        code.splice(
            at + 12..at + 12,
            next.into_iter().flat_map(u32::to_le_bytes),
        );
    }
    Fixture {
        code,
        offset,
        mask,
        direction,
        chained_backward,
    }
}

fn fixtures() -> [Fixture; 8] {
    use Direction::{Backward, Forward};
    [
        fixture(Forward, PARTIAL, 4, false),
        fixture(Backward, PARTIAL, 4, false),
        fixture(Backward, 0, 4, false),
        fixture(Forward, u32::MAX, 127, false),
        fixture(Backward, u32::MAX, 65_535, false),
        fixture(Backward, 0xaaaa_aaaa, 128, true),
        fixture(Forward, PARTIAL, 256, true),
        fixture(Backward, 0x8000_0001, 3, false),
    ]
}

fn inputs_and_golden(fixture: &Fixture, size: usize, layout: usize) -> (Vec<u32>, Vec<u32>) {
    let targets: Vec<_> = (0..size)
        .map(|index| {
            let lane = index % 32;
            match layout {
                0 => (lane + 1 + index / 32) % 32,
                1 => 31 - lane,
                2 => lane / 2,
                _ => 31,
            }
        })
        .collect();
    let input: Vec<_> = targets
        .iter()
        .enumerate()
        .map(|(index, target)| {
            let effective = (4 * target + (index + layout) % 4) as u16;
            let selector = effective.wrapping_sub(fixture.offset) & 127;
            let pattern = (index as u32).wrapping_mul(0x9e37_79b9)
                ^ (layout as u32).wrapping_mul(0x852e_a947);
            (pattern & !0x007f_0000) | (u32::from(selector) << 16)
        })
        .collect();
    let mut output = vec![PREVIOUS; size];
    let active = |lane| fixture.mask & (1u32 << lane) != 0;
    for start in (0..size).step_by(32) {
        let len = (size - start).min(32);
        let payload = &input[start..start + len];
        let targets = &targets[start..start + len];
        let mut first = [PREVIOUS; 32];
        let gather = |source: &[u32], lane: usize| {
            let chosen = targets[lane];
            if chosen < len && active(chosen) {
                source[chosen]
            } else {
                0
            }
        };
        for lane in (0..len).filter(|&lane| active(lane)) {
            first[lane] = match fixture.direction {
                Direction::Backward => gather(payload, lane),
                Direction::Forward => (0..len)
                    .rev()
                    .find(|&sender| active(sender) && targets[sender] == lane)
                    .map_or(0, |sender| payload[sender]),
            };
        }
        for lane in (0..len).filter(|&lane| active(lane)) {
            output[start + lane] = if fixture.chained_backward {
                gather(&first, lane)
            } else {
                first[lane]
            };
        }
    }
    (input, output)
}

fn compile_fixture(fixture: &Fixture) -> xenora_shader::CompiledShader {
    let options = CompileOptions {
        fold_constants: fixture.chained_backward,
        eliminate_common_subexpressions: fixture.chained_backward,
    };
    let compiled = compile_with(Architecture::Gfx1030, &fixture.code, options).unwrap();
    assert_eq!(
        compiled.compute_output,
        Some(ComputeOutputMemory::LaneLocal)
    );
    assert!(!compiled.msl.contains("threadgroup atomic_uint xenora_lds"));
    compiled
}

#[test]
fn both_references_match_masked_permutations_and_chains() {
    for fixture in fixtures() {
        compile_fixture(&fixture);
        for count in SIZES {
            for layout in 0..4 {
                let (input, expected) = inputs_and_golden(&fixture, count, layout);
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
    let reference = independent_ref::execute(code, &[0; 32]).unwrap_err();
    assert!(
        reference.starts_with(&format!("{expected_offset:#x}:")),
        "{reference}"
    );
}

#[test]
fn rejected_permutation_modifiers_and_pending_returns() {
    for original in [FORWARD, BACKWARD] {
        let at = permutation_at(original);
        for (byte, bits) in [(2, 1), (2, 2), (6, 1)] {
            let mut mutated = original.to_vec();
            mutated[at + byte] |= bits;
            rejects_at(&mutated, at);
        }
        let mut writes_index = original.to_vec();
        writes_index[at + 7] = 0;
        rejects_at(&writes_index, at);

        let mut overlapping = original.to_vec();
        overlapping.splice(at + 8..at + 8, original[at..at + 8].iter().copied());
        rejects_at(&overlapping, at + 8);

        let mut missing_wait = original.to_vec();
        assert_eq!(
            &missing_wait[at + 8..at + 12],
            &0xbf8c_c07f_u32.to_le_bytes()
        );
        missing_wait.drain(at + 8..at + 12);
        rejects_at(&missing_wait, at + 12);
    }
}

#[test]
#[ignore = "requires native Metal with API and shader validation"]
fn translated_permutations_match_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let metal = xenora_metal::NativeCompute::new().unwrap();
    let mut launches = 0;
    let mut words = 0;
    for fixture in fixtures() {
        let compiled = compile_fixture(&fixture);
        for width in [32, 64, 96] {
            for count in SIZES
                .into_iter()
                .filter(|count| count.div_ceil(width) <= GROUP_LIMIT)
            {
                for layout in 0..4 {
                    let (input, expected) = inputs_and_golden(&fixture, count, layout);
                    let result = metal
                        .run_words_with_group_width(&compiled.msl, ENTRY_POINT, &input, width)
                        .unwrap();
                    assert_eq!(
                        result.output, expected,
                        "{:?}, width {width}, count {count}, offset {}, mask {:#x}",
                        fixture.direction, fixture.offset, fixture.mask
                    );
                    launches += 1;
                    words += count;
                }
            }
        }
    }
    eprintln!("{launches} translated Wave32 permutation launches, {words} words compared");
}
