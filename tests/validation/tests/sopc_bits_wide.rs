// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 SOPC bit tests and wide compares from AMD RDNA 2 ISA guide §12.4.
//! Literal results observe the scalar condition code (SCC) through a forward branch.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const FORMS: [(u32, &str); 6] = [
    (12, "s_bitcmp0_b32"),
    (13, "s_bitcmp1_b32"),
    (14, "s_bitcmp0_b64"),
    (15, "s_bitcmp1_b64"),
    (18, "s_cmp_eq_u64"),
    (19, "s_cmp_lg_u64"),
];
const SOURCE_REGISTERS: [(u32, u32); 2] = [(8, 10), (102, 104)];
const LANE_COUNT: usize = 35;
const SOPC_OFFSET: usize = 9 * 4;

// (value, raw bit index, selected bit)
const B32_ANCHORS: [(u32, u32, bool); 9] = [
    (0x8000_0001, 0, true),
    (0x8000_0001, 31, true),
    (0x8000_0001, 32, true),
    (0x8000_0001, 63, true),
    (0x8000_0001, u32::MAX, true),
    (0, 31, false),
    (0x7fff_ffff, 31, false),
    (0x0000_8000, 15, true),
    (0x0000_8000, 47, true),
];
const B64_LEFT: u64 = 0x8000_0002_0000_0001;
const B64_ANCHORS: [(u32, bool); 10] = [
    (0, true),
    (1, false),
    (31, false),
    (32, false),
    (33, true),
    (63, true),
    (64, true),
    (65, false),
    (127, true),
    (u32::MAX, true),
];
// (left register pair, right register pair, equality)
const WIDE_ANCHORS: [(u64, u64, bool); 6] = [
    (0, 0, true),
    (u64::MAX, u64::MAX, true),
    (0xffff_ffff_0000_0000, 0x0000_0000_ffff_ffff, false),
    (0x8000_0000_0000_0000, 0, false),
    (0x0000_0000_8000_0000, 0xffff_ffff_8000_0000, false),
    (u64::MAX, 0xffff_ffff_0000_0000, false),
];

fn scalar_move(register: u32, value: u32) -> [u32; 2] {
    [0xbe80_03ff | register << 16, value]
}

fn sopc(opcode: u32, left: u32, right: u32) -> u32 {
    0xbf00_0000 | opcode << 16 | right << 8 | left
}

fn observe_scc(mut code: Vec<u32>, predicate: u32, scc: bool) -> Vec<u8> {
    // Seed SCC to the opposite of the expected result with s_cmp_eq_u32.
    code.push(if scc { 0xbf06_8180 } else { 0xbf06_8080 });
    code.extend([
        predicate,
        0x7e04_0280, // v2 = 0
        0xbf84_0001, // s_cbranch_scc0 skips the next instruction
        0x7e04_0281, // v2 = 1
        0xe070_2000,
        0x8001_0200, // store v2 to the lane's output word
        0xbbfd_0000, // wait for the store
        0xbf81_0000, // s_endpgm
    ]);
    words(&code)
}

fn program(opcode: u32, registers: (u32, u32), values: (u64, u64), scc: bool) -> Vec<u8> {
    let (left, right) = registers;
    let (a, b) = values;
    let mut code = Vec::new();
    code.extend(scalar_move(left, a as u32));
    code.extend(scalar_move(left + 1, (a >> 32) as u32));
    code.extend(scalar_move(right, b as u32));
    code.extend(scalar_move(right + 1, (b >> 32) as u32));
    observe_scc(code, sopc(opcode, left, right), scc)
}

fn loaded_program(opcode: u32, scc: bool) -> Vec<u8> {
    let mut code = Vec::new();
    for register in 8..12 {
        code.extend(scalar_move(register, 0));
    }
    // Load both operand pairs from the synthetic input and make them visible.
    // llvm-mc for gfx1030: s_buffer_load_dwordx4 s[8:11], s[0:3], 0.
    code.extend([0xf428_0200, 0xfa00_0000, 0xbf8c_c07f]);
    observe_scc(code, sopc(opcode, 8, 10), scc)
}

const B32_UPPER_SENTINEL: u32 = 0x5a5a_0000;
const INDEX_HIGH_SENTINEL: u32 = 0x1357_9bdf;

