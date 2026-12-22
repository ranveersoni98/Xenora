// SPDX-License-Identifier: GPL-3.0-or-later
//! Independent verification of execution-mask and wave-schedule semantics.
//!
//! This test targets the CPU-side reference semantics exposed by
//! `xenora_shader::native_wave64`, `xenora_shader::wave64_execution` and
//! `xenora_shader::phoenix_v34_divergent`. It does not run a GPU and makes no
//! claim about Metal execution.
//!
//! Expected values are derived independently of the production algorithms:
//! masks are compared against plain `BTreeSet` lane sets and closed-form path
//! predicates, and the authored divergent IR is checked against a small scalar
//! per-lane interpreter written from the documented IR semantics plus
//! hand-derived constants. No expected value is copied from the production
//! implementation.

use std::collections::BTreeSet;

use xenora_shader::native_wave64::{Mask64, Wave64};
use xenora_shader::phoenix_v34_divergent::{Op, Program, reference, witnesses};
use xenora_shader::wave64_execution::{Condition, Execution, LoopMask};

// ---------------------------------------------------------------------------
// Independent lane-set helpers
// ---------------------------------------------------------------------------

fn mask_of(set: &BTreeSet<usize>) -> u64 {
    set.iter().fold(0u64, |m, &lane| m | (1u64 << lane))
}

fn set_of(mask: u64) -> BTreeSet<usize> {
    (0..64).filter(|&lane| mask & (1u64 << lane) != 0).collect()
}

fn lanes_where(predicate: impl Fn(usize) -> bool) -> BTreeSet<usize> {
    (0..64).filter(|&lane| predicate(lane)).collect()
}

fn intersect(a: &BTreeSet<usize>, b: &BTreeSet<usize>) -> BTreeSet<usize> {
    a.intersection(b).copied().collect()
}

fn difference(a: &BTreeSet<usize>, b: &BTreeSet<usize>) -> BTreeSet<usize> {
    a.difference(b).copied().collect()
}

/// Wave schedules used throughout: full Wave64, low-half-only Wave32,
/// high-half-only, alternating halves, a sparse mask spanning both halves,
/// and an empty mask.
fn wave_schedules() -> Vec<u64> {
    vec![
        u64::MAX,
        0x0000_0000_ffff_ffff,
        0xffff_ffff_0000_0000,
        0x5555_5555_aaaa_aaaa,
        0x0000_0001_8000_0001,
        0,
    ]
}

// ---------------------------------------------------------------------------
// Diagnostic assertions: report exactly which lanes diverge
// ---------------------------------------------------------------------------

fn assert_mask_eq(actual: u64, expected: u64, context: &str) {
    if actual == expected {
        return;
    }
    let missing: Vec<usize> = (0..64)
        .filter(|&i| expected & (1u64 << i) != 0 && actual & (1u64 << i) == 0)
        .collect();
    let extra: Vec<usize> = (0..64)
        .filter(|&i| actual & (1u64 << i) != 0 && expected & (1u64 << i) == 0)
        .collect();
    panic!(
        "{context}: mask mismatch: got {actual:#018x}, want {expected:#018x}; \
         missing lanes {missing:?}, extra lanes {extra:?}"
    );
}

fn assert_wave_eq(actual: &[u32; 64], expected: &[u32; 64], context: &str) {
    let diffs: Vec<String> = (0..64)
        .filter(|&i| actual[i] != expected[i])
        .map(|i| format!("lane {i}: got {:#x} want {:#x}", actual[i], expected[i]))
        .collect();
    if !diffs.is_empty() {
        panic!(
            "{context}: {} lane(s) differ: {}",
            diffs.len(),
            diffs.join(", ")
        );
    }
}

// ---------------------------------------------------------------------------
// Wave32 / Wave64 lane addressing
// ---------------------------------------------------------------------------

