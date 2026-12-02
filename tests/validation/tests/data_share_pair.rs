// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;
use xenora_shader::{Architecture, ENTRY_POINT, compile};

const READ: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read2st64-b32-copy.bin");
const WRITE: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-write2st64-b32-copy.bin");
const READ_ALIAS: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read2st64-b32-alias.bin");
const WRITE_ALIAS: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-write2st64-b32-alias.bin");
const EXCHANGE: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-wrxchg2-rtn-b32-copy.bin");
const EXCHANGE_ST64: &[u8] =
    include_bytes!("../../../fixtures/rdna2/ds-wrxchg2st64-rtn-b32-copy.bin");
const SIZES: [usize; 12] = [1, 7, 31, 32, 33, 63, 64, 65, 123, 257, 1024, 4096];

#[derive(Clone, Copy, Debug)]
enum ResultWord {
    DistinctPair,
    DuplicateRead,
    FirstWrite,
    ExchangedPair,
}

const FIXTURES: [(ResultWord, &[u8]); 6] = [
    (ResultWord::DistinctPair, READ),
    (ResultWord::DistinctPair, WRITE),
    (ResultWord::DuplicateRead, READ_ALIAS),
    (ResultWord::FirstWrite, WRITE_ALIAS),
    (ResultWord::ExchangedPair, EXCHANGE),
    (ResultWord::ExchangedPair, EXCHANGE_ST64),
];

fn input(count: usize, pattern: usize) -> Vec<u32> {
    (0..count)
        .map(|index| {
            let raw = match pattern {
                0 => 0,
                1 => u32::MAX,
                2 => [0, 0xffff_ffff, 0x8000_0000, 0x3210_89fe][index % 4],
                3 => (index as u32).wrapping_mul(0x61c8_8647),
                _ => unreachable!("unknown pair test pattern"),
            };
            // The chosen LDS low/high ranges are disjoint, including across active lanes.
            (raw & !0x007c_0000) | (((index as u32) & 31) << 18)
        })
        .collect()
}

fn expected(kind: ResultWord, input: &[u32]) -> Vec<u32> {
    input
        .iter()
        .map(|&word| match kind {
            ResultWord::DistinctPair => (word << 5) ^ 0x3210_89fe,
            ResultWord::DuplicateRead => (word << 7) ^ word,
            ResultWord::FirstWrite => word,
            ResultWord::ExchangedPair => {
                let old_high = 0x3210_89feu32;
                let final_low = word ^ 0x9e37_79b9;
                let final_high = word ^ 0x85eb_ca6b;
                (word << 3) ^ (old_high << 7) ^ (final_low << 11) ^ final_high
            }
        })
        .collect()
}

fn varying_cases() -> impl Iterator<Item = (usize, usize)> {
    SIZES
        .into_iter()
        .flat_map(|count| (0..4).map(move |pattern| (count, pattern)))
}

fn instruction_offset(code: &[u8], opcode: u32) -> usize {
    code.as_chunks::<4>()
        .0
        .iter()
        .position(|word| {
            let first = u32::from_le_bytes(*word);
            first >> 26 == 0x36 && (first >> 18) & 0xff == opcode
        })
        .unwrap()
        * 4
}

#[test]
fn translated_pairs_match_both_cpu_interpreters() {
    for (kind, code) in FIXTURES {
        for (count, pattern) in varying_cases() {
            let input = input(count, pattern);
            let expected = expected(kind, &input);
            assert_eq!(
                xenora_ref::execute(code, &input).unwrap(),
                expected,
                "production reference {kind:?}, {count}, {pattern}"
            );
            assert_eq!(
                independent_ref::execute(code, &input).unwrap(),
                expected,
                "independent reference {kind:?}, {count}, {pattern}"
            );
        }
    }
}

#[test]
#[ignore = "requires native Metal validation"]
fn translated_pairs_match_native_metal() {
    let metal = xenora_metal::NativeCompute::new().expect("native Metal");
    let mut launches = 0;
    let mut words = 0;
    for (kind, code) in FIXTURES {
        let compiled = compile(Architecture::Gfx1030, code).unwrap();
        for (count, pattern) in varying_cases() {
            let input = input(count, pattern);
            let expected = expected(kind, &input);
            let actual = metal.run_words(&compiled.msl, ENTRY_POINT, &input).unwrap();
            assert_eq!(actual, expected, "Metal {kind:?}, {count}, {pattern}");
            launches += 1;
            words += actual.len();
        }
    }
    let alias = exchange_with_return_overlapping_inputs();
    let compiled = compile(Architecture::Gfx1030, &alias).unwrap();
    let input = input(65, 2);
    let actual = metal.run_words(&compiled.msl, ENTRY_POINT, &input).unwrap();
    assert_eq!(actual, expected(ResultWord::ExchangedPair, &input));
    launches += 1;
    words += actual.len();
    println!("{launches} translated LDS pair launches, {words} words compared");
}

