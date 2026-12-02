// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;
use xenora_shader::{Architecture, ENTRY_POINT, compile};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Op {
    Sub,
    Rsub,
    Inc,
    Dec,
}

const INITIAL: u32 = 0x8000_0001;
const ADDRESS_BITS: u32 = 0x007c_0000;
const SIZES: [usize; 10] = [1, 31, 32, 33, 64, 65, 123, 257, 1024, 4096];
const DEC_RETURN: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-dec-rtn-u32-copy.bin");
const FIXTURES: [(Op, bool, &[u8]); 8] = [
    (
        Op::Sub,
        false,
        include_bytes!("../../../fixtures/rdna2/ds-sub-u32-reduction.bin"),
    ),
    (
        Op::Rsub,
        false,
        include_bytes!("../../../fixtures/rdna2/ds-rsub-u32-reduction.bin"),
    ),
    (
        Op::Inc,
        false,
        include_bytes!("../../../fixtures/rdna2/ds-inc-u32-reduction.bin"),
    ),
    (
        Op::Dec,
        false,
        include_bytes!("../../../fixtures/rdna2/ds-dec-u32-reduction.bin"),
    ),
    (
        Op::Sub,
        true,
        include_bytes!("../../../fixtures/rdna2/ds-sub-rtn-u32-copy.bin"),
    ),
    (
        Op::Rsub,
        true,
        include_bytes!("../../../fixtures/rdna2/ds-rsub-rtn-u32-copy.bin"),
    ),
    (
        Op::Inc,
        true,
        include_bytes!("../../../fixtures/rdna2/ds-inc-rtn-u32-copy.bin"),
    ),
    (Op::Dec, true, DEC_RETURN),
];

fn next_word(op: Op, old: u32, operand: u32) -> u32 {
    // Calculate wrapped subtraction with a wider positive intermediate.
    const MODULUS: u64 = 1 << 32;
    match op {
        Op::Sub => (MODULUS + u64::from(old) - u64::from(operand)) as u32,
        Op::Rsub => (MODULUS + u64::from(operand) - u64::from(old)) as u32,
        Op::Inc if old < operand => old + 1,
        Op::Inc => 0,
        Op::Dec if (1..=operand).contains(&old) => old - 1,
        Op::Dec => operand,
    }
}

fn input(op: Op, returning: bool, size: usize, pattern: usize) -> Vec<u32> {
    const BOUNDARY: [u32; 8] = [
        0,
        1,
        0x7fff_ffff,
        0x8000_0000,
        INITIAL,
        INITIAL + 1,
        u32::MAX - 1,
        u32::MAX,
    ];
    (0..size)
        .map(|index| {
            let sequence = if returning || op == Op::Sub {
                index
            } else {
                index / 32
            };
            let data = match pattern {
                0 => BOUNDARY[sequence % BOUNDARY.len()],
                1 => BOUNDARY[(sequence + 4) % BOUNDARY.len()],
                2 => (sequence as u32)
                    .wrapping_mul(0x9e37_79b9)
                    .wrapping_add(size as u32),
                3 => INITIAL,
                4 => u32::MAX,
                _ => unreachable!("unknown arithmetic test input pattern"),
            };
            (data & !ADDRESS_BITS) | (((index as u32) & 31) << 18)
        })
        .collect()
}

fn expected(op: Op, returning: bool, input: &[u32]) -> Vec<u32> {
    if returning {
        return input
            .iter()
            .map(|&word| INITIAL ^ next_word(op, INITIAL, word))
            .collect();
    }
    input
        .chunks(32)
        .flat_map(|wave| {
            let result = wave.iter().copied().fold(INITIAL, |word, operand| {
                let operand = if op == Op::Sub {
                    operand
                } else {
                    operand & !ADDRESS_BITS
                };
                next_word(op, word, operand)
            });
            std::iter::repeat_n(result, wave.len())
        })
        .collect()
}

#[test]
fn translated_arithmetic_matches_both_cpu_interpreters() {
    for (op, returning, code) in FIXTURES {
        for size in SIZES {
            for pattern in 0..5 {
                let input = input(op, returning, size, pattern);
                let expected = expected(op, returning, &input);
                assert_eq!(
                    xenora_ref::execute(code, &input).unwrap(),
                    expected,
                    "{op:?} returning={returning} size={size} pattern={pattern}"
                );
                assert_eq!(
                    independent_ref::execute(code, &input).unwrap(),
                    expected,
                    "{op:?} returning={returning} size={size} pattern={pattern}"
                );
            }
        }
    }
}

#[test]
#[ignore = "requires native Metal validation"]
fn translated_arithmetic_matches_metal() {
    let metal = xenora_metal::NativeCompute::new().expect("native Metal");
    let mut launches = 0;
    let mut words = 0;
    for (op, returning, code) in FIXTURES {
        let compiled = compile(Architecture::Gfx1030, code).unwrap();
        for size in SIZES {
            for pattern in 0..5 {
                let input = input(op, returning, size, pattern);
                let expected = expected(op, returning, &input);
                let actual = metal.run_words(&compiled.msl, ENTRY_POINT, &input).unwrap();
                assert_eq!(
                    actual, expected,
                    "{op:?} returning={returning} size={size} pattern={pattern}"
                );
                launches += 1;
                words += actual.len();
            }
        }
    }
    println!("{launches} translated arithmetic shader launches, {words} words compared");
}

#[test]
fn arithmetic_return_rejects_reserved_fields_missing_wait_and_unproven_addresses() {
    let at = DEC_RETURN
        .as_chunks::<4>()
        .0
        .iter()
        .position(|word| {
            let first = u32::from_le_bytes(*word);
            first >> 26 == 0x36 && (first >> 18) & 0xff == 36
        })
        .unwrap()
        * 4;
    let input = input(Op::Dec, true, 32, 0);
    let reject_each_path = |code: &[u8]| {
        assert!(compile(Architecture::Gfx1030, code).is_err());
        assert!(xenora_ref::execute(code, &input).is_err());
        assert!(independent_ref::execute(code, &input).is_err());
    };
    for (field, value) in [
        (2, DEC_RETURN[at + 2] | 2),
        (2, DEC_RETURN[at + 2] | 1),
        (6, 1),
        (7, 0),
        (0, 1),
    ] {
        let mut malformed = DEC_RETURN.to_vec();
        malformed[at + field] = value;
        reject_each_path(&malformed);
    }
    let mut early_read = DEC_RETURN.to_vec();
    early_read.drain(at + 8..at + 12);
    reject_each_path(&early_read);
    let mut outside = DEC_RETURN.to_vec();
    outside[at..at + 2].copy_from_slice(&1024_u16.to_le_bytes());
    assert!(compile(Architecture::Gfx1030, &outside).is_err());
    assert_eq!(
        xenora_ref::execute(&outside, &input).unwrap(),
        vec![INITIAL; input.len()]
    );
    assert_eq!(
        independent_ref::execute(&outside, &input).unwrap(),
        vec![INITIAL; input.len()]
    );
}