#[test]
fn mask64_wave32_and_wave64_lane_addressing() {
    // Wave32: only the low half can be active.
    let wave32 = Mask64::from_halves(0xffff_ffff, 0);
    assert_eq!(wave32.halves(), [0xffff_ffff, 0]);
    assert_eq!(wave32.count(), 32);
    assert_eq!(wave32.first(), Some(0));
    for lane in 0..32 {
        assert!(wave32.active(lane), "Wave32 lane {lane} must be active");
    }
    for lane in 32..64 {
        assert!(!wave32.active(lane), "Wave32 lane {lane} must be inactive");
    }

    // Wave64: the full wave.
    assert_eq!(Mask64::FULL.count(), 64);
    assert_eq!(Mask64::FULL.first(), Some(0));
    assert!((0..64).all(|lane| Mask64::FULL.active(lane)));

    // High-half-only schedule starts at lane 32.
    let high = Mask64::from_halves(0, 0x8000_0001);
    assert_eq!(high.first(), Some(32));
    assert_eq!(high.count(), 2);
    assert!(high.active(32));
    assert!(high.active(63));
    assert!(!high.active(31));

    // An empty mask has no first lane.
    assert_eq!(Mask64(0).first(), None);

    // `active` is bounded by the 64-lane wave even for the full mask.
    assert!(!Mask64::FULL.active(64));
    assert!(!Mask64::FULL.active(usize::MAX));

    // halves/from_halves is a lossless round trip for arbitrary schedules.
    for mask in [
        0u64,
        1,
        0xffff_ffff,
        0xffff_ffff_0000_0000,
        u64::MAX,
        0x0123_4567_89ab_cdef,
    ] {
        let [low, high] = Mask64(mask).halves();
        assert_eq!(Mask64::from_halves(low, high), Mask64(mask));
    }
}

// ---------------------------------------------------------------------------
// Ballot, compare and cross-lane reductions under partial EXEC
// ---------------------------------------------------------------------------

#[test]
fn ballot_compare_and_reductions_respect_exec_schedule() {
    let predicate: [bool; 64] = std::array::from_fn(|i| i % 3 == 0 || i == 63);
    let values: [u32; 64] = std::array::from_fn(|i| (i as u32).wrapping_mul(0x9e37_79b1));
    let selectors: [u32; 64] = std::array::from_fn(|i| (i as u32) ^ 7);
    let old: [u32; 64] = std::array::from_fn(|i| 1000 + i as u32);

    for exec in wave_schedules() {
        let wave = Wave64 {
            exec: Mask64(exec),
            vcc: Mask64(0),
        };
        let context = format!("exec {exec:#018x}");

        // Independent ballot: a plain per-lane bit loop.
        let mut expected_ballot = 0u64;
        for lane in 0..64 {
            if predicate[lane] && exec & (1u64 << lane) != 0 {
                expected_ballot |= 1u64 << lane;
            }
        }
        assert_mask_eq(
            wave.ballot(&predicate).0,
            expected_ballot,
            &format!("ballot {context}"),
        );

        // Independent reduction: a wrapping scalar fold over active lanes.
        let expected_sum = (0..64)
            .filter(|&lane| exec & (1u64 << lane) != 0)
            .fold(0u32, |acc, lane| acc.wrapping_add(values[lane]));
        assert_eq!(
            wave.reduce_add(&values),
            expected_sum,
            "reduce_add {context}"
        );

        // Independent first-lane read.
        let expected_first = if exec == 0 {
            None
        } else {
            Some(values[exec.trailing_zeros() as usize])
        };
        assert_eq!(
            wave.read_first_lane(&values),
            expected_first,
            "first {context}"
        );

        // Exchange writes only active lanes; every other lane keeps `old`.
        let exchanged = wave.exchange(&values, &selectors, &old);
        for lane in 0..64 {
            let expected = if exec & (1u64 << lane) != 0 {
                values[(selectors[lane] & 63) as usize]
            } else {
                old[lane]
            };
            assert_eq!(exchanged[lane], expected, "exchange lane {lane} {context}");
        }
    }

    // `compare` updates VCC from the EXEC-masked ballot and leaves EXEC alone.
    let mut wave = Wave64::default();
    wave.exec = Mask64(0x0000_0000_ffff_ffff);
    wave.compare(&predicate);
    let expected_vcc = (0..32)
        .filter(|&i| predicate[i])
        .fold(0u64, |m, i| m | (1u64 << i));
    assert_mask_eq(wave.vcc.0, expected_vcc, "compare vcc");
    assert_eq!(wave.exec, Mask64(0x0000_0000_ffff_ffff));
}

// ---------------------------------------------------------------------------
// Inactive-lane preservation for masked register writes
// ---------------------------------------------------------------------------