fn exchange_with_return_overlapping_inputs() -> Vec<u8> {
    let mut code = EXCHANGE_ST64.to_vec();
    let at = instruction_offset(&code, 47);
    assert_eq!(&code[at + 5..at + 8], &[6, 7, 8]);
    code[at + 7] = 6;
    // Update the two uses of the returned values from v[8:9] to v[6:7].
    // The byte words for v_lshlrev_b32_e32 were derived independently with LLVM.
    for (before, after) in [
        ([0x01, 0x11, 0x0c, 0x34], [0x01, 0x0d, 0x0c, 0x34]),
        ([0x01, 0x13, 0x0e, 0x34], [0x01, 0x0f, 0x0e, 0x34]),
    ] {
        let word = code[at + 8..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .find(|word| **word == before)
            .unwrap();
        *word = after;
    }
    code
}

#[test]
fn pair_exchange_captures_both_inputs_before_overwriting_their_registers() {
    let alias = exchange_with_return_overlapping_inputs();
    let input = input(65, 2);
    let expected = expected(ResultWord::ExchangedPair, &input);
    assert_eq!(xenora_ref::execute(&alias, &input).unwrap(), expected);
    assert_eq!(independent_ref::execute(&alias, &input).unwrap(), expected);
}

#[test]
fn pair_writes_with_equal_offsets_ignore_the_second_input() {
    let mut code = WRITE_ALIAS.to_vec();
    let at = instruction_offset(WRITE_ALIAS, 15);
    // v255 is uninitialized. This store has one address and reads DATA0 only.
    code[at + 6] = 255;
    let input = input(65, 3);
    assert!(compile(Architecture::Gfx1030, &code).is_ok());
    assert_eq!(xenora_ref::execute(&code, &input).unwrap(), input);
    assert_eq!(independent_ref::execute(&code, &input).unwrap(), input);
    let read = compile(Architecture::Gfx1030, READ_ALIAS).unwrap();
    assert_eq!(read.msl.matches("atomic_load_explicit").count(), 1);
}

#[test]
fn pair_exchanges_reject_invalid_spans_sources_and_waits() {
    let input = input(32, 1);
    let reject = |code: &[u8]| {
        assert!(compile(Architecture::Gfx1030, code).is_err());
        assert!(xenora_ref::execute(code, &input).is_err());
        assert!(independent_ref::execute(code, &input).is_err());
    };
    for (code, opcode) in [(EXCHANGE, 46), (EXCHANGE_ST64, 47)] {
        let at = instruction_offset(code, opcode);
        for (field, value) in [
            (1, code[at]),         // aliasing the two addresses
            (2, code[at + 2] | 2), // GDS
            (2, code[at + 2] | 1), // reserved bit
            (6, 255),              // uninitialized replacement
            (7, 0),                // immutable output lane index
            (7, 255),              // destination pair would overflow
        ] {
            let mut invalid = code.to_vec();
            invalid[at + field] = value;
            reject(&invalid);
        }
        let mut no_wait = code.to_vec();
        assert_eq!(&no_wait[at + 8..at + 12], &[0x7f, 0xc0, 0x8c, 0xbf]);
        no_wait.drain(at + 8..at + 12);
        reject(&no_wait);
    }
}

#[test]
fn compile_time_checks_include_the_second_scaled_address() {
    let mut code = EXCHANGE_ST64.to_vec();
    let at = instruction_offset(&code, 47);
    let input = input(65, 0);
    code[at + 1] = 3;
    assert!(compile(Architecture::Gfx1030, &code).is_ok());
    code[at + 1] = 4;
    assert!(compile(Architecture::Gfx1030, &code).is_err());
    // The out-of-range high slot returns zero and the original high slot is unchanged.
    let expected: Vec<_> = input
        .iter()
        .map(|&word| (word << 3) ^ ((word ^ 0x9e37_79b9) << 11) ^ 0x3210_89fe)
        .collect();
    assert_eq!(xenora_ref::execute(&code, &input).unwrap(), expected);
    assert_eq!(independent_ref::execute(&code, &input).unwrap(), expected);
}
