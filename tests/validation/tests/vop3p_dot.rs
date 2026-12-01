// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent Wave32 checks for the six VOP3P integer dot-product forms of
//! AMD RDNA 2 ISA guide §12.10 (printed pages 164-165), encoded per §13.3.6.
//! The expectations are transcribed from the printed pseudocode: two, four or
//! eight pairwise lane products of S0 and S1, summed with the 32-bit
//! accumulator S2 and reduced modulo 2^32. Nothing here imports the production
//! decoder, the semantic registry or `xenora-ref`'s dot evaluation.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, compile};

/// VOP3P opcode, mnemonic, lane width, lane count and signedness of each form.
const FORMS: [(u32, &str, u32, u32, bool); 6] = [
    (20, "v_dot2_i32_i16", 16, 2, true),
    (21, "v_dot2_u32_u16", 16, 2, false),
    (22, "v_dot4_i32_i8", 8, 4, true),
    (23, "v_dot4_u32_u8", 8, 4, false),
    (24, "v_dot8_i32_i4", 4, 8, true),
    (25, "v_dot8_u32_u4", 4, 8, false),
];

/// Lane source dwords mixing all-ones, sign boundaries, per-byte and per-nibble
/// extremes and ordinary patterns.
const EDGE: [u32; 16] = [
    0x0000_0000,
    0xffff_ffff,
    0x8000_7fff,
    0x7fff_8000,
    0x8080_8080,
    0x7f7f_7f7f,
    0x1234_abcd,
    0xabcd_1234,
    0x0000_ffff,
    0xffff_0000,
    0x0f00_f00f,
    0xf000_0f00,
    0x0001_0002,
    0xffff_fffe,
    0x5555_aaaa,
    0xaaaa_aaaa,
];

fn vgpr(index: u32) -> u32 {
    256 + index
}

/// VOP3P three-source form with the default element-wise encoding fields:
/// VDST[7:0], the modifier byte 0x40, OP[6:0], three VGPR selectors and
/// OP_SEL_HI 1 on both lane sources with NEG clear.
fn packed3(op: u32, dst: u32, src0: u32, src1: u32, src2: u32) -> [u32; 2] {
    [
        0xcc00_4000 | op << 16 | dst,
        vgpr(src0) | vgpr(src1) << 9 | vgpr(src2) << 18 | 3 << 27,
    ]
}

/// v_mov_b32_e32 vDST, one literal word.
fn vmov(dst: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | dst << 17, value]
}

/// Load the lane word into v1, run the setup and dot words, and store v2.
fn program(setup: &[[u32; 2]], alu: [u32; 2]) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    for instruction in setup {
        code.extend_from_slice(instruction);
    }
    code.extend_from_slice(&alu);
    code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
    words(&code)
}

/// Guide 12.10 dot product: the exact sum of the lane products plus the
/// accumulator, taken modulo 2^32. Signed lanes are two's-complement.
fn expected_dot(op: u32, first: u32, second: u32, third: u32) -> u32 {
    let (_, _, lane_bits, lanes, signed) = FORMS
        .iter()
        .copied()
        .find(|form| form.0 == op)
        .expect("the test only uses the six dot forms");
    let mask = (1u32 << lane_bits) - 1;
    let sign = 1u32 << (lane_bits - 1);
    let lane = |word: u32, index: u32| {
        let bits = (word >> (lane_bits * index)) & mask;
        if signed {
            // Two's complement: a lane with the sign bit set is value - 2^bits.
            i64::from(bits) - i64::from(bits & sign) * 2
        } else {
            i64::from(bits)
        }
    };
    let mut sum = i64::from(third);
    for index in 0..lanes {
        sum += lane(first, index) * lane(second, index);
    }
    sum.rem_euclid(1_i64 << 32) as u32
}

fn case(
    form: &'static str,
    label: String,
    setup: &[[u32; 2]],
    alu: [u32; 2],
    input: Vec<u32>,
    expected: Vec<u32>,
) -> Case {
    Case {
        form,
        family: "vop3p dot",
        label,
        code: program(setup, alu),
        input,
        expected,
    }
}

fn all_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let first = 0x3c01_b2a1;
    let second = 0x8001_7fff;
    for (op, name, ..) in FORMS {
        let setup = [vmov(3, first), vmov(4, second)];
        let alu = packed3(op, 2, 1, 3, 4);
        let expected: Vec<u32> = EDGE
            .iter()
            .map(|&lane| expected_dot(op, lane, first, second))
            .collect();
        cases.push(case(
            name,
            format!("{name} v1, {first:#x}, {second:#x}"),
            &setup,
            alu,
            EDGE.to_vec(),
            expected,
        ));

        // The lane word in the second lane operand.
        let alu = packed3(op, 2, 3, 1, 4);
        let expected: Vec<u32> = EDGE
            .iter()
            .map(|&lane| expected_dot(op, first, lane, second))
            .collect();
        cases.push(case(
            name,
            format!("{name} {first:#x}, v1, {second:#x}"),
            &setup,
            alu,
            EDGE.to_vec(),
            expected,
        ));

        // The lane word as the 32-bit accumulator.
        let alu = packed3(op, 2, 3, 4, 1);
        let expected: Vec<u32> = EDGE
            .iter()
            .map(|&lane| expected_dot(op, first, second, lane))
            .collect();
        cases.push(case(
            name,
            format!("{name} {first:#x}, {second:#x}, v1"),
            &setup,
            alu,
            EDGE.to_vec(),
            expected,
        ));

        // Entirely packed constants, including sign and nibble/byte extremes.
        let left = 0x8080_7f7f;
        let right = 0x7f7f_8080;
        let accumulator = 0xffff_0001;
        let setup = [vmov(3, left), vmov(4, right), vmov(5, accumulator)];
        let uniform = expected_dot(op, left, right, accumulator);
        cases.push(case(
            name,
            format!("{name} {left:#x}, {right:#x}, {accumulator:#x}"),
            &setup,
            packed3(op, 2, 3, 4, 5),
            vec![0; 16],
            vec![uniform; 16],
        ));

        // The same lane word in every operand exercises self-products.
        let alu = packed3(op, 2, 1, 1, 1);
        let expected: Vec<u32> = EDGE
            .iter()
            .map(|&lane| expected_dot(op, lane, lane, lane))
            .collect();
        cases.push(case(
            name,
            format!("{name} v1, v1, v1"),
            &[],
            alu,
            EDGE.to_vec(),
            expected,
        ));
    }
    cases
}

