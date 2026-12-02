// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime DLL process termination with original source-built PE fixtures.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn explicit_normal_and_abrupt_process_shutdown() {
    check_modes(
        "explicit",
        &[
            ("E", "pbaABTP"),
            ("T", "pba"),
            ("W", "pbaABTP"),
            ("N", "pbaA"),
            ("I", "pbaBTP"),
        ],
    );
}

#[test]
fn returning_entry_detaches_runtime_modules() {
    check_modes("return", &[("R", "pbaABTP")]);
}

#[test]
fn unhandled_detach_exception_reports_exception_and_incomplete_shutdown() {
    check_modes("fault", &[("F", "pbaA")]);
}

fn check_modes(test: &str, modes: &[(&str, &str)]) {
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "runtime-process-detach-{test}-{}",
        std::process::id()
    ));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/runtime-process-detach/build.sh");
    let build = Command::new("sh").arg(script).arg(&out).output().unwrap();
    assert!(
        build.status.success(),
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let image = fs::read(out.join("runtime-process-detach.exe")).unwrap();
    for quantum in [1, 64, 1024] {
        for &(mode, expected) in modes {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            state.set_environment_variable("XENORA_SHUTDOWN_MODE", Some(mode));
            let mut registry = ImportRegistry::new();
            register_standard_services(&mut registry, Arc::clone(&state));
            let mut store = ProvisionedModuleStore::new();
            for name in [
                "xenora_shutdown_a.dll",
                "xenora_shutdown_b.dll",
                "xenora_shutdown_provider.dll",
            ] {
                store
                    .insert(name, fs::read(out.join(name)).unwrap(), &registry)
                    .unwrap();
            }
            state.set_provisioned_modules(store);
            let result = run_synthetic_startup_scheduled(
                &image,
                StartupLayout {
                    image_base: 0x1_4000_0000,
                    stack_top: 0x2_0001_0000,
                    tls_base: 0x3_0000_0000,
                },
                registry,
                state.clone(),
                200_000,
                quantum,
                |_| {},
            )
            .unwrap();
            if mode == "F" {
                // Unhandled exceptions use the engine's separate terminal
                // path. The reserved normal exit status has not committed,
                // and the suspended worker's signaled handle stays open.
                assert_eq!(
                    result.execution.exit_reason,
                    ExitReason::ProcessExit(0xC0001234)
                );
                assert_eq!(state.exit_status(), None);
                assert_eq!(state.open_handle_count(), 1);
            } else {
                assert_eq!(
                    result.execution.exit_reason,
                    ExitReason::ProcessExit(37),
                    "mode {mode}, quantum {quantum}"
                );
                assert_eq!(state.exit_status(), Some(37));
                assert_eq!(state.open_handle_count(), 0);
            }
            assert_eq!(
                state
                    .environment_variable_value("XENORA_SHUTDOWN_LOG")
                    .as_deref(),
                Some(expected),
                "mode {mode}, quantum {quantum}"
            );
        }
    }
    fs::remove_dir_all(out).unwrap();
}
