// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;
use xenora_shader::{Architecture, ENTRY_POINT, compile};

type Case = (&'static [u8], bool, u32, fn(u32, u32) -> u32);

const CASES: [Case; 6] = [
    (
        include_bytes!("../../../fixtures/rdna2/ds-and-b32-reduction.bin"),
        false,
        u32::MAX,
        |a, b| a & b,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/ds-or-b32-reduction.bin"),
        false,
        0,
        |a, b| a | b,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/ds-xor-b32-reduction.bin"),
        false,
        0,
        |a, b| a ^ b,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/ds-and-rtn-b32-copy.bin"),
        true,
        u32::MAX,
        |a, b| a & b,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/ds-or-rtn-b32-copy.bin"),
        true,
        0x5555_5555,
        |a, b| a | b,
    ),
    (
        include_bytes!("../../../fixtures/rdna2/ds-xor-rtn-b32-copy.bin"),
        true,
        0x5555_5555,
        |a, b| a ^ b,
    ),
];

fn verify(metal: Option<&xenora_metal::NativeCompute>) {
    let mut launches = 0;
    let mut compared = 0;
    for (form, (code, returning, initial, apply)) in CASES.into_iter().enumerate() {
        let compiled =
            compile(Architecture::Gfx1030, code).unwrap_or_else(|e| panic!("form {form}: {e}"));
        for size in [1, 7, 31, 32, 33, 63, 64, 65, 123, 257, 1024, 4096] {
            for pattern in 0..4 {
                let input: Vec<_> = (0..size)
                    .map(|i: u32| {
                        let wave = i / 32;
                        let lane = i % 32;
                        let identity = if form.is_multiple_of(3) { u32::MAX } else { 0 };
                        let bit = 1u32 << ((lane + wave * 3) % 32);
                        let value = match pattern {
                            0 => identity,
                            1 => {
                                if lane.is_multiple_of(5) {
                                    identity ^ bit
                                } else {
                                    identity
                                }
                            }
                            2 => {
                                if lane.is_multiple_of(2) {
                                    0xaaaa_aaaa ^ bit
                                } else {
                                    0x3333_3333 ^ bit
                                }
                            }
                            _ => i.wrapping_mul(0x9e37_79b9).wrapping_add(size),
                        };
                        if returning || form == 0 {
                            (value & !0x007c_0000) | (lane << 18)
                        } else {
                            value
                        }
                    })
                    .collect();
                let expected: Vec<_> = if returning {
                    input.iter().map(|&v| initial ^ apply(initial, v)).collect()
                } else {
                    input
                        .chunks(32)
                        .flat_map(|wave| {
                            let reduced = wave.iter().copied().fold(initial, apply);
                            std::iter::repeat_n(reduced, wave.len())
                        })
                        .collect()
                };
                if let Some(metal) = metal {
                    let result = metal.run_words(&compiled.msl, ENTRY_POINT, &input).unwrap();
                    assert_eq!(
                        result, expected,
                        "Metal form {form} size {size} pattern {pattern}"
                    );
                } else {
                    assert_eq!(
                        xenora_ref::execute(code, &input).unwrap(),
                        expected,
                        "CPU form {form} size {size} pattern {pattern}"
                    );
                    assert_eq!(
                        independent_ref::execute(code, &input).unwrap(),
                        expected,
                        "independent CPU form {form} size {size} pattern {pattern}"
                    );
                }
                launches += 1;
                compared += expected.len();
            }
        }
    }
    println!("{launches} bitwise shader launches, {compared} words per path");
}

#[test]
fn translated_bitwise_matches_cpu() {
    verify(None);
}

#[test]
#[ignore = "requires native Metal validation"]
fn translated_bitwise_matches_metal() {
    verify(Some(&xenora_metal::NativeCompute::new().unwrap()));
}

const XOR_RETURN: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-xor-rtn-b32-copy.bin");

fn xor_return_offset() -> usize {
    XOR_RETURN
        .as_chunks::<4>()
        .0
        .iter()
        .position(|bytes| {
            let word = u32::from_le_bytes(*bytes);
            word >> 26 == 0x36 && ((word >> 18) & 0xff) == 43
        })
        .unwrap()
        * 4
}

fn packed_inputs() -> Vec<u32> {
    (0..32_u32).map(|lane| (lane << 18) | 0x4321).collect()
}

#[test]
fn rejects_malformed_and_unobserved_atomic_returns() {
    let at = xor_return_offset();
    let input = packed_inputs();
    for (field, value) in [
        (2, XOR_RETURN[at + 2] | 2),
        (2, XOR_RETURN[at + 2] | 1),
        (6, 1),
        (7, 0),
        (0, 1),
    ] {
        let mut code = XOR_RETURN.to_vec();
        code[at + field] = value;
        assert!(
            compile(Architecture::Gfx1030, &code).is_err(),
            "field {field}"
        );
        assert!(xenora_ref::execute(&code, &input).is_err(), "field {field}");
        assert!(
            independent_ref::execute(&code, &input).is_err(),
            "field {field}"
        );
    }
    let mut missing_wait = XOR_RETURN.to_vec();
    missing_wait.drain(at + 8..at + 12);
    assert!(compile(Architecture::Gfx1030, &missing_wait).is_err());
    assert!(xenora_ref::execute(&missing_wait, &input).is_err());
    assert!(independent_ref::execute(&missing_wait, &input).is_err());
}

#[test]
fn reference_out_of_range_returns_zero_and_preserves_lds() {
    let at = xor_return_offset();
    let mut outside = XOR_RETURN.to_vec();
    outside[at..at + 2].copy_from_slice(&1024_u16.to_le_bytes());
    let input = packed_inputs();
    let expected = vec![0x5555_5555; input.len()];
    assert!(compile(Architecture::Gfx1030, &outside).is_err());
    assert_eq!(xenora_ref::execute(&outside, &input).unwrap(), expected);
    assert_eq!(
        independent_ref::execute(&outside, &input).unwrap(),
        expected
    );
}
