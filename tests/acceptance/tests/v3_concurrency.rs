// SPDX-License-Identifier: GPL-3.0-or-later

//! V3 concurrency acceptance.

use xenora_acceptance::record::{Status, assert_gate};
use xenora_acceptance::{app, concurrency};

#[test]
fn contract_values_hold_at_every_quantum() {
    let records = concurrency::run_v3();
    assert_gate(&records);
    // Scenarios, replay and deadlock per quantum, then one run afterwards.
    assert_eq!(records.len(), concurrency::QUANTA.len() * 3 + 1);
}

/// A wrong contract value must fail the run that produced the right one.
#[test]
fn a_wrong_contract_value_is_rejected() {
    let launch = app::launch(concurrency::application(64), |_| {});
    let mut expected = concurrency::expected();
    expected[6].1 += 1; // three semaphore holders
    let record = concurrency::check_run(64, &launch, &expected);
    assert_eq!(record.status(), Status::Fail);
    let failure = record.failure.expect("a failure");
    assert!(
        failure.detail.contains("semaphore holders"),
        "{}",
        failure.detail
    );
}