#[test]
fn masked_writes_preserve_inactive_lanes() {
    let exec = 0x0000_0000_ffff_00ffu64; // partial across both halves
    let values: [u32; 64] = std::array::from_fn(|i| i as u32 + 1);
    let sentinel: [u32; 64] = std::array::from_fn(|i| 0xdead_0000 + i as u32);

    let wave = Wave64 {
        exec: Mask64(exec),
        vcc: Mask64(0),
    };
    let mut from_wave = sentinel;
    wave.masked_write(&mut from_wave, &values);
    for lane in 0..64 {
        if exec & (1u64 << lane) != 0 {
            assert_eq!(from_wave[lane], values[lane], "active lane {lane} written");
        } else {
            assert_eq!(
                from_wave[lane], sentinel[lane],
                "inactive lane {lane} preserved"
            );
        }
    }

    // The `Execution` helper must agree with `Wave64::masked_write`.
    let mut execution = Execution::new(0).unwrap();
    execution.exec = Mask64(exec);
    let mut from_execution = sentinel;
    execution.write_masked(&mut from_execution, &values);
    assert_wave_eq(&from_execution, &from_wave, "Execution::write_masked");
}

// ---------------------------------------------------------------------------
// Inactive-lane preservation for exchange, LDS and quad permute
// ---------------------------------------------------------------------------

#[test]
fn exchange_and_lds_preserve_inactive_lanes() {
    let exec = 0xffff_0000_ffff_0000u64; // whole quads on or off
    let stored: [u32; 64] = std::array::from_fn(|i| 0x1000 + i as u32);

    let mut execution = Execution::new(256).unwrap();
    let addresses: [u32; 64] = std::array::from_fn(|i| i as u32 * 4);
    execution.lds_write(&addresses, &stored).unwrap();
    execution.exec = Mask64(exec);

    // LDS read only updates active lanes; inactive lanes keep `old`.
    let read_addresses: [u32; 64] = std::array::from_fn(|i| ((i as u32) ^ 1) * 4);
    let old: [u32; 64] = std::array::from_fn(|i| 0x7000 + i as u32);
    let loaded = execution.lds_read(&read_addresses, &old).unwrap();
    for lane in 0..64 {
        if exec & (1u64 << lane) != 0 {
            assert_eq!(loaded[lane], stored[lane ^ 1], "active LDS lane {lane}");
        } else {
            assert_eq!(
                loaded[lane], old[lane],
                "inactive LDS lane {lane} preserved"
            );
        }
    }

    // Quad permute only writes active lanes that pass the row/bank masks.
    let old_perm: [u32; 64] = std::array::from_fn(|i| 0x9000 + i as u32);
    let perm_values: [u32; 64] = std::array::from_fn(|i| i as u32 + 500);
    let selectors = [3u8, 2, 1, 0];
    let permuted = execution
        .quad_permute(&perm_values, &old_perm, selectors, 15, 15, false)
        .unwrap();
    for lane in 0..64 {
        if exec & (1u64 << lane) != 0 {
            let source = (lane & !3) | usize::from(selectors[lane % 4]);
            assert_eq!(
                permuted[lane], perm_values[source],
                "active quad lane {lane}"
            );
        } else {
            assert_eq!(
                permuted[lane], old_perm[lane],
                "inactive quad lane {lane} preserved"
            );
        }
    }

    // bound_zero only substitutes zero for an active lane whose source is inactive.
    execution.exec = Mask64(1);
    let bounded = execution
        .quad_permute(&perm_values, &old_perm, selectors, 15, 15, true)
        .unwrap();
    assert_eq!(bounded[0], 0, "active lane with inactive source binds zero");

    // LDS stores reject conflicting active lanes before committing anything.
    let mut lds = Execution::new(16).unwrap();
    let same_address = [0u32; 64];
    let mut values = [0u32; 64];
    assert!(lds.lds_write(&same_address, &values).is_ok());
    values[1] = 9;
    assert_eq!(
        lds.lds_write(&same_address, &values),
        Err("conflicting LDS writes")
    );
    let mut misaligned = [0u32; 64];
    misaligned[0] = 2;
    assert_eq!(lds.lds_write(&misaligned, &[0u32; 64]), Err("LDS address"));
}

// ---------------------------------------------------------------------------
// Structured reconvergence vs closed-form path predicates
// ---------------------------------------------------------------------------

