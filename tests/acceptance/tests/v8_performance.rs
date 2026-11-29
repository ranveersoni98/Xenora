// SPDX-License-Identifier: GPL-3.0-or-later

//! The V8 harness itself: quick runs that check every metric verifies and
//! reports. Their numbers are not performance evidence.

use xenora_acceptance::bench::{self, Metric};
use xenora_acceptance::record::Environment;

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
    for group in ["cpu", "startup", "service", "session-reference"] {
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
