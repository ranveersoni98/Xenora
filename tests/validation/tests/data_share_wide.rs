// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;
use xenora_shader::{Architecture, ENTRY_POINT, compile};

const B64: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-wide-b64-copy.bin");
const B96: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-wide-b96-copy.bin");
const B128: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-wide-b128-copy.bin");
const FIXTURES: [(usize, &[u8]); 3] = [(2, B64), (3, B96), (4, B128)];
const SIZES: [usize; 12] = [1, 7, 31, 32, 33, 63, 64, 65, 123, 257, 1024, 4096];

fn input(count: usize, pattern: usize) -> Vec<u32> {
    (0..count)
        .map(|index| {
            let raw = match pattern {
                0 => 0,
                1 => u32::MAX,
                2 => [0, u32::MAX, 0x8000_0000, 0x7654_3210][index % 4],
                3 => (index as u32).wrapping_mul(0x61c8_8647),
                _ => unreachable!("unknown wide fixture pattern"),
            };
            // Bits 18..22 select disjoint slots in a wave for all three fixtures.
            (raw & !0x007c_0000) | (((index as u32) & 31) << 18)
        })
        .collect()
}

fn expected(dwords: usize, input: &[u32]) -> Vec<u32> {
    input
        .iter()
        .map(|&word| {
            let second = word ^ 0x3210_89fe;
            let third = word ^ 0x85eb_ca6b;
            match dwords {
                2 => (word << 5) ^ second,
                3 => (word << 5) ^ (second << 11) ^ third,
                4 => (word << 5) ^ (second << 11) ^ (third << 17) ^ (word ^ 0x9e37_79b9),
                _ => unreachable!("unknown transfer width"),
            }
        })
        .collect()
}

fn cases() -> impl Iterator<Item = (usize, usize)> {
    SIZES
        .into_iter()
        .flat_map(|count| (0..4).map(move |pattern| (count, pattern)))
}

fn ds_offset(code: &[u8], opcode: u32) -> usize {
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

fn at_edge(read: u16, write: u16) -> Vec<u8> {
    let mut code = B128.to_vec();
    let read_at = ds_offset(&code, 255);
    let write_at = ds_offset(&code, 223);
    code[read_at..read_at + 2].copy_from_slice(&read.to_le_bytes());
    code[write_at..write_at + 2].copy_from_slice(&write.to_le_bytes());
    code
}

fn read_with_address_in_destination() -> Vec<u8> {
    let mut code = B128.to_vec();
    let read = ds_offset(&code, 255);
    assert_eq!(&code[read + 4..read + 8], &[2, 0, 0, 10]);
    code[read + 4] = 13;
    // v_mov_b32_e32 v13, v2 (assembled independently with LLVM).
    code.splice(read..read, [0x02, 0x03, 0x1a, 0x7e]);
    code
}

fn add_bias_to_address() -> Vec<u8> {
    let mut code = at_edge(3, 3);
    let write = ds_offset(&code, 223);
    // v_mov_b32_e32 v2, 1: the effective address is 1 + 3.
    code.splice(write..write, [0x81, 0x02, 0x04, 0x7e]);
    code
}

fn compare_cpu(code: &[u8], input: &[u32], expected: &[u32]) {
    assert_eq!(xenora_ref::execute(code, input).unwrap(), expected);
    assert_eq!(independent_ref::execute(code, input).unwrap(), expected);
}

#[test]
fn translated_wide_memory_matches_both_cpu_interpreters() {
    for (dwords, code) in FIXTURES {
        for (count, pattern) in cases() {
            let input = input(count, pattern);
            let expected = expected(dwords, &input);
            compare_cpu(code, &input, &expected);
        }
    }
}

#[test]
#[ignore = "requires native Metal validation"]
fn translated_wide_memory_matches_native_metal() {
    let metal = xenora_metal::NativeCompute::new().expect("native Metal");
    let mut launches = 0;
    let mut words = 0;
    let mut verify = |msl: &str, dwords, count, pattern| {
        let input = input(count, pattern);
        let actual = metal.run_words(msl, ENTRY_POINT, &input).unwrap();
        assert_eq!(
            actual,
            expected(dwords, &input),
            "width={dwords}, size={count}, pattern={pattern}"
        );
        launches += 1;
        words += actual.len();
    };
    for (dwords, code) in FIXTURES {
        let compiled = compile(Architecture::Gfx1030, code).unwrap();
        for (count, pattern) in cases() {
            verify(&compiled.msl, dwords, count, pattern);
        }
    }
    for (code, count) in [
        (at_edge(512, 512), 65),
        (read_with_address_in_destination(), 65),
        (add_bias_to_address(), 1),
    ] {
        verify(
            &compile(Architecture::Gfx1030, &code).unwrap().msl,
            4,
            count,
            3,
        );
    }
    println!("{launches} translated wide LDS launches, {words} words compared");
}

#[test]
fn wide_return_wait_holds_every_destination_and_captures_the_address() {
    let payload = input(65, 3);
    let valid = read_with_address_in_destination();
    assert!(compile(Architecture::Gfx1030, &valid).is_ok());
    compare_cpu(&valid, &payload, &expected(4, &payload));

    let read = ds_offset(B128, 255);
    let invalid = |code: &[u8]| {
        assert!(compile(Architecture::Gfx1030, code).is_err());
        assert!(xenora_ref::execute(code, &payload).is_err());
        assert!(independent_ref::execute(code, &payload).is_err());
    };
    for (byte, value) in [
        (2, B128[read + 2] | 2),
        (2, B128[read + 2] | 1),
        (5, 1),
        (7, 0),
        (7, 253),
    ] {
        let mut code = B128.to_vec();
        code[read + byte] = value;
        invalid(&code);
    }
    let write = ds_offset(B128, 223);
    for (byte, value) in [(5, 253), (6, 1), (7, 1)] {
        let mut code = B128.to_vec();
        code[write + byte] = value;
        invalid(&code);
    }
    let mut early = B128.to_vec();
    // v_mov_b32_e32 v13, v5 attempts to clobber the last pending result.
    early.splice(read + 8..read + 8, [0x05, 0x03, 0x1a, 0x7e]);
    invalid(&early);
    let mut missing_wait = B128.to_vec();
    assert_eq!(
        &missing_wait[read + 8..read + 12],
        &[0x7f, 0xc0, 0x8c, 0xbf]
    );
    missing_wait.drain(read + 8..read + 12);
    invalid(&missing_wait);
}

#[test]
fn wide_access_proves_the_full_span_and_dword_alignment() {
    let payload = input(32, 3);
    let last = at_edge(512, 512);
    assert!(compile(Architecture::Gfx1030, &last).is_ok());
    compare_cpu(&last, &payload, &expected(4, &payload));
    for code in [
        at_edge(516, 0),
        at_edge(0, 516),
        at_edge(1, 0),
        at_edge(0, 1),
    ] {
        assert!(compile(Architecture::Gfx1030, &code).is_err());
        assert!(xenora_ref::execute(&code, &payload).is_err());
        assert!(independent_ref::execute(&code, &payload).is_err());
    }
    let outside = at_edge(1024, 0);
    assert!(compile(Architecture::Gfx1030, &outside).is_err());
    compare_cpu(&outside, &payload, &[0; 32]);
    let biased = add_bias_to_address();
    assert!(compile(Architecture::Gfx1030, &biased).is_ok());
    compare_cpu(&biased, &[0x9210_a1a2], &expected(4, &[0x9210_a1a2]));
}