#[test]
fn structured_reconvergence_matches_path_predicates() {
    let p1 = lanes_where(|i| i % 3 == 0);
    let p2 = lanes_where(|i| i < 32);
    let p3 = lanes_where(|i| i & 1 == 1);

    for start in wave_schedules() {
        let a0 = set_of(start);
        let context = format!("start {start:#018x}");

        // if p1 { if p2 { .. } else { .. } if p3 { .. } } else { .. }
        let mut wave = Execution::new(0).unwrap();
        wave.exec = Mask64(start);

        wave.enter_if(Mask64(mask_of(&p1))).unwrap();
        let a1 = intersect(&a0, &p1);
        assert_mask_eq(wave.exec.0, mask_of(&a1), &format!("p1 {context}"));

        wave.enter_if(Mask64(mask_of(&p2))).unwrap();
        assert_mask_eq(
            wave.exec.0,
            mask_of(&intersect(&a1, &p2)),
            &format!("p1&p2 {context}"),
        );

        wave.enter_else().unwrap();
        assert_mask_eq(
            wave.exec.0,
            mask_of(&difference(&a1, &p2)),
            &format!("p1&!p2 {context}"),
        );

        wave.end_if().unwrap();
        assert_mask_eq(
            wave.exec.0,
            mask_of(&a1),
            &format!("reconverge to p1 {context}"),
        );

        wave.enter_if(Mask64(mask_of(&p3))).unwrap();
        assert_mask_eq(
            wave.exec.0,
            mask_of(&intersect(&a1, &p3)),
            &format!("p1&p3 {context}"),
        );
        wave.end_if().unwrap();

        wave.enter_else().unwrap();
        assert_mask_eq(
            wave.exec.0,
            mask_of(&difference(&a0, &p1)),
            &format!("!p1 {context}"),
        );

        wave.end_if().unwrap();
        assert_mask_eq(wave.exec.0, start, &format!("full reconvergence {context}"));
    }
}

#[test]
fn structured_reconvergence_three_deep_matches_path_predicates() {
    let p1 = lanes_where(|i| i % 5 != 0);
    let p2 = lanes_where(|i| i >= 16);
    let p3 = lanes_where(|i| i % 3 == 1);

    for start in wave_schedules() {
        let a0 = set_of(start);
        let context = format!("start {start:#018x}");
        let mut wave = Execution::new(0).unwrap();
        wave.exec = Mask64(start);

        wave.enter_if(Mask64(mask_of(&p1))).unwrap();
        let a1 = intersect(&a0, &p1);
        wave.enter_if(Mask64(mask_of(&p2))).unwrap();
        let a2 = intersect(&a1, &p2);
        wave.enter_if(Mask64(mask_of(&p3))).unwrap();
        assert_mask_eq(
            wave.exec.0,
            mask_of(&intersect(&a2, &p3)),
            &format!("p1&p2&p3 {context}"),
        );

        wave.enter_else().unwrap();
        assert_mask_eq(
            wave.exec.0,
            mask_of(&difference(&a2, &p3)),
            &format!("p1&p2&!p3 {context}"),
        );
        wave.end_if().unwrap();
        assert_mask_eq(wave.exec.0, mask_of(&a2), &format!("back to a2 {context}"));

        wave.enter_else().unwrap();
        assert_mask_eq(
            wave.exec.0,
            mask_of(&difference(&a1, &p2)),
            &format!("p1&!p2 {context}"),
        );
        wave.end_if().unwrap();
        assert_mask_eq(wave.exec.0, mask_of(&a1), &format!("back to a1 {context}"));

        wave.enter_else().unwrap();
        assert_mask_eq(
            wave.exec.0,
            mask_of(&difference(&a0, &p1)),
            &format!("!p1 {context}"),
        );
        wave.end_if().unwrap();
        assert_mask_eq(wave.exec.0, start, &format!("full reconvergence {context}"));
    }
}

#[test]
fn structured_reconvergence_error_paths() {
    let mut wave = Execution::new(0).unwrap();
    assert_eq!(wave.enter_else(), Err("else without if"));
    assert_eq!(wave.end_if(), Err("end without if"));

    wave.enter_if(Mask64(1)).unwrap();
    assert_eq!(wave.enter_else(), Ok(()));
    assert_eq!(wave.enter_else(), Err("duplicate else"));
    wave.end_if().unwrap();
    assert_eq!(wave.end_if(), Err("end without if"));

    // The region stack is bounded at 64 entries.
    let mut deep = Execution::new(0).unwrap();
    for _ in 0..64 {
        deep.enter_if(Mask64::FULL).unwrap();
    }
    assert_eq!(deep.enter_if(Mask64::FULL), Err("region stack overflow"));
}

// ---------------------------------------------------------------------------
// EXEC save/restore and condition flags
// ---------------------------------------------------------------------------

