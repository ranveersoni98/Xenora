// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent expected values for the first non-D16 MTBUF subset.
//!
//! The expectations are derived from the public AMD "RDNA 2" ISA guide:
//! section 8.1 (typed buffer loads/stores and record-index addressing), the
//! buffer format table in section 8.2.8 and the MTBUF field encoding in
//! section 13.6.1. The bounded synthetic ABI used here is deliberately narrow:
//! the resource is a tightly packed structured buffer whose stride equals the
//! instruction payload, with base zero. For the supported 32-bit FLOAT, UINT
//! and SINT formats the conversion is bit-preserving, so each record index
//! selects `components` consecutive dwords. The complete record payload is range-checked
//! all-or-nothing: out-of-range loads return zero in every component and
//! out-of-range stores are dropped as a whole.
//!
//! Nothing in this file reads the ISA crate, semantic registry, production
//! decoder, reference interpreter or shader compiler for its expected values.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, Rejection, words};

const WAIT_READ: u32 = 0xbf8c_3f70;
const WAIT_WRITE: u32 = 0xbbfd_0000;
const END: u32 = 0xbf81_0000;
const LOAD_X_FLOAT: u32 = 0xe8b0_2000;
const STORE_X_FLOAT: u32 = 0xe8b4_2000;
const LOAD_XY_FLOAT: u32 = 0xea01_2000;
const STORE_XY_FLOAT: u32 = 0xea05_2000;
const LOAD_XYZW_FLOAT: u32 = 0xea6b_2000;
const STORE_XYZW_FLOAT: u32 = 0xea6f_2000;

fn typed_first(store: bool, components: u32, format: u32) -> u32 {
    let load_op = match components {
        1 => 0,
        2 => 1,
        4 => 3,
        _ => unreachable!(),
    };
    let op = if store { load_op + 4 } else { load_op };
    0xe800_2000 | op << 16 | format << 19
}

fn mtbuf(first: u32, index: u32, data: u32, resource: u32) -> [u32; 2] {
    [
        first,
        0x8000_0000 | (resource / 4) << 16 | data << 8 | index,
    ]
}

fn input(len: usize) -> Vec<u32> {
    (0..len)
        .map(|lane| (lane as u32).wrapping_mul(0x9e37_79b9) ^ 0x5a5a_5a5a)
        .collect()
}

fn copy_case(form: &'static str, data: u32, components: u32, format: u32, len: usize) -> Case {
    let input = input(len);
    let mut code = Vec::new();
    code.extend(mtbuf(typed_first(false, components, format), 0, data, 0));
    code.push(WAIT_READ);
    code.extend(mtbuf(typed_first(true, components, format), 0, data, 4));
    code.push(WAIT_WRITE);
    code.push(END);
    let components_usize = components as usize;
    let mut expected = vec![0; len];
    for lane in 0..len {
        let base = lane * components_usize;
        if base + components_usize <= len {
            expected[base..base + components_usize]
                .copy_from_slice(&input[base..base + components_usize]);
        }
    }
    Case {
        form,
        family: "copy",
        label: format!("{form} format {format} len {len}"),
        code: words(&code),
        input,
        expected,
    }
}

fn fixture_case(form: &'static str, bytes: &'static [u8], components: usize, len: usize) -> Case {
    let input = input(len);
    let mut expected = vec![0; len];
    for lane in 0..len {
        let base = lane * components;
        if base + components <= len {
            expected[base..base + components].copy_from_slice(&input[base..base + components]);
        }
    }
    Case {
        form,
        family: "copy",
        label: format!("{form} assembled fixture len {len}"),
        code: bytes.to_vec(),
        input,
        expected,
    }
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (components, formats, len) in [
        (1_u32, [20_u32, 21, 22], 64_usize),
        (2, [62, 63, 64], 64),
        (4, [75, 76, 77], 128),
    ] {
        for format in formats {
            cases.push(copy_case(
                "tbuffer_load/store_format",
                if components == 4 { 4 } else { 2 },
                components,
                format,
                len,
            ));
        }
    }
    // A tail shorter than the payload makes the whole formatted access
    // out-of-range, rather than zeroing or dropping components independently.
    cases.push(copy_case("tbuffer_load/store_format", 2, 2, 64, 65));
    cases.push(copy_case("tbuffer_load/store_format", 4, 4, 77, 130));
    cases.push(fixture_case(
        "tbuffer_load/store_format_x",
        include_bytes!("../../../fixtures/rdna2/mtbuf32-copy-x.bin"),
        1,
        64,
    ));
    cases.push(fixture_case(
        "tbuffer_load/store_format_xy",
        include_bytes!("../../../fixtures/rdna2/mtbuf32-copy-xy.bin"),
        2,
        64,
    ));
    cases.push(fixture_case(
        "tbuffer_load/store_format_xyzw",
        include_bytes!("../../../fixtures/rdna2/mtbuf32-copy-xyzw.bin"),
        4,
        128,
    ));
    cases
}

