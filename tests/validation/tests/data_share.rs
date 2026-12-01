// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent per-lane expected values for the bounded Local Data Share
//! subset: `ds_write_b32`, `ds_write2_b32`, `ds_read_b32`, `ds_read2_b32`,
//! `ds_add_u32`, `ds_add_rtn_u32` and `s_barrier`.
//!
//! The expectations are derived only from the public AMD "RDNA 2" Instruction
//! Set Architecture Reference Guide: section 4.4 for LGKM_CNT, sections
//! 10.4.3 and 12.13 for the DS operations (including paired offsets), section
//! 3.6.1 for out-of-range behaviour, sections 4.3 and 12.5 for `s_barrier`,
//! and section 13.5.1 for the DS encoding. The compiler subset is
//! deliberately narrower: it accepts only accesses it can prove aligned and in
//! the 1024-byte synthetic allocation, and at most one outstanding returning
//! DS operation.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, Rejection, words};

const WAIT_VECTOR: u32 = 0xbf8c_3f70;
const WAIT_LGKM: u32 = 0xbf8c_c07f;
const BARRIER: u32 = 0xbf8a_0000;
const END: u32 = 0xbf81_0000;

/// ENCODING 0 in bit 31, OP 25-30, VDST 17-24, VSRC1 9-16, SRC0 0-8.
fn vop2(op: u32, dst: u32, src0: u32, vsrc1: u32) -> u32 {
    op << 25 | dst << 17 | vsrc1 << 9 | src0
}

const fn vgpr(n: u32) -> u32 {
    256 + n
}

/// `v_mov_b32 v<reg>, literal` for values outside the inline range.
fn vmov_literal(reg: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | reg << 17, value]
}

/// `v_mov_b32 v<reg>, value` for an inline integer in 0..=64.
fn vmov_inline(reg: u32, value: u32) -> u32 {
    assert!(value <= 64);
    0x7e00_0200 | reg << 17 | (128 + value)
}

fn vand(dst: u32, a: u32, b: u32) -> u32 {
    vop2(27, dst, vgpr(a), b)
}

fn vxor(dst: u32, a: u32, b: u32) -> u32 {
    vop2(29, dst, vgpr(a), b)
}

fn vadd_nc(dst: u32, a: u32, b: u32) -> u32 {
    vop2(37, dst, vgpr(a), b)
}

/// v1 = the lane's input word.
fn load_lane() -> [u32; 3] {
    [0xe030_2000, 0x8000_0100, WAIT_VECTOR]
}

/// Stores `register` as the lane's result.
fn finish(register: u32) -> [u32; 4] {
    [0xe070_2000, 0x8001_0000 | register << 8, 0xbbfd_0000, END]
}

/// A DS instruction word pair. OP is bits 18-25 of word zero; OFFSET0 and
/// OFFSET1 are its low bytes. Word one is ADDR, DATA0, DATA1, DST in bytes
/// 0, 1, 2 and 3 respectively (guide section 13.5.1).
fn ds(
    op: u32,
    offset0: u32,
    offset1: u32,
    addr: u32,
    data0: u32,
    data1: u32,
    dst: u32,
) -> [u32; 2] {
    [
        0xd800_0000 | op << 18 | offset1 << 8 | offset0,
        addr | data0 << 8 | data1 << 16 | dst << 24,
    ]
}

fn ds_write(addr: u32, data: u32, offset: u32) -> [u32; 2] {
    ds(13, offset, 0, addr, data, 0, 0)
}

fn ds_write2(addr: u32, data0: u32, data1: u32, offset0: u32, offset1: u32) -> [u32; 2] {
    ds(14, offset0, offset1, addr, data0, data1, 0)
}

fn ds_read(dst: u32, addr: u32, offset: u32) -> [u32; 2] {
    ds(54, offset, 0, addr, 0, 0, dst)
}

fn ds_read2(dst: u32, addr: u32, offset0: u32, offset1: u32) -> [u32; 2] {
    ds(55, offset0, offset1, addr, 0, 0, dst)
}

fn ds_add(addr: u32, data: u32, offset: u32) -> [u32; 2] {
    ds(0, offset, 0, addr, data, 0, 0)
}

fn ds_add_rtn(dst: u32, addr: u32, data: u32, offset: u32) -> [u32; 2] {
    ds(32, offset, 0, addr, data, 0, dst)
}