#[test]
fn exec_save_restore_and_condition_flags() {
    let mut wave = Execution::new(0).unwrap();
    let original = 0xff00_ff00_ff00_ff00u64;
    wave.exec = Mask64(original);
    assert!(!wave.condition(Condition::ExecZero));
    assert!(wave.condition(Condition::ExecNonzero));

    let saved = wave.save_exec_and(Mask64(0x0000_ff00_0000_ff00));
    assert_eq!(
        saved,
        Mask64(original),
        "save_exec_and returns the old EXEC"
    );
    let narrowed = original & 0x0000_ff00_0000_ff00;
    assert_mask_eq(wave.exec.0, narrowed, "save_exec_and narrows EXEC");
    assert!(
        wave.condition(Condition::SccNonzero),
        "SCC reflects a nonempty EXEC"
    );

    wave.restore_exec(saved);
    assert_mask_eq(wave.exec.0, original, "restore_exec restores EXEC");

    // Emptying EXEC clears SCC and satisfies ExecZero.
    wave.save_exec_and(Mask64(0));
    assert!(wave.condition(Condition::ExecZero));
    assert!(!wave.condition(Condition::ExecNonzero));
    assert!(wave.condition(Condition::SccZero));

    wave.vcc = Mask64(0);
    assert!(wave.condition(Condition::VccZero));
    assert!(!wave.condition(Condition::VccNonzero));
    wave.vcc = Mask64(1u64 << 40);
    assert!(wave.condition(Condition::VccNonzero));
    assert!(!wave.condition(Condition::VccZero));

    wave.restore_exec(Mask64::FULL);
    wave.scc = true;
    assert!(wave.condition(Condition::SccNonzero));
    wave.scc = false;
    assert!(wave.condition(Condition::SccZero));
}

// ---------------------------------------------------------------------------
// Loop participation masks
// ---------------------------------------------------------------------------

#[test]
fn loop_mask_tracks_break_and_continue() {
    let mut parent = BTreeSet::new();
    parent.extend(0..8);
    let parent_mask = mask_of(&parent);

    // Independent model: live only shrinks; continuing lanes rejoin at `begin`.
    let mut live = parent.clone();
    let mut continuing: BTreeSet<usize> = BTreeSet::new();
    let mut iterations = 0u32;
    let limit = 3u32;

    let mut lp = LoopMask::new(Mask64(parent_mask), limit).unwrap();

    let began = lp.begin(Mask64(parent_mask)).unwrap();
    live = intersect(&live, &parent);
    iterations += 1;
    continuing.clear();
    assert_eq!(began, Mask64(mask_of(&live)), "begin 1");
    assert_eq!(iterations, 1);

    let cont = lp.continue_lanes(Mask64(0b11));
    continuing.extend([0, 1]);
    assert_eq!(
        cont,
        Mask64(mask_of(&difference(&live, &continuing))),
        "continue"
    );

    let broke = lp.break_lanes(Mask64(0b100));
    live.remove(&2);
    continuing = intersect(&continuing, &live);
    assert_eq!(
        broke,
        Mask64(mask_of(&difference(&live, &continuing))),
        "break"
    );

    for expected_iterations in 2..=limit {
        let began = lp.begin(Mask64(parent_mask)).unwrap();
        continuing.clear();
        iterations += 1;
        assert_eq!(began, Mask64(mask_of(&live)), "begin {expected_iterations}");
        assert_eq!(iterations, expected_iterations);
    }

    assert_eq!(lp.begin(Mask64(parent_mask)), Err("loop iteration budget"));
    assert_eq!(
        lp.finish(),
        Mask64(parent_mask),
        "finish restores the parent"
    );

    // A Wave32 parent behaves the same over the low half.
    let wave32_parent = Mask64(0x0000_0000_ffff_ffff);
    let mut lp32 = LoopMask::new(wave32_parent, 2).unwrap();
    assert_eq!(lp32.begin(wave32_parent).unwrap(), wave32_parent);
    assert_eq!(lp32.continue_lanes(Mask64(1)), Mask64(0xffff_fffe));
    // Continuing lane 0 rejoins at the next iteration.
    assert_eq!(lp32.begin(wave32_parent).unwrap(), wave32_parent);
    assert_eq!(lp32.begin(wave32_parent), Err("loop iteration budget"));
    assert_eq!(lp32.finish(), wave32_parent);

    // Once no lanes remain, the iteration budget is never consumed again.
    let mut empty = LoopMask::new(Mask64(0xff), 1).unwrap();
    assert_eq!(empty.begin(Mask64(0)).unwrap(), Mask64(0));
    assert_eq!(empty.begin(Mask64(0xff)).unwrap(), Mask64(0));
    assert_eq!(empty.begin(Mask64(0xff)).unwrap(), Mask64(0));
    assert_eq!(empty.finish(), Mask64(0xff));

    assert_eq!(LoopMask::new(Mask64(1), 0), Err("loop limit"));
}

