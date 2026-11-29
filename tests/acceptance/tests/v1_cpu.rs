// SPDX-License-Identifier: GPL-3.0-or-later

//! V1 dual-engine CPU acceptance, with negative controls for the gate itself.

use xenora_acceptance::cpu::{self, BLOCKED, Engine, FAULTS, WORKLOADS};
use xenora_acceptance::cpu_oracle;
use xenora_acceptance::record::{FailureClass, Status, assert_gate};

#[test]
fn every_workload_matches_the_oracle_on_every_engine() {
    let records = cpu::run_v1();
    assert_gate(&records);
    // Nine workloads over four input sets, six faults and six blocked forms,
    // each on four engines.
    let cases = WORKLOADS.len() * 4 + FAULTS.len() + BLOCKED.len();
    assert_eq!(records.len(), cases * Engine::ALL.len());
    let blocked = records.iter().filter(|r| r.status() == Status::Blocked);
    assert_eq!(blocked.count(), BLOCKED.len() * Engine::ALL.len());
}

/// A wrong expectation must fail on every engine. Agreement between the
/// engines alone cannot pass a case.
#[test]
fn agreeing_engines_do_not_satisfy_a_wrong_expectation() {
    let (set, input) = cpu::input_sets()[1];
    for id in 0..WORKLOADS.len() as u64 {
        let mut expected = cpu_oracle::expected(id, &input);
        expected[0] ^= 1;
        let records = cpu::check_workload(id, set, &input, &expected);
        assert_eq!(records.len(), Engine::ALL.len());
        for record in records {
            let failure = record.failure.as_ref().expect("a rejected record");
            assert_eq!(failure.class, FailureClass::WrongResult, "{}", record.case);
            assert!(failure.detail.starts_with("out[0]"), "{}", failure.detail);
        }
    }
}

/// The input sets must reach different results, or a guest that ignored its
/// input would still match.
#[test]
fn input_sets_produce_different_expectations() {
    let sets = cpu::input_sets();
    for id in 0..WORKLOADS.len() as u64 {
        for pair in sets.windows(2) {
            assert_ne!(
                cpu_oracle::expected(id, &pair[0].1),
                cpu_oracle::expected(id, &pair[1].1),
                "{}: {} and {}",
                WORKLOADS[id as usize],
                pair[0].0,
                pair[1].0
            );
        }
    }
}

/// The DBT must really translate the workloads rather than interpret them.
#[test]
fn the_translator_runs_native_blocks_and_reuses_them() {
    let (_, input) = cpu::input_sets()[1];
    for (id, name) in WORKLOADS.iter().enumerate() {
        let cold = cpu::execute(Engine::DbtCold, id as u64, &input).unwrap();
        let metrics = cold.metrics.unwrap();
        assert!(metrics.blocks_compiled > 0, "{name}");
        assert!(metrics.native_bytes_emitted > 0, "{name}");
        let warm = cpu::execute(Engine::DbtWarm, id as u64, &input).unwrap();
        let metrics = warm.metrics.unwrap();
        assert_eq!(metrics.blocks_compiled, 0, "{name}");
        assert!(metrics.cache_hits > 0, "{name}");
    }
}