fn input(times: u32) -> Vec<u32> {
    (0..64).map(|lane| lane * times).collect()
}

fn case(
    family: &'static str,
    label: &str,
    code: Vec<u32>,
    input: Vec<u32>,
    expected: Vec<u32>,
) -> Case {
    Case {
        form: "data_share",
        family,
        label: label.to_string(),
        code: words(&code),
        input,
        expected,
    }
}

/// Writes input+1 at the lane's dword byte address, then reads the adjacent
/// dword address. Lanes are paired by bit two of the byte address.
fn round_trip(mask: u32) -> Vec<u32> {
    let mut code = Vec::new();
    code.extend(load_lane());
    code.extend(vmov_literal(3, mask));
    code.push(vand(2, 1, 3));
    code.push(vmov_inline(4, 1));
    code.push(vadd_nc(5, 1, 4));
    code.extend(ds_write(2, 5, 0));
    code.push(BARRIER);
    code.push(vmov_inline(6, 4));
    code.push(vxor(7, 2, 6));
    code.extend(ds_read(8, 7, 0));
    code.push(WAIT_LGKM);
    code.extend(finish(8));
    code
}

fn write2_read2() -> Vec<u32> {
    let mut code = Vec::new();
    code.extend(load_lane());
    code.extend(vmov_literal(3, 0x3f8));
    code.push(vand(2, 1, 3));
    code.push(vmov_inline(4, 1));
    code.push(vadd_nc(5, 1, 4));
    code.push(vmov_inline(6, 2));
    code.push(vadd_nc(7, 1, 6));
    code.extend(ds_write2(2, 5, 7, 0, 1));
    code.push(BARRIER);
    code.extend(ds_read2(8, 2, 0, 1));
    code.push(WAIT_LGKM);
    code.push(vadd_nc(10, 8, 9));
    code.extend(finish(10));
    code
}

fn byte_offset() -> Vec<u32> {
    let mut code = Vec::new();
    code.extend(load_lane());
    code.extend(vmov_literal(3, 0x3e0));
    code.push(vand(2, 1, 3));
    code.push(vmov_inline(4, 1));
    code.push(vadd_nc(5, 1, 4));
    code.extend(ds_write(2, 5, 16));
    code.push(BARRIER);
    code.extend(ds_read(8, 2, 16));
    code.push(WAIT_LGKM);
    code.extend(finish(8));
    code
}

fn write2_read2_equal_offsets() -> Vec<u32> {
    let mut code = Vec::new();
    code.extend(load_lane());
    code.extend(vmov_literal(3, 0x3f8));
    code.push(vand(2, 1, 3));
    code.push(vmov_inline(4, 1));
    code.push(vadd_nc(5, 1, 4));
    code.push(vmov_inline(6, 2));
    code.push(vadd_nc(7, 1, 6));
    code.extend(ds_write2(2, 5, 7, 1, 1));
    code.push(BARRIER);
    code.extend(ds_read2(8, 2, 1, 1));
    code.push(WAIT_LGKM);
    code.push(vadd_nc(10, 8, 9));
    code.extend(finish(10));
    code
}

fn out_of_range_write_dropped() -> Vec<u32> {
    let mut code = Vec::new();
    code.extend(vmov_literal(2, 1024));
    code.push(vmov_inline(4, 7));
    code.extend(ds_write(2, 4, 0));
    code.push(BARRIER);
    code.extend(ds_read(8, 2, 0));
    code.push(WAIT_LGKM);
    code.extend(finish(8));
    code
}

fn atomic_contended() -> Vec<u32> {
    let mut code = vec![vmov_inline(2, 0), vmov_inline(4, 1)];
    code.extend(ds_add(2, 4, 0));
    code.push(BARRIER);
    code.extend(ds_read(8, 2, 0));
    code.push(WAIT_LGKM);
    code.extend(finish(8));
    code
}

fn atomic_return(wait_between: bool) -> Vec<u32> {
    let mut code = Vec::new();
    code.extend(load_lane());
    code.extend(vmov_literal(3, 0x3fc));
    code.push(vand(2, 1, 3));
    code.push(vmov_inline(4, 1));
    code.push(vadd_nc(5, 1, 4));
    code.extend(ds_write(2, 5, 0));
    code.push(BARRIER);
    code.push(vmov_inline(6, 2));
    code.extend(ds_add_rtn(8, 2, 6, 0));
    if wait_between {
        code.push(WAIT_LGKM);
    }
    code.push(vmov_inline(7, 4));
    code.extend(ds_add_rtn(9, 2, 7, 0));
    code.push(WAIT_LGKM);
    code.push(vadd_nc(10, 8, 9));
    code.extend(finish(10));
    code
}

