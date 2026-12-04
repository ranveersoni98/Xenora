// SPDX-License-Identifier: GPL-3.0-or-later
//! Independent original PE baseline for documented narrow CRT conversions.
use std::{path::Path, process::Command, sync::Arc};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn lxxxvi_narrow_crt_fixture_baseline() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("crt-narrow-diagnostics-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/crt-narrow-diagnostics/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");
    for name in [
        "narrow-ok",
        "wide-ls",
        "wide-lc",
        "wide-S",
        "wide-C",
        "legacy-option",
    ] {
        let bytes = std::fs::read(output.join(format!("{name}.exe"))).unwrap();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let result = run_synthetic_startup(
            &bytes,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x4_0000_0000,
            },
            registry,
            100_000,
        )
        .unwrap_or_else(|err| panic!("{name}: {err}"));
        let reason = result.execution.exit_reason;
        eprintln!("[lxxxvi-fixture] {name}: {reason:?}");
        assert!(result.dbt_metrics.native_bytes_emitted > 0);
        assert_eq!(reason, ExitReason::ProcessExit(0), "{name}");
        assert_eq!(state.exit_status(), Some(0));
    }
}
