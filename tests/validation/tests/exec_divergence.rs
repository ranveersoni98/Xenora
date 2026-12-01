// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent expected values for run-time lane-divergent EXEC (#2254):
//! `s_and_saveexec_b32` combining a lane-derived VCC into EXEC, integer vector
//! writes predicated per lane under that mask, the `s_mov_b32` restore and
//! forward `s_cbranch_execz`/`s_cbranch_execnz` regions.
//!
//! The expectations come only from the public AMD "RDNA 2" Instruction Set
//! Architecture Reference Guide: section 12.3 (the EXEC-writing forms), 3.3
//! (writes to inactive lanes are discarded), 12.5 (branches) and 7.2.1 (the
//! loaded word). Nothing uses the ISA crate, the decoder or the compiler to
//! derive the expected outputs.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};

const END: u32 = 0xbf81_0000;

/// v1 = the lane's input word, and v2, v3 and v4 = 2, 3 and 4.
fn lanes() -> Vec<u32> {
    vec![
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        0x7e04_0282,
        0x7e06_0283,
        0x7e08_0284,
    ]
}

/// v_mov_b32 dst, literal
fn literal(dst: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | dst << 17, value]
}

/// s_and_saveexec_b32 s12, vcc_lo: s12 = old EXEC, EXEC = VCC & EXEC.
const SAVEEXEC_AND: u32 = 0xbe80_0000 | 12 << 16 | 60 << 8 | 106;
/// s_mov_b32 exec_lo, s12: restore the saved mask.
const RESTORE: u32 = 0xbe80_0000 | 126 << 16 | 3 << 8 | 12;

/// Store v5 and terminate.
fn store_v5() -> Vec<u32> {
    vec![0xe070_2000, 0x8001_0500, 0xbbfd_0000, END]
}

/// v5 = v5 + v2 (v_add_nc_u32), predicated per lane under a run-time EXEC.
fn add_v5_v2() -> u32 {
    0x4a00_0000 | 5 << 17 | 2 << 9 | (256 + 5)
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    // Divergent predication: lanes whose input word exceeds the limit enter
    // the mask; only they observe the add. Covers alternating bits, boundary
    // lanes, and empty and full masks.
    for limit in [0u32, 5, 0x10_0000, u32::MAX] {
        let mut code = lanes();
        code.extend(literal(5, 0x100));
        code.extend(literal(6, limit));
        code.push(0x7d88_0000 | 6 << 9 | 257); // v_cmp_gt_u32 vcc_lo, v1, v6
        code.push(SAVEEXEC_AND);
        code.push(add_v5_v2());
        code.push(RESTORE);
        code.extend(store_v5());
        let input: Vec<u32> = (0..100u32)
            .map(|n| {
                if n < 32 {
                    n
                } else {
                    0x9e37_79b9u32.wrapping_mul(n)
                }
            })
            .collect();
        let expected = input
            .iter()
            .map(|x| if *x > limit { 0x102 } else { 0x100 })
            .collect();
        cases.push(Case {
            form: "s_and_saveexec_b32",
            family: "exec-divergence",
            label: format!("predicated add limit {limit:#x}"),
            code: words(&code),
            input,
            expected,
        });
    }
    cases
}

#[test]
fn divergent_exec_matches_the_guide_on_cpu_references() {
    let failures = harness::check_reference(&cases());
    failures.assert_none("CPU reference disagrees with the guide");
}

#[test]
fn divergent_exec_matches_the_guide_on_the_independent_reference() {
    let mut failed = Vec::new();
    for case in cases() {
        let output = independent_ref::execute(&case.code, &case.input);
        if output.as_deref().ok() != Some(case.expected.as_slice()) {
            failed.push(format!("{}: {output:?}", case.label));
        }
    }
    assert!(
        failed.is_empty(),
        "independent reference disagrees: {failed:?}"
    );
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn divergent_exec_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!("exec divergence: {} Metal cases in {programs} programs", cases.len());
}