// ---------------------------------------------------------------------------
// Divergent IR: independent scalar per-lane interpreter
// ---------------------------------------------------------------------------

/// Scalar reference written from the documented IR semantics in
/// `phoenix_v34_divergent`. It tracks activity as `Vec<bool>` per lane and
/// executes lane-local operations one lane at a time, rather than the u64
/// bitmask form used by the production reference.
fn scalar_reference(program: &Program, input: &[u32; 64]) -> Result<[u32; 64], &'static str> {
    program.validate()?;
    let mut regs = vec![[0u32; 8]; 64];
    for (lane, reg) in regs.iter_mut().enumerate() {
        reg[0] = input[lane];
    }
    let mut active = vec![true; 64];
    run_scalar(&program.ops, &mut regs, &mut active)?;
    Ok(std::array::from_fn(|i| {
        regs[i][usize::from(program.output)]
    }))
}

fn run_scalar(ops: &[Op], regs: &mut [[u32; 8]], active: &mut [bool]) -> Result<(), &'static str> {
    for op in ops {
        match op {
            Op::If { cond, yes, no } => {
                let c = usize::from(*cond);
                let taken: Vec<bool> = (0..64).map(|i| active[i] && regs[i][c] != 0).collect();
                let saved = active.to_vec();
                active.copy_from_slice(&taken);
                run_scalar(yes, regs, active)?;
                for i in 0..64 {
                    active[i] = saved[i] && !taken[i];
                }
                run_scalar(no, regs, active)?;
                active.copy_from_slice(&saved);
            }
            Op::While { cond, max, body } => {
                let c = usize::from(*cond);
                let saved = active.to_vec();
                let mut live = saved.clone();
                for _ in 0..*max {
                    for i in 0..64 {
                        live[i] = live[i] && regs[i][c] != 0;
                    }
                    if !live.iter().any(|&lane| lane) {
                        break;
                    }
                    active.copy_from_slice(&live);
                    run_scalar(body, regs, active)?;
                }
                let stuck = live
                    .iter()
                    .enumerate()
                    .any(|(i, &lane)| lane && regs[i][c] != 0);
                active.copy_from_slice(&saved);
                if stuck {
                    return Err("loop exhausted");
                }
            }
            Op::Ballot { lo, hi, pred } => {
                let p = usize::from(*pred);
                let mut bits = 0u64;
                for i in 0..64 {
                    if active[i] && regs[i][p] != 0 {
                        bits |= 1u64 << i;
                    }
                }
                let (lo, hi) = (usize::from(*lo), usize::from(*hi));
                for i in 0..64 {
                    if active[i] {
                        regs[i][lo] = bits as u32;
                        regs[i][hi] = (bits >> 32) as u32;
                    }
                }
            }
            Op::Gather { dst, src, index } => {
                let old = regs.to_vec();
                let (dst, src, index) = (usize::from(*dst), usize::from(*src), usize::from(*index));
                for i in 0..64 {
                    if active[i] {
                        let j = old[i][index] as usize;
                        regs[i][dst] = if j < 64 && active[j] { old[j][src] } else { 0 };
                    }
                }
            }
            Op::Sum { dst, src } => {
                let s = usize::from(*src);
                let total = (0..64)
                    .filter(|&i| active[i])
                    .fold(0u32, |acc, i| acc.wrapping_add(regs[i][s]));
                let d = usize::from(*dst);
                for i in 0..64 {
                    if active[i] {
                        regs[i][d] = total;
                    }
                }
            }
            Op::First { dst, src } => {
                let s = usize::from(*src);
                let first = (0..64)
                    .find(|&i| active[i])
                    .map(|i| regs[i][s])
                    .unwrap_or(0);
                let d = usize::from(*dst);
                for i in 0..64 {
                    if active[i] {
                        regs[i][d] = first;
                    }
                }
            }
            _ => {
                for i in 0..64 {
                    if !active[i] {
                        continue;
                    }
                    let (dst, value) = {
                        let r = &regs[i];
                        match op {
                            Op::Imm { dst, value } => (usize::from(*dst), *value),
                            Op::Lane { dst } => (usize::from(*dst), i as u32),
                            Op::Mov { dst, src } => (usize::from(*dst), r[usize::from(*src)]),
                            Op::Add { dst, a, b } => (
                                usize::from(*dst),
                                r[usize::from(*a)].wrapping_add(r[usize::from(*b)]),
                            ),
                            Op::Sub { dst, a, b } => (
                                usize::from(*dst),
                                r[usize::from(*a)].wrapping_sub(r[usize::from(*b)]),
                            ),
                            Op::Xor { dst, a, b } => {
                                (usize::from(*dst), r[usize::from(*a)] ^ r[usize::from(*b)])
                            }
                            Op::And { dst, a, b } => {
                                (usize::from(*dst), r[usize::from(*a)] & r[usize::from(*b)])
                            }
                            Op::Lt { dst, a, b } => (
                                usize::from(*dst),
                                u32::from(r[usize::from(*a)] < r[usize::from(*b)]),
                            ),
                            Op::Eq { dst, a, b } => (
                                usize::from(*dst),
                                u32::from(r[usize::from(*a)] == r[usize::from(*b)]),
                            ),
                            _ => unreachable!("cross-lane op handled above"),
                        }
                    };
                    regs[i][dst] = value;
                }
            }
        }
    }
    Ok(())
}

