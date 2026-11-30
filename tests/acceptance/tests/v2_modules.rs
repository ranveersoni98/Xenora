// SPDX-License-Identifier: GPL-3.0-or-later

//! V2 multi-module runtime acceptance, with negative controls for the journal
//! check itself.

use xenora_acceptance::record::{Status, assert_gate};
use xenora_acceptance::{app, modules};

#[test]
fn the_package_and_every_refusal_behave_as_expected() {
    let records = modules::run_v2();
    assert_gate(&records);
    // The lifecycle, two loader checks, the import-cycle success, five
    // refusals and a run after each.
    assert_eq!(records.len(), 14);
}

/// The lifecycle check must notice a package whose initialization differs.
#[test]
fn a_different_lifecycle_is_rejected() {
    // The refusing plugin produces a shorter journal and no exit status.
    let refusing = modules::config(
        modules::APP,
        "modules-app.exe",
        &[
            ("core.dll", modules::CORE),
            ("shapes.dll", modules::SHAPES),
            (
                "plugin.dll",
                include_bytes!("../../../fixtures/pe/acceptance-modules/fail/plugin.dll"),
            ),
        ],
    );
    let record = modules::check_lifecycle("control", &app::launch(refusing, |_| {}));
    assert_eq!(record.status(), Status::Fail);
    assert!(
        record.actual.contains("plugin:attach-refused"),
        "{}",
        record.actual
    );
}