fn loaded_case(
    opcode: u32,
    form: &'static str,
    family: &'static str,
    label: String,
    left: u64,
    right: u64,
    scc: bool,
) -> Case {
    let mut input = vec![0; LANE_COUNT];
    input[..4].copy_from_slice(&[
        left as u32,
        (left >> 32) as u32,
        right as u32,
        (right >> 32) as u32,
    ]);
    Case {
        form,
        family,
        label,
        code: loaded_program(opcode, scc),
        input,
        expected: vec![u32::from(scc); LANE_COUNT],
    }
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let mut add = |(opcode, form), values: (u64, u64), scc| {
        for registers in SOURCE_REGISTERS {
            cases.push(Case {
                form,
                family: "SOPC bit tests and wide compares",
                label: format!(
                    "{form}: {:#018x}, {:#018x}, s{} and s{}",
                    values.0, values.1, registers.0, registers.1
                ),
                code: program(opcode, registers, values, scc),
                input: vec![0; LANE_COUNT],
                expected: vec![u32::from(scc); LANE_COUNT],
            });
        }
        let (left, right) = values;
        let mut input = vec![0; LANE_COUNT];
        input[..4].copy_from_slice(&[
            left as u32,
            (left >> 32) as u32,
            right as u32,
            (right >> 32) as u32,
        ]);
        cases.push(Case {
            form,
            family: "SOPC loaded bit tests and wide compares",
            label: format!("{form}: loaded {left:#018x}, {right:#018x}"),
            code: loaded_program(opcode, scc),
            input,
            expected: vec![u32::from(scc); LANE_COUNT],
        });
    };
    for (value, index, bit) in B32_ANCHORS {
        let values = (0xa5a5_a5a5_0000_0000 | u64::from(value), u64::from(index));
        add(FORMS[0], values, !bit);
        add(FORMS[1], values, bit);
    }
    for (index, bit) in B64_ANCHORS {
        add(FORMS[2], (B64_LEFT, u64::from(index)), !bit);
        add(FORMS[3], (B64_LEFT, u64::from(index)), bit);
    }
    for (left, right, equal) in WIDE_ANCHORS {
        add(FORMS[4], (left, right), equal);
        add(FORMS[5], (left, right), !equal);
    }

    let anchor_count = cases.len();
    assert_eq!(anchor_count, 150, "existing anchor case count");

    // Runtime bit-test workloads: width 32/64 x bit index x 2 raw indices x 2 states x 2 forms.
    for bit in 0u32..32 {
        let onehot = 1u32 << bit;
        let complement = !onehot;
        for raw_index in [bit, bit | 0xa5a5_a580] {
            let index_pair = u64::from(raw_index) | (u64::from(INDEX_HIGH_SENTINEL) << 32);
            for selected in [false, true] {
                let low = if selected { onehot } else { complement };
                let left = u64::from(low) | (u64::from(B32_UPPER_SENTINEL) << 32);
                for (opcode, form, expect_selected) in
                    [(12, "s_bitcmp0_b32", false), (13, "s_bitcmp1_b32", true)]
                {
                    let scc = if expect_selected { selected } else { !selected };
                    cases.push(loaded_case(
                        opcode,
                        form,
                        "SOPC runtime B32 bit tests",
                        format!(
                            "{form}: bit={bit} raw={raw_index:#010x} selected={selected} left={left:#018x}"
                        ),
                        left,
                        index_pair,
                        scc,
                    ));
                }
            }
        }
    }
    let after_b32 = cases.len();
    assert_eq!(
        after_b32 - anchor_count,
        256,
        "B32 runtime bit-test case count"
    );

    for bit in 0u32..64 {
        let onehot = 1u64 << bit;
        let complement = !onehot;
        for raw_index in [bit, bit | 0xa5a5_a580] {
            let index_pair = u64::from(raw_index) | (u64::from(INDEX_HIGH_SENTINEL) << 32);
            for selected in [false, true] {
                let left = if selected { onehot } else { complement };
                for (opcode, form, expect_selected) in
                    [(14, "s_bitcmp0_b64", false), (15, "s_bitcmp1_b64", true)]
                {
                    let scc = if expect_selected { selected } else { !selected };
                    cases.push(loaded_case(
                        opcode,
                        form,
                        "SOPC runtime B64 bit tests",
                        format!(
                            "{form}: bit={bit} raw={raw_index:#010x} selected={selected} left={left:#018x}"
                        ),
                        left,
                        index_pair,
                        scc,
                    ));
                }
            }
        }
    }
    let after_b64 = cases.len();
    assert_eq!(
        after_b64 - after_b32,
        512,
        "B64 runtime bit-test case count"
    );

    // Wide compare workloads: left = base ^ onehot, right equal or that bit flipped.
    let base_left: u64 = 0x1234_fedc_0000_8000;
    for bit in 0u32..64 {
        let onehot = 1u64 << bit;
        let left = base_left ^ onehot;
        for (right, equal) in [(left, true), (left ^ onehot, false)] {
            for (opcode, form, expect_equal) in
                [(18, "s_cmp_eq_u64", true), (19, "s_cmp_lg_u64", false)]
            {
                let scc = if expect_equal { equal } else { !equal };
                cases.push(loaded_case(
                    opcode,
                    form,
                    "SOPC runtime wide compares",
                    format!(
                        "{form}: bit={bit} left={left:#018x} right={right:#018x} equal={equal}"
                    ),
                    left,
                    right,
                    scc,
                ));
            }
        }
    }
    let after_wide = cases.len();
    assert_eq!(
        after_wide - after_b64,
        256,
        "wide compare runtime case count"
    );
    assert_eq!(after_wide - anchor_count, 1024, "new runtime case count");

    cases
}

