// SPDX-License-Identifier: GPL-3.0-or-later

//! Execute compiler-emitted EH3 handlers against the recovered MSVC
//! standard-library throw helpers. Run with
//! `cargo test --locked --target aarch64-apple-darwin -p xenora-loader
//! --test guest_msvc_class_throw` on Apple Silicon. Each image calls one
//! helper, catches the thrown class by reference and reads `what()` through
//! Xenora's private exception arena. These are synthetic fixtures built from
//! public ABI information, not evidence of commercial application support.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn recovered_class_throws_are_caught_by_guest_eh3_handlers() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-class-throw-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/msvc-class-throw/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");

    for case in 1..=3 {
        let image = format!("msvc-class-throw-case{case}");
        let bytes = std::fs::read(output.join(format!("{image}.exe"))).unwrap();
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
        .unwrap_or_else(|error| panic!("{image}: {error}"));
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "{image}: the catch handler must observe the thrown class and message"
        );
        assert_eq!(state.exit_status(), Some(0), "{image}");
        assert!(result.dbt_metrics.native_bytes_emitted > 0, "{image}");
    }
}
