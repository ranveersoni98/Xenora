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
    // Run-time EXEC branches: the mask produced lane by lane is moved into
    // EXEC, and the region writes are both wave-selected by the branch and
    // lane-predicated by the mask. v5 = v2 + v3 + v4 is stored after the
    // restore, so every lane reports the merge of the two effects.
    const EXECZ: u32 = 8;
    const EXECNZ: u32 = 9;
    let add = |dst: u32, a: u32, b: u32| 0x4a00_0000u32 | dst << 17 | b << 9 | (256 + a);
    for (opcode, branch_name) in [(EXECZ, "execz"), (EXECNZ, "execnz")] {
        for limit in [0u32, 5, 0x10_0000, u32::MAX] {
            let mut code = lanes();
            code.extend(literal(6, limit));
            code.push(0x7d88_0000 | 6 << 9 | 257); // v_cmp_gt_u32 vcc_lo, v1, v6
            code.push(SAVEEXEC_AND);
            // Region: if the branch is not taken, in-mask lanes set v2 = 0x1111
            // and xor v3 with their input word.
            let mut then: Vec<u32> = literal(2, 0x1111).to_vec();
            then.push(0x3a00_0000 | 3 << 17 | 1 << 9 | (256 + 3)); // v3 ^= v1
            code.push(0xbf80_0000 | opcode << 16 | u32::try_from(then.len()).unwrap());
            code.extend(&then);
            code.push(RESTORE);
            code.extend([add(5, 2, 3), add(5, 5, 4)]);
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
                .chunks(32)
                .flat_map(|wave| {
                    // execz jumps over the region when EXEC is zero, execnz when
                    // it is nonzero. The lanes inside the mask still predicate
                    // every write of the fall-through path. Note the execnz
                    // shape is structurally vacuous for vector writes: its
                    // fall-through requires EXEC zero, so no lane can be in the
                    // mask. Those cases still pin the decode, the polarity of
                    // the join and the per-wave uniform selection.
                    let any = wave.iter().any(|x| *x > limit);
                    let region_runs = if opcode == EXECZ { any } else { !any };
                    wave.iter().map(move |x| {
                        if region_runs && *x > limit {
                            0x1111u32.wrapping_add(3 ^ x).wrapping_add(4)
                        } else {
                            2 + 3 + 4
                        }
                    })
                })
                .collect();
            cases.push(Case {
                form: "s_cbranch_execz",
                family: "exec-divergence",
                label: format!("{branch_name} region limit {limit:#x}"),
                code: words(&code),
                input,
                expected,
            });
        }
    }
    // Lane-mask production under a run-time EXEC: inactive lanes contribute
    // zero to the second compare (guide 3.9), so vcc2 bit n is
    // (input_n > limit1) & (input_n < limit2). The chained saveexec then
    // predicates the second add on the intersection of the two masks.
    const SAVEEXEC_AND_S13: u32 = 0xbe80_0000 | 13 << 16 | 60 << 8 | 106;
    let add = |dst: u32, a: u32, b: u32| 0x4a00_0000u32 | dst << 17 | b << 9 | (256 + a);
    for (limit1, limit2) in [(0u32, 8u32), (5, 20), (0x10_0000, u32::MAX)] {
        let mut code = lanes();
        code.extend(literal(5, 0x100));
        code.extend(literal(6, limit1));
        code.extend(literal(7, limit2));
        code.push(0x7d88_0000 | 6 << 9 | 257); // v_cmp_gt_u32 vcc_lo, v1, v6
        code.push(SAVEEXEC_AND); // exec = (input > limit1), s12 = full
        // Under the run-time mask: vcc = limit2 > input, inactive lanes zero.
        code.push(0x7d88_0000 | 1 << 9 | (256 + 7)); // v_cmp_gt_u32 vcc_lo, v7, v1
        code.push(add(5, 5, 2)); // predicated by mask1: in-mask lanes +2
        code.push(SAVEEXEC_AND_S13); // exec = mask1 & mask2, s13 = mask1
        code.push(add(5, 5, 3)); // predicated by the intersection: +3
        code.push(RESTORE); // exec = full again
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
            .map(|x| {
                let in1 = *x > limit1;
                let in2 = in1 && limit2 > *x;
                0x100 + if in1 { 2 } else { 0 } + if in2 { 3 } else { 0 }
            })
            .collect();
        cases.push(Case {
            form: "v_cmp_gt_u32",
            family: "exec-divergence",
            label: format!("compare under runtime exec {limit1:#x}/{limit2:#x}"),
            code: words(&code),
            input,
            expected,
        });
    }
    // s_or_saveexec_b32 and s_xor_saveexec_b32 compose a lane-derived mask
    // with the current EXEC. The guide defines compare results as
    // VCC[n] = EXEC[n] & test(n), so a mask produced under a narrowed EXEC
    // is always a subset of it: or-saveexec then leaves EXEC unchanged
    // (widening requires a mask saved in a scalar register), while
    // xor-saveexec subtracts the overlapping lanes — EXEC becomes
    // mask1 & ~mask2 for the lanes active in mask1.
    let bit_or: fn(bool, bool) -> bool = |a, b| a | b;
    let bit_xor: fn(bool, bool) -> bool = |a, b| a ^ b;
    for (saveexec_op, form, combine) in [
        (61u32, "s_or_saveexec_b32", bit_or),
        (62u32, "s_xor_saveexec_b32", bit_xor),
    ] {
        for (limit1, limit2) in [(8u32, 20u32), (16, 28)] {
            let mut code = lanes();
            code.extend(literal(5, 0x100));
            code.extend(literal(6, limit1));
            code.extend(literal(7, limit2));
            code.push(0x7d88_0000 | 6 << 9 | 257); // v_cmp_gt_u32 vcc_lo, v1, v6
            // s_and_saveexec_b32 s12, vcc_lo: EXEC = mask1, s12 = full mask.
            code.push(0xbe80_0000 | 12 << 16 | 60 << 8 | 106);
            code.push(0x7d82_0000 | 7 << 9 | 257); // v_cmp_lt_u32 vcc_lo, v1, v7
            // s_<op>_saveexec_b32 s13, vcc_lo: EXEC = mask2 op EXEC.
            code.push(0xbe80_0000 | 13 << 16 | saveexec_op << 8 | 106);
            code.push(add_v5_v2());
            code.push(RESTORE); // back to the full mask saved in s12
            code.extend(store_v5());
            let input: Vec<u32> = (0..32u32).collect();
            let expected = input
                .iter()
                .map(|&v1| {
                    let mask1 = v1 > limit1;
                    // VCC[n] = EXEC[n] & test(n): the second compare is
                    // confined to the lanes active in mask1.
                    let vcc = mask1 & (v1 < limit2);
                    if combine(mask1, vcc) { 0x102 } else { 0x100 }
                })
                .collect();
            cases.push(Case {
                form,
                family: "exec-divergence",
                label: format!("saveexec op {saveexec_op} limits {limit1}/{limit2}"),
                code: words(&code),
                input,
                expected,
            });
        }
    }

    {
        let mut code = lanes();
        code.extend(literal(5, 0));
        code.extend(literal(6, 1));
        code.extend(literal(7, 10));
        code.extend([
            0x7d88_0d01, // input > 1
            SAVEEXEC_AND,
            0x7d82_0f01, // input < 10 under current EXEC
            SAVEEXEC_AND_S13,
            0x7e0a_0287, // v_mov_b32 v5, 7
            0xbefe_030d, // s_mov_b32 exec_lo, s13 (saved run-time mask)
            add_v5_v2(),
            RESTORE,
        ]);
        code.extend(store_v5());
        let input: Vec<u32> = (0..40).collect();
        let expected = input
            .iter()
            .map(|value| {
                if *value <= 1 {
                    0
                } else if *value < 10 {
                    9
                } else {
                    2
                }
            })
            .collect();
        cases.push(Case {
            form: "s_mov_b32",
            family: "exec-divergence",
            label: "restore saved run-time mask".into(),
            code: words(&code),
            input,
            expected,
        });
    }

    // A predicated write whose active and inactive values are both constants
    // is still lane-dependent. Read the subsequent comparison's whole mask
    // back on each lane to catch any accidental per-thread uniformity.
    {
        let mut code = lanes();
        code.extend(literal(5, 0));
        code.extend(literal(6, 1));
        code.extend(literal(7, 1));
        code.extend([
            0x7d88_0d01, // v_cmp_gt_u32 vcc_lo, v1, v6
            SAVEEXEC_AND,
            0x7e0a_0281, // v_mov_b32 v5, 1
            RESTORE,
            0x7d84_0f05, // v_cmp_eq_u32 vcc_lo, v5, v7
            0x7e0a_026a, // v_mov_b32 v5, vcc_lo
        ]);
        code.extend(store_v5());
        let input: Vec<u32> = (0..39).map(|n| n % 3).collect();
        let expected = input
            .chunks(32)
            .flat_map(|wave| {
                let mask = wave.iter().enumerate().fold(0_u32, |mask, (lane, value)| {
                    mask | (u32::from(*value > 1) << lane)
                });
                std::iter::repeat_n(mask, wave.len())
            })
            .collect();
        cases.push(Case {
            form: "dynamic merge",
            family: "exec-divergence",
            label: "comparison of predicated constants".into(),
            code: words(&code),
            input,
            expected,
        });
    }

    // Carry-out is gated by EXEC, even if the arithmetic would overflow on
    // an inactive lane. Return the whole carry mask to every present lane.
    {
        let mut code = lanes();
        code.extend(literal(5, 0));
        code.extend(literal(6, 0));
        code.extend([
            0x7d88_0d01,
            SAVEEXEC_AND,
            0xbeea_0380, // s_mov_b32 vcc_lo, 0
            0x500a_0501, // v_add_co_ci_u32 v5, vcc_lo, v1, v2, vcc_lo
            RESTORE,
            0x7e0a_026a,
        ]);
        code.extend(store_v5());
        let input: Vec<u32> = (0..35)
            .map(|lane| match lane % 4 {
                0 => 0,
                1 => u32::MAX,
                2 => u32::MAX - 1,
                _ => 17,
            })
            .collect();
        let expected = input
            .chunks(32)
            .flat_map(|wave| {
                let mask = wave.iter().enumerate().fold(0_u32, |mask, (lane, value)| {
                    mask | (u32::from(*value != 0 && value.checked_add(2).is_none()) << lane)
                });
                std::iter::repeat_n(mask, wave.len())
            })
            .collect();
        cases.push(Case {
            form: "dynamic carry",
            family: "exec-divergence",
            label: "carry mask under run-time EXEC".into(),
            code: words(&code),
            input,
            expected,
        });
    }

    {
        let input = vec![0, 17, u32::MAX];
        cases.push(Case {
            form: "s_cbranch_execnz",
            family: "exec-divergence",
            label: "assembled static execnz fixture".into(),
            code: include_bytes!("../../../fixtures/rdna2/sopp-execnz.bin").to_vec(),
            expected: input.clone(),
            input,
        });
    }

    // Compile-time bounded loops: a scalar countdown controls backward
    // branches unrolled statically by the lifter. s20 = trips, and each
    // iteration adds v2 to v5 before decrementing; s_cmpk_lg_u32 sets SCC
    // while the counter is nonzero and s_cbranch_scc1 jumps back.
    let sopk = |op: u32, sdst: u32, simm16: u16| {
        0xb000_0000u32 | op << 23 | sdst << 16 | u32::from(simm16)
    };
    let sop2 = |op: u32, dst: u32, src0: u32, src1: u32| {
        0x8000_0000u32 | op << 23 | dst << 16 | src1 << 8 | src0
    };
    for (trips, divergent) in [
        (1u32, false),
        (3, false),
        (5, false),
        (1, true),
        (3, true),
        (5, true),
    ] {
        let mut code = lanes();
        code.extend(literal(5, 0));
        if divergent {
            code.extend(literal(6, 0));
            code.extend([0x7d88_0d01, SAVEEXEC_AND]);
        }
        code.push(sopk(0, 20, trips as u16)); // s_movk_i32 s20, trips
        // loop_start (offset of the add):
        let loop_start_words = code.len();
        code.push(add(5, 5, 2)); // v5 += v2
        code.push(sop2(1, 20, 20, 129)); // s_sub_u32 s20, s20, 1
        code.push(sopk(10, 20, 0)); // s_cmpk_lg_u32 s20, 0 -> SCC = nonzero
        // s_cbranch_scc0 past the backward jump when the counter reaches
        // zero, else s_branch rewinds to loop_start. Displacements count
        // words from the end of each branch instruction.
        code.push(0xbf80_0000 | 4 << 16 | 1); // s_cbranch_scc0 +1 (skips s_branch)
        let branch_words = code.len() + 1;
        let back = loop_start_words as i32 - branch_words as i32;
        code.push(0xbf80_0000 | 2 << 16 | (back as i16 as u16) as u32); // s_branch loop_start
        if divergent {
            code.push(RESTORE);
        }
        code.extend(store_v5());
        let input: Vec<u32> = (0..40u32).map(|n| n % 3).collect();
        let expected = input
            .iter()
            .map(|value| {
                if divergent && *value == 0 {
                    0
                } else {
                    2 * trips
                }
            })
            .collect();
        cases.push(Case {
            form: "s_cbranch_scc1",
            family: "exec-divergence",
            label: format!("bounded loop {trips} trips, runtime EXEC {divergent}"),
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
fn refuses_runtime_mask_memory_and_uninitialized_destinations() {
    use xenora_shader::{Architecture, compile};
    let mut setup = lanes();
    setup.extend(literal(6, 0));
    setup.extend([0x7d88_0d01, SAVEEXEC_AND]);
    let mut write_new_register = setup.clone();
    write_new_register.push(0x7e0a_0281); // v5 was not initialized before EXEC became run-time.
    write_new_register.push(RESTORE);
    write_new_register.extend(store_v5());

    let mut memory_after_mask = setup.clone();
    memory_after_mask.extend([0xe070_2000, 0x8001_0200, RESTORE, 0xbbfd_0000, END]);

    let mut unsupported_saveexec = setup.clone();
    unsupported_saveexec.extend([0xbe8d_3f6a, RESTORE]); // s_andn2_saveexec_b32 s13, vcc_lo
    unsupported_saveexec.extend(literal(5, 0));
    unsupported_saveexec.extend(store_v5());

    let mut scalar_arithmetic = setup.clone();
    scalar_arithmetic.extend([0x800e_816a, RESTORE]); // s_add_u32 s14, vcc_lo, 1
    scalar_arithmetic.extend(literal(5, 0));
    scalar_arithmetic.extend(store_v5());

    let mut backward_runtime = setup.clone();
    backward_runtime.extend([0xbf88_ffff, RESTORE]);
    backward_runtime.extend(literal(5, 0));
    backward_runtime.extend(store_v5());

    let mut backward_scc = setup.clone();
    backward_scc.extend([0xbf84_ffff, RESTORE]);
    backward_scc.extend(literal(5, 0));
    backward_scc.extend(store_v5());

    let mut backward_vcc = setup.clone();
    backward_vcc.extend([0x7d88_0d01, 0xbf86_ffff, RESTORE]);
    backward_vcc.extend(literal(5, 0));
    backward_vcc.extend(store_v5());

    let mut backward_else = setup.clone();
    backward_else.extend([0xbf84_0001, 0xbf82_fffe, RESTORE]);
    backward_else.extend(literal(5, 0));
    backward_else.extend(store_v5());

    let mut vcc_saveexec = setup;
    vcc_saveexec.extend([0xbeea_3c6a, RESTORE]);
    vcc_saveexec.extend(literal(5, 0));
    vcc_saveexec.extend(store_v5());

    for code in [
        write_new_register,
        memory_after_mask,
        unsupported_saveexec,
        scalar_arithmetic,
        backward_runtime,
        backward_scc,
        backward_vcc,
        backward_else,
        vcc_saveexec,
    ] {
        let code = words(&code);
        assert!(compile(Architecture::Gfx1030, &code).is_err());
        for input in [vec![0; 32], vec![1; 32]] {
            assert!(xenora_ref::execute(&code, &input).is_err());
            assert!(independent_ref::execute(&code, &input).is_err());
        }
    }
}

#[test]
fn mask_recomputation_refuses_returned_output_atomic() {
    use xenora_shader::{Architecture, CompileError, compile};
    let fixture = include_bytes!("../../../fixtures/rdna2/mubuf-atomic.bin");
    let mut code = fixture[..68].to_vec(); // both atomics issued, returning atomic waited
    code.extend(0x7d84_0f06_u32.to_le_bytes()); // compare v6 (old output) with v7
    code.extend(&fixture[68..]);
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify {
            reason: "wave-mask recomputation cannot replay a mutable memory operation",
            ..
        })
    ));
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn divergent_exec_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "exec divergence: {} Metal cases in {programs} programs",
        cases.len()
    );
}