fn cases() -> Vec<Case> {
    let input4 = input(4);
    let adjacent: Vec<u32> = input4
        .iter()
        .map(|x| if x % 8 == 0 { x + 5 } else { x - 3 })
        .collect();
    let input8 = input(8);
    let input32 = input(32);
    vec![
        case(
            "ds write/read",
            "write then adjacent read across the wave",
            round_trip(0x3fc),
            input4.clone(),
            adjacent,
        ),
        case(
            "ds write2/read2",
            "scaled dword offsets write and read two words",
            write2_read2(),
            input8.clone(),
            input8.iter().map(|x| 2 * x + 3).collect(),
        ),
        case(
            "ds equal offsets",
            "equal write2 offsets store once and equal read2 offsets read it twice",
            write2_read2_equal_offsets(),
            input8.clone(),
            input8.iter().map(|x| 2 * x + 2).collect(),
        ),
        case(
            "ds byte offset",
            "unscaled byte offset 16 on write and read",
            byte_offset(),
            input32.clone(),
            input32.iter().map(|x| x + 1).collect(),
        ),
        case(
            "ds atomic add",
            "thirty-two lanes atomically add one to one word",
            atomic_contended(),
            vec![0; 64],
            vec![32; 64],
        ),
        case(
            "ds atomic return",
            "two returning adds publish old values in issue order",
            atomic_return(true),
            input4.clone(),
            input4.iter().map(|x| 2 * x + 4).collect(),
        ),
    ]
}

fn rejection(family: &'static str, label: &str, code: Vec<u32>, offset: usize) -> Rejection {
    Rejection {
        family,
        truncated: false,
        label: label.to_string(),
        code: words(&code),
        offset,
    }
}

fn rejections() -> Vec<Rejection> {
    let mut out = Vec::new();

    // The second returning DS operation is issued while the first one is still
    // outstanding. The bounded contract requires LGKM_CNT between them.
    let overlapping = atomic_return(false);
    let second_pair = ds_add_rtn(9, 2, 7, 0);
    let second = overlapping
        .windows(2)
        .position(|window| window == second_pair)
        .unwrap()
        * 4;
    out.push(rejection(
        "ds return hazards",
        "overlapping returning atomics",
        overlapping,
        second,
    ));

    // A use of the read destination before `s_waitcnt lgkmcnt(0)` is rejected
    // at the use, in both interpreters and in the compiler.
    let mut missing_wait = round_trip(0x3fc);
    let position = missing_wait
        .iter()
        .position(|&word| word == WAIT_LGKM)
        .unwrap();
    missing_wait.remove(position);
    let use_offset = missing_wait
        .iter()
        .position(|&word| word == 0xe070_2000)
        .unwrap()
        * 4;
    out.push(rejection(
        "ds return hazards",
        "read result used before lgkmcnt wait",
        missing_wait,
        use_offset,
    ));

    // A mask that does not prove dword alignment makes the first DS write
    // invalid. With the reference harness input [0, 1], lane one is misaligned
    // at the same program counter.
    let misaligned = round_trip(0x3fd);
    let ds_offset = misaligned
        .iter()
        .position(|&word| word & 0xfc00_0000 == 0xd800_0000)
        .unwrap()
        * 4;
    out.push(rejection(
        "ds address domain",
        "address is not provably dword-aligned",
        misaligned,
        ds_offset,
    ));
    out
}

#[test]
fn data_share_forms_match_the_guide_on_the_reference() {
    let cases = cases();
    harness::check_reference(&cases).assert_none("data-share reference cases");
    eprintln!("data_share: {} reference cases", cases.len());
}

#[test]
fn data_share_forms_match_the_guide_on_the_independent_interpreter() {
    for case in cases() {
        assert_eq!(
            independent_ref::execute(&case.code, &case.input).as_deref(),
            Ok(case.expected.as_slice()),
            "{}",
            case.label
        );
    }
}

