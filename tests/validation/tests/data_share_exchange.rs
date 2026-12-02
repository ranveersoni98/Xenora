// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;
use xenora_shader::{Architecture, ENTRY_POINT, compile};

#[derive(Clone, Copy, Debug)]
enum Op {
    MaskedOr,
    CompareStore,
    Exchange,
}

const INITIAL: u32 = 0x8000_0001;
const ADDRESS_BITS: u32 = 0x007c_0000;
const SIZES: [usize; 12] = [1, 7, 31, 32, 33, 63, 64, 65, 123, 257, 1024, 4096];
const CMPST_RETURN: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-cmpst-rtn-b32-copy.bin");
const EXCHANGE_RETURN: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-wrxchg-rtn-b32-copy.bin");
const MASKED_OR: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-mskor-b32-reduction.bin");
const FIXTURES: [(Op, bool, &[u8]); 5] = [
    (Op::MaskedOr, false, MASKED_OR),
    (
        Op::CompareStore,
        false,
        include_bytes!("../../../fixtures/rdna2/ds-cmpst-b32-reduction.bin"),
    ),
    (
        Op::MaskedOr,
        true,
        include_bytes!("../../../fixtures/rdna2/ds-mskor-rtn-b32-copy.bin"),
    ),
    (Op::CompareStore, true, CMPST_RETURN),
    (Op::Exchange, true, EXCHANGE_RETURN),
];

fn input(returning: bool, size: usize, pattern: usize) -> Vec<u32> {
    (0..size)
        .map(|index| {
            let sequence = if returning { index } else { index / 32 };
            let bits = (sequence as u32)
                .wrapping_mul(0x9e37_79b9)
                .wrapping_add(size as u32);
            let payload = match pattern {
                0 => bits & !1,
                1 => bits | 1,
                2 => [0, 1, 0x0100_0000, 0x8100_0001][sequence % 4],
                3 => [0xffff_ffff, 0x7fff_fffe, 0x8000_0000, INITIAL][sequence % 4],
                _ => unreachable!("unknown exchange pattern"),
            };
            (payload & !ADDRESS_BITS) | (((index as u32) & 31) << 18)
        })
        .collect()
}

fn expected(op: Op, returning: bool, input: &[u32]) -> Vec<u32> {
    let final_word = |payload| match op {
        // 0xff00_ff00 are the bits preserved by the fixture's mask.
        Op::MaskedOr => (INITIAL & 0xff00_ff00) | payload,
        Op::CompareStore if payload & 1 == 0 => payload,
        Op::CompareStore => INITIAL,
        Op::Exchange => payload,
    };
    if returning {
        return input
            .iter()
            .map(|&word| INITIAL ^ final_word(word))
            .collect();
    }
    input
        .chunks(32)
        .flat_map(|wave| {
            // The payload is common across a wave once the address field is cleared.
            std::iter::repeat_n(final_word(wave[0] & !ADDRESS_BITS), wave.len())
        })
        .collect()
}

fn atomic_offset(code: &[u8], opcode: u32) -> usize {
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

fn compare_store_destination_aliases_replacement() -> Vec<u8> {
    let mut code = CMPST_RETURN.to_vec();
    let atomic = atomic_offset(&code, 48);
    // DATA1 in the fixture is v5. Return the prior word to the same register.
    assert_eq!(code[atomic + 6], 5);
    code[atomic + 7] = 5;
    let xor = code
        .as_chunks::<4>()
        .0
        .iter()
        .position(|word| *word == [0x08, 0x13, 0x10, 0x3a])
        .unwrap()
        * 4;
    // LLVM encodings for v_xor_b32_e32 v8, v8, v9 and v8, v8, v5.
    assert!(xor > atomic + 8);
    code[xor..xor + 4].copy_from_slice(&[0x08, 0x0b, 0x10, 0x3a]);
    code
}

#[test]
fn translated_exchange_matches_both_cpu_interpreters() {
    for (op, returning, code) in FIXTURES {
        for size in SIZES {
            for pattern in 0..4 {
                let input = input(returning, size, pattern);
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
fn translated_exchange_matches_metal() {
    let metal = xenora_metal::NativeCompute::new().expect("native Metal");
    let mut launches = 0;
    let mut words = 0;
    for (op, returning, code) in FIXTURES {
        let compiled = compile(Architecture::Gfx1030, code).unwrap();
        for size in SIZES {
            for pattern in 0..4 {
                let input = input(returning, size, pattern);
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
    let alias = compare_store_destination_aliases_replacement();
    let compiled = compile(Architecture::Gfx1030, &alias).unwrap();
    let input = input(true, 65, 2);
    let actual = metal.run_words(&compiled.msl, ENTRY_POINT, &input).unwrap();
    assert_eq!(actual, expected(Op::CompareStore, true, &input));
    launches += 1;
    words += actual.len();
    println!("{launches} translated exchange shader launches, {words} words compared");
}

#[test]
fn compare_store_uses_data1_before_overwriting_its_alias() {
    let alias = compare_store_destination_aliases_replacement();
    let input = input(true, 65, 2);
    let expected = expected(Op::CompareStore, true, &input);
    assert_eq!(xenora_ref::execute(&alias, &input).unwrap(), expected);
    assert_eq!(independent_ref::execute(&alias, &input).unwrap(), expected);
}

#[test]
fn exchange_checks_unused_fields_data1_wait_and_lds_range() {
    let input = input(true, 32, 2);
    let reject_each_path = |code: &[u8]| {
        assert!(compile(Architecture::Gfx1030, code).is_err());
        assert!(xenora_ref::execute(code, &input).is_err());
        assert!(independent_ref::execute(code, &input).is_err());
    };
    let at = atomic_offset(CMPST_RETURN, 48);
    for (field, value) in [
        (2, CMPST_RETURN[at + 2] | 2),
        (2, CMPST_RETURN[at + 2] | 1),
        (6, 255),
        (7, 0),
        (0, 1),
    ] {
        let mut malformed = CMPST_RETURN.to_vec();
        malformed[at + field] = value;
        reject_each_path(&malformed);
    }
    let mut early_read = CMPST_RETURN.to_vec();
    early_read.drain(at + 8..at + 12);
    reject_each_path(&early_read);
    let mut unsupported_data1 = EXCHANGE_RETURN.to_vec();
    unsupported_data1[atomic_offset(EXCHANGE_RETURN, 45) + 6] = 1;
    reject_each_path(&unsupported_data1);
    let mut unsupported_vdst = MASKED_OR.to_vec();
    unsupported_vdst[atomic_offset(MASKED_OR, 12) + 7] = 1;
    reject_each_path(&unsupported_vdst);

    let mut outside = CMPST_RETURN.to_vec();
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
