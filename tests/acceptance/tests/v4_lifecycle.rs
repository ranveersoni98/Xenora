// SPDX-License-Identifier: GPL-3.0-or-later

//! V4 application lifecycle acceptance.

use xenora_acceptance::lifecycle::{self, SETTINGS};
use xenora_acceptance::record::{Status, assert_gate};

#[test]
fn the_application_completes_its_lifecycle_and_rejects_bad_startups() {
    assert_gate(&lifecycle::run_v4());
}

/// The expected values must depend on the configuration the guest read.
#[test]
fn a_different_configuration_than_supplied_is_rejected() {
    let launch = lifecycle::launch(lifecycle::application(), &SETTINGS[0].text());
    let record = lifecycle::check_lifecycle("control", SETTINGS[1], &launch);
    assert_eq!(record.status(), Status::Fail);
    assert_eq!(
        lifecycle::check_lifecycle("good", SETTINGS[0], &launch).status(),
        Status::Pass
    );
}