#[test]
fn out_of_range_write_is_dropped_and_read_returns_zero_in_both_cpu_oracles() {
    let code = words(&out_of_range_write_dropped());
    let input = vec![0; 64];
    let expected = vec![0; 64];
    assert_eq!(xenora_ref::execute(&code, &input), Ok(expected.clone()));
    assert_eq!(independent_ref::execute(&code, &input), Ok(expected));
    assert!(xenora_shader::compile(xenora_shader::Architecture::Gfx1030, &code).is_err());
}

#[test]
fn invalid_data_share_programs_are_rejected() {
    let mut rejections = rejections();
    // The barriers themselves require full Wave32 EXEC.
    rejections.push(rejection(
        "ds barrier",
        "barrier with empty EXEC",
        vec![0xbefe_0380, BARRIER, END],
        4,
    ));
    // Both orders of overlapping vector load and DS return must be rejected
    // before either can publish to the destination register.
    let mut first = vec![vmov_inline(2, 0), 0xe030_2000, 0x8000_0100];
    first.extend(ds_read(1, 2, 0));
    first.extend([WAIT_VECTOR, WAIT_LGKM]);
    first.extend(finish(1));
    rejections.push(rejection(
        "ds return hazards",
        "DS read overlaps a pending vector load",
        first,
        12,
    ));
    let mut second = vec![vmov_inline(2, 0)];
    second.extend(ds_read(1, 2, 0));
    second.extend([0xe030_2000, 0x8000_0100, WAIT_VECTOR, WAIT_LGKM]);
    second.extend(finish(1));
    rejections.push(rejection(
        "ds return hazards",
        "vector load overlaps a pending DS read",
        second,
        12,
    ));
    for rejection in &rejections {
        // Keep ordinary-write addresses disjoint so the later hazard witness
        // reaches its intended offset. The misalignment control intentionally
        // uses an unaligned second input.
        let input = if rejection.label == "address is not provably dword-aligned" {
            [0, 1]
        } else {
            [0, 4]
        };
        let error = xenora_shader::compile(xenora_shader::Architecture::Gfx1030, &rejection.code)
            .unwrap_err();
        let (offset, truncated) = match error {
            xenora_shader::CompileError::Verify { offset, .. } => (offset, false),
            xenora_shader::CompileError::Decode(error) => (
                error.offset,
                format!("{:?}", error.kind).starts_with("Truncated "),
            ),
            other => panic!("{}: {other:?}", rejection.label),
        };
        assert_eq!(offset, rejection.offset, "{}: compiler", rejection.label);
        assert_eq!(
            truncated, rejection.truncated,
            "{}: compiler truncation",
            rejection.label
        );
        let reference = xenora_ref::execute(&rejection.code, &input).unwrap_err();
        assert_eq!(
            reference.offset, rejection.offset,
            "{}: reference {reference:?}",
            rejection.label
        );
        assert_eq!(
            reference.detail.starts_with("truncated"),
            rejection.truncated,
            "{}: reference truncation",
            rejection.label
        );
        let independent = independent_ref::execute(&rejection.code, &input).unwrap_err();
        assert!(
            independent.starts_with(&format!("{:#x}:", rejection.offset)),
            "{}: independent {independent}",
            rejection.label
        );
    }
    eprintln!("data_share: {} rejections", rejections.len());
}

#[test]
fn highest_return_registers_are_valid_and_equal_offsets_read_once() {
    let input = [0, 4];
    let mut scalar = vec![vmov_inline(2, 0)];
    scalar.extend(ds_read(255, 2, 0));
    scalar.push(WAIT_LGKM);
    scalar.extend(finish(255));
    let mut pair = vec![vmov_inline(2, 0)];
    pair.extend(ds_read2(254, 2, 0, 0));
    pair.push(WAIT_LGKM);
    pair.push(vadd_nc(3, 254, 255));
    pair.extend(finish(3));
    for code in [&scalar, &pair] {
        let code = words(code);
        let compiled = xenora_shader::compile(xenora_shader::Architecture::Gfx1030, &code).unwrap();
        assert_eq!(
            compiled
                .msl
                .matches("atomic_load_explicit(&xenora_lds[")
                .count(),
            1
        );
        assert_eq!(xenora_ref::execute(&code, &input), Ok(vec![0, 0]));
        assert_eq!(independent_ref::execute(&code, &input), Ok(vec![0, 0]));
    }
}