/// Production reference, scalar oracle and a hand-derived expectation must
/// all agree. The panic message names the disagreeing pair.
fn agree(p: &Program, input: &[u32; 64]) -> [u32; 64] {
    let production = reference(p, input).expect("production reference");
    let oracle = scalar_reference(p, input).expect("scalar oracle");
    assert_wave_eq(
        &production,
        &oracle,
        "production reference vs scalar oracle",
    );
    production
}

fn analytic() -> [u32; 64] {
    std::array::from_fn(|i| (i as u32) * 3 + 1)
}

// ---------------------------------------------------------------------------
// Divergent IR: hand-derived expectations
// ---------------------------------------------------------------------------

#[test]
fn divergent_ir_nested_if_halves() {
    use Op::*;
    // if (lane < 32) { if (lane & 1) { r0 = 7 } else { r0 = 11 } } else { r0 = 19 }
    let program = Program {
        ops: vec![
            Lane { dst: 1 },
            Imm { dst: 2, value: 32 },
            Lt { dst: 3, a: 1, b: 2 },
            Imm { dst: 6, value: 1 },
            And { dst: 5, a: 1, b: 6 },
            If {
                cond: 3,
                yes: vec![If {
                    cond: 5,
                    yes: vec![Imm { dst: 0, value: 7 }],
                    no: vec![Imm { dst: 0, value: 11 }],
                }],
                no: vec![Imm { dst: 0, value: 19 }],
            },
        ],
        output: 0,
    };
    let expected: [u32; 64] = std::array::from_fn(|i| {
        if i >= 32 {
            19
        } else if i % 2 == 1 {
            7
        } else {
            11
        }
    });
    assert_wave_eq(&agree(&program, &analytic()), &expected, "nested halves");
}

#[test]
fn divergent_ir_ballot_under_partial_exec() {
    use Op::*;
    // Ballot inside each half of an if: the low half sees pred true, the high
    // half sees pred false, so lo differs between the branches.
    let program = Program {
        ops: vec![
            Lane { dst: 1 },
            Imm { dst: 2, value: 32 },
            Lt { dst: 3, a: 1, b: 2 },
            If {
                cond: 3,
                yes: vec![
                    Ballot {
                        lo: 4,
                        hi: 5,
                        pred: 3,
                    },
                    Mov { dst: 0, src: 4 },
                ],
                no: vec![
                    Ballot {
                        lo: 4,
                        hi: 5,
                        pred: 3,
                    },
                    Mov { dst: 0, src: 5 },
                ],
            },
        ],
        output: 0,
    };
    let expected: [u32; 64] = std::array::from_fn(|i| if i < 32 { 0xffff_ffff } else { 0 });
    assert_wave_eq(&agree(&program, &analytic()), &expected, "ballot halves");

    // A full-wave ballot of lane parity fills both halves identically.
    let parity = Program {
        ops: vec![
            Lane { dst: 1 },
            Imm { dst: 2, value: 1 },
            And { dst: 4, a: 1, b: 2 },
            Ballot {
                lo: 5,
                hi: 6,
                pred: 4,
            },
            Mov { dst: 0, src: 5 },
        ],
        output: 0,
    };
    assert_wave_eq(
        &agree(&parity, &analytic()),
        &[0xaaaa_aaaa; 64],
        "ballot parity lo",
    );

    let parity_hi = Program {
        ops: vec![
            Lane { dst: 1 },
            Imm { dst: 2, value: 1 },
            And { dst: 4, a: 1, b: 2 },
            Ballot {
                lo: 5,
                hi: 6,
                pred: 4,
            },
            Mov { dst: 0, src: 6 },
        ],
        output: 0,
    };
    assert_wave_eq(
        &agree(&parity_hi, &analytic()),
        &[0xaaaa_aaaa; 64],
        "ballot parity hi",
    );
}