fn failures(
    cases: &[Case],
    execute: impl Fn(&[u8], &[u32]) -> Result<Vec<u32>, String>,
) -> Vec<String> {
    cases
        .iter()
        .filter_map(|case| {
            let output = execute(&case.code, &case.input);
            (output.as_deref().ok() != Some(case.expected.as_slice()))
                .then(|| format!("  {}: {output:?}, expected {:?}", case.label, case.expected))
        })
        .collect()
}

fn check_cpu_interpreters(cases: &[Case]) {
    let failed = failures(cases, |code, input| {
        xenora_ref::execute(code, input).map_err(|error| format!("{error:?}"))
    });
    assert!(
        failed.is_empty(),
        "reference disagrees:\n{}",
        failed.join("\n")
    );
    let failed = failures(cases, independent_ref::execute);
    assert!(
        failed.is_empty(),
        "independent interpreter disagrees:\n{}",
        failed.join("\n")
    );
}

#[test]
fn packed_dot_forms_match_the_guide_on_both_cpu_interpreters() {
    let cases = all_cases();
    assert_eq!(cases.len(), 6 * 5);
    check_cpu_interpreters(&cases);
    eprintln!("vop3p_dot: {} CPU cases per interpreter", cases.len());
}

#[test]
fn compiler_accepts_the_packed_dot_domain() {
    for case in all_cases() {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
    }
}

fn assert_rejected(code: &[u8], offset: usize, label: &str) {
    let compiler = compile(Architecture::Gfx1030, code).expect_err(label);
    let compiler_offset = match &compiler {
        xenora_shader::CompileError::Verify { offset: at, .. } => *at,
        xenora_shader::CompileError::Decode(error) => error.offset,
        other => panic!("{label}: unexpected compiler error {other:?}"),
    };
    assert_eq!(compiler_offset, offset, "{label}: compiler {compiler:?}");
    let error = xenora_ref::execute(code, &[0, 1]).expect_err(label);
    assert_eq!(error.offset, offset, "{label}: reference {error:?}");
    let error = independent_ref::execute(code, &[0, 1]).expect_err(label);
    assert!(
        error.starts_with(&format!("{offset:#x}:")),
        "{label}: independent {error}"
    );
}

#[test]
fn unsupported_packed_dot_encodings_are_refused() {
    let setup = [vmov(3, 0x3c01_b2a1), vmov(4, 0x8001_7fff)];
    let offset = 12 + setup.len() * 8;
    let mut count = 0;
    let mut reject = |label: String, alu: [u32; 2]| {
        assert_rejected(&program(&setup, alu), offset, &label);
        count += 1;
    };
    let base = packed3(20, 2, 1, 3, 4);
    // NEG_HI, OP_SEL, OP_SEL_HI2 and CLAMP in the first word.
    for bit in 8..16 {
        reject(
            format!("first-word modifier bit {bit}"),
            [base[0] ^ 1 << bit, base[1]],
        );
    }
    // OP_SEL_HI (27-28) must be 1 on both lane sources; NEG (29-31) clear.
    for bits in [0u32, 1, 2, 4, 8, 16] {
        reject(
            format!("OP_SEL_HI/NEG value {bits:#x}"),
            [base[0], (base[1] & !(0x1f << 27)) | bits << 27],
        );
    }
    // Every source must be a VGPR.
    for (shift, name) in [(0, "SRC0"), (9, "SRC1"), (18, "SRC2")] {
        for selector in [0, 8, 106, 128, 160, 240, 255] {
            reject(
                format!("{name} selector {selector}"),
                [base[0], (base[1] & !(0x1ff << shift)) | selector << shift],
            );
        }
    }
    // Opcodes outside the integer dot batch: FP16 packed forms, dot2 f32 and
    // the MIX forms are not part of this batch.
    for opcode in [19u32, 26, 33, 34] {
        reject(
            format!("opcode {opcode}"),
            [base[0] & !(0x7f << 16) | opcode << 16, base[1]],
        );
    }
    assert_eq!(count, 8 + 6 + 21 + 4);
    eprintln!("vop3p_dot: {count} controlled rejections");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn packed_dot_forms_match_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = all_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3p_dot: {} Metal cases in {programs} programs",
        cases.len()
    );
}