fn rejections() -> Vec<Rejection> {
    let mut invalid_format = mtbuf(LOAD_X_FLOAT, 0, 2, 0).to_vec();
    invalid_format[0] = 0xe890_2000; // BUF_FMT_8_UNORM (format 2) is not in this batch.
    invalid_format.extend([WAIT_READ, END]);
    let mut mismatched = mtbuf(LOAD_X_FLOAT, 0, 2, 0).to_vec();
    mismatched[0] = 0xe800_2000 | 64 << 19; // width X with a two-component format
    mismatched.extend([WAIT_READ, END]);
    let mut d16 = mtbuf(LOAD_X_FLOAT, 0, 2, 0).to_vec();
    d16[1] |= 1 << 21;
    d16.extend([WAIT_READ, END]);
    let mut offen = mtbuf(LOAD_X_FLOAT, 0, 2, 0).to_vec();
    offen[0] |= 1 << 12;
    offen.extend([WAIT_READ, END]);
    let mut register_overflow = mtbuf(typed_first(false, 2, 64), 0, 255, 0).to_vec();
    register_overflow.extend([WAIT_READ, END]);
    [
        ("invalid-format", invalid_format),
        ("mismatched-width", mismatched),
        ("d16", d16),
        ("offen", offen),
        ("register-overflow", register_overflow),
    ]
    .into_iter()
    .map(|(label, code)| Rejection {
        family: "encoding",
        truncated: false,
        label: label.into(),
        code: words(&code),
        offset: 0,
    })
    .collect()
}

type Execute<E> = fn(&[u8], &[u32]) -> Result<Vec<u32>, E>;

fn failure_count<E>(cases: &[Case], execute: Execute<E>) -> usize {
    cases
        .iter()
        .filter(|case| execute(&case.code, &case.input).as_deref().ok() != Some(&case.expected))
        .count()
}

#[test]
fn mtbuf32_opcode_and_format_encoding_matches_llvm() {
    assert_eq!(typed_first(false, 1, 22), LOAD_X_FLOAT);
    assert_eq!(typed_first(true, 1, 22), STORE_X_FLOAT);
    assert_eq!(typed_first(false, 2, 64), LOAD_XY_FLOAT);
    assert_eq!(typed_first(true, 2, 64), STORE_XY_FLOAT);
    assert_eq!(typed_first(false, 4, 77), LOAD_XYZW_FLOAT);
    assert_eq!(typed_first(true, 4, 77), STORE_XYZW_FLOAT);
}

#[test]
fn mtbuf32_copy_cases_match_the_reference() {
    let cases = cases();
    let failures = harness::check_reference(&cases);
    failures.assert_none("production compiler/reference");
    assert_eq!(failure_count(&cases, xenora_ref::execute), 0);
}

#[test]
fn mtbuf32_copy_cases_match_the_independent_reference() {
    let cases = cases();
    assert_eq!(failure_count(&cases, independent_ref::execute), 0);
}

#[test]
fn unsupported_mtbuf32_operands_are_rejected() {
    let failures = harness::check_rejected(&rejections());
    failures.assert_none("unsupported operand rejection");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn mtbuf32_copy_cases_match_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal_zeroed(&cases);
    failures.assert_none("native Metal disagrees with the independent expectations");
    eprintln!(
        "mtbuf32: {} Metal cases in {programs} programs",
        cases.len()
    );
}
