// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;
use xenora_shader::{Architecture, CompileError, ENTRY_POINT, compile};

const DS_AT: usize = 0x24;
const LGKM_WAIT_AT: usize = DS_AT + 8;
const I8: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read-i8-copy.bin");
const U8: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read-u8-copy.bin");
const U8_BASE: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read-u8-base.bin");
const I16: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read-i16-copy.bin");
const U16: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read-u16-copy.bin");
const I16_ODD_BASE: &[u8] = include_bytes!("../../../fixtures/rdna2/ds-read-i16-odd-base.bin");
const SIZES: [usize; 12] = [1, 2, 31, 32, 33, 63, 64, 65, 257, 1024, 1025, 4096];

fn expected_i8(word: u32) -> u32 {
    i32::from(i8::from_ne_bytes([word.to_le_bytes()[3]])) as u32
}

fn expected_u8(word: u32) -> u32 {
    u32::from(word.to_le_bytes()[3])
}

fn expected_i16(word: u32) -> u32 {
    let [_, _, lo, hi] = word.to_le_bytes();
    i32::from(i16::from_le_bytes([lo, hi])) as u32
}

fn expected_u16(word: u32) -> u32 {
    let [_, _, lo, hi] = word.to_le_bytes();
    u32::from(u16::from_le_bytes([lo, hi]))
}

fn expected_u8_base(word: u32) -> u32 {
    u32::from(word.to_le_bytes()[0])
}

type ReadCase = (&'static [u8], fn(u32) -> u32);

const CASES: [ReadCase; 6] = [
    (I8, expected_i8),
    (U8, expected_u8),
    (U8_BASE, expected_u8_base),
    (I16, expected_i16),
    (I16_ODD_BASE, expected_i16),
    (U16, expected_u16),
];

fn input(size: usize) -> Vec<u32> {
    (0..size as u32)
        .map(|lane| {
            let payload = lane.wrapping_mul(0x9e37_79b9).wrapping_add(0x8000_0000);
            let address = (224 + (lane & 31)) * 4;
            (payload & !0x3fc) | address
        })
        .collect()
}

#[test]
fn narrow_load_fixtures_match_both_cpu_interpreters() {
    for (code, expected) in CASES {
        compile(Architecture::Gfx1030, code).unwrap();
        for size in SIZES {
            let input = input(size);
            let output: Vec<_> = input.iter().copied().map(expected).collect();
            assert_eq!(xenora_ref::execute(code, &input).unwrap(), output);
            assert_eq!(independent_ref::execute(code, &input).unwrap(), output);
        }
    }
}

#[test]
#[ignore = "native Metal validation"]
fn narrow_load_fixtures_match_native_metal() {
    let metal = xenora_metal::NativeCompute::new().expect("native Metal");
    let mut matched = 0;
    for (code, expected) in CASES {
        let compiled = compile(Architecture::Gfx1030, code).unwrap();
        for size in SIZES {
            let input = input(size);
            let output: Vec<_> = input.iter().copied().map(expected).collect();
            assert_eq!(
                metal.run_words(&compiled.msl, ENTRY_POINT, &input).unwrap(),
                output
            );
            matched += size;
        }
    }
    println!(
        "{} narrow LDS launches, {matched} words",
        CASES.len() * SIZES.len()
    );
}

#[test]
fn refuses_odd_halfword_address_unused_fields_and_missing_wait() {
    let mut odd_address = I16.to_vec();
    odd_address[DS_AT] = 3;
    let mut reserved_data = I8.to_vec();
    reserved_data[DS_AT + 5] = 1;
    let mut gds = I8.to_vec();
    gds[DS_AT + 2] |= 2;
    let mut partial_exec = I8.to_vec();
    partial_exec.splice(DS_AT..DS_AT, 0xbefe_0381_u32.to_le_bytes());
    let mut missing_wait = I8.to_vec();
    missing_wait.drain(LGKM_WAIT_AT..LGKM_WAIT_AT + 4);
    let input = input(64);
    for code in [odd_address, reserved_data, gds, partial_exec, missing_wait] {
        assert!(compile(Architecture::Gfx1030, &code).is_err());
        assert!(xenora_ref::execute(&code, &input).is_err());
        assert!(independent_ref::execute(&code, &input).is_err());
    }
}

#[test]
fn aligned_out_of_range_returns_zero_in_oracles_and_is_refused_by_compiler() {
    let mut outside = I16.to_vec();
    outside[DS_AT..DS_AT + 2].copy_from_slice(&1024_u16.to_le_bytes());
    let input = input(64);
    assert!(matches!(
        compile(Architecture::Gfx1030, &outside),
        Err(CompileError::Verify { offset: DS_AT, .. })
    ));
    assert_eq!(xenora_ref::execute(&outside, &input).unwrap(), vec![0; 64]);
    assert_eq!(
        independent_ref::execute(&outside, &input).unwrap(),
        vec![0; 64]
    );
}

#[test]
fn compiler_requires_known_parity_even_when_the_range_is_proven() {
    // Replace v4 = 1 | v2 in the odd-base fixture with v4 = v1 & 0x1fd.
    // Upper bounds still fit in LDS, but bit zero of the address is unknown.
    let mut unknown = I16_ODD_BASE.to_vec();
    let replacement = [0x7e08_02ff_u32, 0x0000_01fd, 0x3608_0304];
    unknown.splice(
        DS_AT..DS_AT + 8,
        replacement.into_iter().flat_map(u32::to_le_bytes),
    );
    assert!(matches!(
        compile(Architecture::Gfx1030, &unknown),
        Err(CompileError::Verify { offset, reason })
            if offset == DS_AT + 12 && reason.contains("aligned")
    ));
}