#[test]
fn sopc_bit_tests_and_wide_compares_match_literal_scc_results() {
    let cases = cases();
    let anchor_count = 150;
    let b32_runtime = 32 * 2 * 2 * 2;
    let b64_runtime = 64 * 2 * 2 * 2;
    let wide_runtime = 64 * 2 * 2;
    assert_eq!(b32_runtime + b64_runtime, 768);
    assert_eq!(wide_runtime, 256);
    assert_eq!(
        cases.len(),
        anchor_count + b32_runtime + b64_runtime + wide_runtime
    );
    assert_eq!(cases.len(), 1174);
    harness::check_reference(&cases).assert_none("compiler and reference SOPC cases");
    for case in &cases {
        let actual = independent_ref::execute(&case.code, &case.input)
            .unwrap_or_else(|error| panic!("{}: {error}", case.label));
        assert_eq!(actual, case.expected, "{}", case.label);
    }
}

#[test]
fn sopc_bit_tests_and_wide_compares_refuse_excluded_selectors() {
    for (opcode, form) in FORMS {
        let valid = program(opcode, SOURCE_REGISTERS[0], (0, 0), true);
        let mut rejected = Vec::new();
        for selector in [106, 126, 128, 255] {
            rejected.extend([(selector, 10), (8, selector)]);
        }
        if opcode >= 14 {
            rejected.extend([(9, 10), (105, 10)]);
        }
        if opcode >= 18 {
            rejected.extend([(8, 11), (8, 105)]);
        }
        for (left, right) in rejected {
            let mut code = valid[..SOPC_OFFSET].to_vec();
            code.extend(words(&[sopc(opcode, left, right)]));
            if left == 255 || right == 255 {
                code.extend(words(&[0x5a5a_a5a5]));
            }
            code.extend_from_slice(&valid[SOPC_OFFSET + 4..]);
            let label = format!("{form}: rejected selectors {left}, {right}");
            match compile(Architecture::Gfx1030, &code) {
                Err(CompileError::Decode(error)) => {
                    assert_eq!(error.offset, SOPC_OFFSET, "{label}")
                }
                other => panic!("{label}: expected a decode error, got {other:?}"),
            }
            let error = xenora_ref::execute(&code, &[0]).expect_err(&label);
            assert_eq!(error.offset, SOPC_OFFSET, "{label}");
            assert!(independent_ref::execute(&code, &[0]).is_err(), "{label}");
        }
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn sopc_bit_tests_and_wide_compares_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal SOPC cases");
    eprintln!("{} SOPC cases in {programs} Metal programs", cases.len());
}