#[test]
fn carry_masks_cannot_recompute_data_share_values() {
    // LLVM gfx1030 assembled both encodings of v_add_co_ci_u32 v3,
    // vcc_lo, v8, v1, vcc_lo. The carry-mask emitter recomputes per-lane
    // operands; re-reading an LDS value in that expression is unsupported.
    for carry in [&[0x5006_0308_u32][..], &[0xd528_6a03, 0x01aa_0308][..]] {
        let mut code = load_lane().to_vec();
        code.extend([vmov_inline(2, 0), 0xbeea_0380]); // s_mov_b32 vcc_lo, 0
        code.extend(ds_read(8, 2, 0));
        code.push(WAIT_LGKM);
        let offset = code.len() * 4;
        code.extend(carry);
        code.extend(finish(3));
        let error = xenora_shader::compile(xenora_shader::Architecture::Gfx1030, &words(&code))
            .unwrap_err();
        assert!(
            matches!(error, xenora_shader::CompileError::Verify { offset: rejected, reason: "vector carry after data-share memory is outside the bounded subset" } if rejected == offset)
        );
    }
}

#[test]
fn equal_write2_offsets_do_not_read_unused_data1() {
    let mut code = vec![vmov_inline(2, 0), vmov_inline(3, 7)];
    code.extend(ds_write2(2, 3, 99, 0, 0)); // v99 is uninitialized, and unused.
    code.push(BARRIER);
    code.extend(ds_read(4, 2, 0));
    code.push(WAIT_LGKM);
    code.extend(finish(4));
    let code = words(&code);
    assert!(xenora_shader::compile(xenora_shader::Architecture::Gfx1030, &code).is_ok());
    assert_eq!(xenora_ref::execute(&code, &[0]), Ok(vec![7]));
    assert_eq!(independent_ref::execute(&code, &[0]), Ok(vec![7]));
}

#[test]
fn overlapping_ordinary_writes_are_outside_the_deterministic_oracle_domain() {
    for (code, input) in [(round_trip(0x3fc), [0, 1]), (write2_read2(), [0, 4])] {
        let offset = code
            .iter()
            .position(|word| matches!(*word >> 18 & 0xff, 13 | 14) && *word >> 26 == 0b110110)
            .unwrap()
            * 4;
        let code = words(&code);
        let compiled = xenora_shader::compile(xenora_shader::Architecture::Gfx1030, &code).unwrap();
        // Even outside the deterministic input domain, generated Metal does
        // not use a non-atomic threadgroup store.
        assert!(
            compiled
                .msl
                .contains("threadgroup atomic_uint xenora_lds[4096]")
        );
        let reference = xenora_ref::execute(&code, &input).unwrap_err();
        assert_eq!(reference.offset, offset);
        assert_eq!(reference.detail, "overlapping ordinary data-share writes");
        let independent = independent_ref::execute(&code, &input).unwrap_err();
        assert!(independent.starts_with(&format!(
            "{offset:#x}: overlapping ordinary data-share writes"
        )));
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn data_share_pipeline_enforces_the_backing_partition_limit() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let code = words(&atomic_contended());
    let compiled = xenora_shader::compile(xenora_shader::Architecture::Gfx1030, &code).unwrap();
    let metal = xenora_metal::NativeCompute::new().unwrap();
    let limit = metal
        .max_group_width(&compiled.msl, xenora_shader::ENTRY_POINT)
        .unwrap();
    assert!(
        (32..=512).contains(&limit),
        "pipeline reports width {limit}"
    );
    let error = metal
        .run_words_with_group_width(&compiled.msl, xenora_shader::ENTRY_POINT, &[0; 64], 513)
        .unwrap_err();
    assert_eq!(error.operation, "threadgroup width");
    let default = metal
        .run_words(&compiled.msl, xenora_shader::ENTRY_POINT, &[0; 64])
        .unwrap();
    assert_eq!(default, vec![32; 64]);
    let width = limit / 32 * 32;
    let edge = metal
        .run_words_with_group_width(
            &compiled.msl,
            xenora_shader::ENTRY_POINT,
            &vec![0; width],
            width,
        )
        .unwrap();
    assert_eq!(edge.output, vec![32; width]);
    eprintln!("data_share: pipeline width limit {limit}, tested {width} active threads");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn data_share_forms_match_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("data-share Metal cases");
    eprintln!(
        "data_share: {} Metal cases in {programs} programs",
        cases.len()
    );
}