#[test]
fn divergent_ir_gather_from_inactive_source_is_zero() {
    use Op::*;
    // Under `if lane < 32`, gather from lane ^ 32 (always in the inactive high
    // half) must yield zero; the else branch is empty so r0 keeps its input.
    let program = Program {
        ops: vec![
            Lane { dst: 1 },
            Imm { dst: 2, value: 32 },
            Xor { dst: 4, a: 1, b: 2 },
            Imm { dst: 5, value: 32 },
            Lt { dst: 3, a: 1, b: 5 },
            If {
                cond: 3,
                yes: vec![Gather {
                    dst: 0,
                    src: 0,
                    index: 4,
                }],
                no: vec![],
            },
        ],
        output: 0,
    };
    let input = analytic();
    let expected: [u32; 64] = std::array::from_fn(|i| if i < 32 { 0 } else { input[i] });
    assert_wave_eq(
        &agree(&program, &input),
        &expected,
        "gather inactive source",
    );
}

#[test]
fn divergent_ir_sum_and_first_per_half() {
    use Op::*;
    // Low half sums lane ids 0..31 (= 496); high half takes the first lane (32).
    let program = Program {
        ops: vec![
            Lane { dst: 1 },
            Imm { dst: 2, value: 32 },
            Lt { dst: 3, a: 1, b: 2 },
            If {
                cond: 3,
                yes: vec![Sum { dst: 0, src: 1 }],
                no: vec![First { dst: 0, src: 1 }],
            },
        ],
        output: 0,
    };
    let expected: [u32; 64] = std::array::from_fn(|i| if i < 32 { 496 } else { 32 });
    assert_wave_eq(&agree(&program, &analytic()), &expected, "sum/first halves");
}

#[test]
fn divergent_ir_while_divergence() {
    use Op::*;
    // Each lane counts its own (lane & 7) down to zero; r7 accumulates the
    // same number. max = 7 is exactly enough for the largest k.
    let program = Program {
        ops: vec![
            Lane { dst: 1 },
            Imm { dst: 2, value: 7 },
            And { dst: 5, a: 1, b: 2 },
            Imm { dst: 6, value: 1 },
            Imm { dst: 7, value: 0 },
            While {
                cond: 5,
                max: 7,
                body: vec![Add { dst: 7, a: 7, b: 6 }, Sub { dst: 5, a: 5, b: 6 }],
            },
            Mov { dst: 0, src: 7 },
        ],
        output: 0,
    };
    let expected: [u32; 64] = std::array::from_fn(|i| (i as u32) & 7);
    assert_wave_eq(&agree(&program, &analytic()), &expected, "while divergence");
}

#[test]
fn divergent_ir_loop_exhaustion_matches() {
    use Op::*;
    let program = Program {
        ops: vec![While {
            cond: 0,
            max: 2,
            body: vec![],
        }],
        output: 0,
    };
    assert_eq!(reference(&program, &[1; 64]), Err("loop exhausted"));
    assert_eq!(scalar_reference(&program, &[1; 64]), Err("loop exhausted"));
    assert_eq!(reference(&program, &[0; 64]), Ok([0; 64]));
    assert_eq!(scalar_reference(&program, &[0; 64]), Ok([0; 64]));
}

#[test]
fn divergent_ir_witnesses_match_scalar_oracle() {
    let input = analytic();
    for (index, program) in witnesses().iter().enumerate() {
        let production = reference(program, &input)
            .unwrap_or_else(|e| panic!("witness {index} production error: {e}"));
        let oracle = scalar_reference(program, &input)
            .unwrap_or_else(|e| panic!("witness {index} scalar error: {e}"));
        assert_wave_eq(&production, &oracle, &format!("witness {index}"));
    }
}
