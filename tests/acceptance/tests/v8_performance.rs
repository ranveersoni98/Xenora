// SPDX-License-Identifier: GPL-3.0-or-later

//! The V8 harness itself: quick runs that check every metric verifies and
//! reports. Their numbers are not performance evidence.

use xenora_acceptance::bench::{self, Metric};
use xenora_acceptance::record::Environment;
use xenora_acceptance::{bench_cache, cpu};

fn assert_measured(group: &str) {
    let metrics = bench::run_group(group, true).expect("a known group");
    assert!(!metrics.is_empty(), "{group}");
    for metric in metrics {
        match &metric.samples {
            Ok(samples) => assert_eq!(samples.len(), 3, "{}", metric.name),
            Err(error) => panic!("{}: {error}", metric.name),
        }
    }
}

#[test]
fn headless_groups_measure_verified_runs() {
    for group in [
        "cpu",
        "persistent-cache",
        "startup",
        "service",
        "session-reference",
    ] {
        assert_measured(group);
    }
    assert!(bench::run_group("unknown", true).is_none());
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn metal_groups_measure_verified_runs() {
    for group in ["metal", "session-metal"] {
        assert_measured(group);
    }
}

/// A metric whose run was wrong reports the error and no numbers.
#[test]
fn a_failed_metric_carries_no_statistics() {
    let metric = Metric {
        name: "m".into(),
        unit: "us",
        workload: "w".into(),
        warmup: 1,
        samples: Err("wrong result".into()),
    };
    let env = Environment::detect();
    let json = metric.to_json(&env, "p", 2048);
    assert!(json.contains("\"status\":\"failed\""), "{json}");
    assert!(json.contains("\"error\":\"wrong result\""), "{json}");
    assert!(!json.contains("\"median\""), "{json}");
    let measured = Metric {
        samples: Ok(vec![1.0, 2.0, 3.0]),
        ..metric
    };
    let json = measured.to_json(&env, "p", 2048);
    assert!(json.contains("\"n\":3,\"median\":2.000"), "{json}");
    assert!(json.contains("\"group_peak_footprint_kib\":2"), "{json}");
}

/// Positive control: a block the cache does store is written once, then read.
#[test]
fn a_portable_block_is_written_once_and_then_read() {
    let directory = bench_cache::Scratch::new("control");
    let (first, second) = bench_cache::portable_control(&directory.0).expect("control");
    assert!(first.writes == 1 && first.hits == 0, "{first:?}");
    assert!(second.writes == 0 && second.hits == 1, "{second:?}");
    assert_eq!(first.rejections + second.rejections, 0);
}

/// Blocked: no V1 workload stores any block, so there is no warm persistent
/// cache to measure. This fails once one does.
#[test]
fn workload_blocks_are_still_not_persisted() {
    for (id, name) in cpu::WORKLOADS.iter().enumerate() {
        let directory = bench_cache::Scratch::new(name);
        let (_, first) = bench_cache::run_with_cache(id as u64, &directory.0).expect("first run");
        assert_eq!(
            first.writes,
            0,
            "{name} now persists blocks: measure the reload and close {}",
            bench_cache::PERSISTENCE_ISSUE
        );
    }
}
