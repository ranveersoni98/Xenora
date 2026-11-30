// SPDX-License-Identifier: GPL-3.0-or-later

//! Reproduce on Apple Silicon with `cargo test --locked --target
//! aarch64-apple-darwin -p xenora-loader --test guest_msvc_mutex_timed`.
//! The test builds the original witness with native ARM64 clang and lld.
//! To build the image separately, run
//! `sh fixtures/pe/msvc-mutex-timed/build.sh OUTPUT`.
//!
//! The witness covers immediate attempts, positive absolute deadlines,
//! infinite null-target waits, recursion accounting, the timed-out return
//! code of owned and expired targets, and cross-thread contention in which
//! the worker acquires after release, expires while the owner still holds
//! the mutex and subsequently reuses it through the infinite wait.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn timed_mutex_deadlines_and_contention_follow_the_microsoft_contract() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-mutex-timed-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/msvc-mutex-timed/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original timed mutex witness");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let image = std::fs::read(output.join("msvc-mutex-timed.exe")).expect("read the compiled PE");
    let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect PE imports");
    assert_eq!(probe.import_error, None);
    for symbol in [
        "_Mtx_init",
        "_Mtx_lock",
        "_Mtx_timedlock",
        "_Mtx_unlock",
        "_Mtx_destroy",
        "_Xtime_get_ticks",
    ] {
        assert!(
            probe.imports.iter().any(|import| import.symbol == symbol),
            "missing import {symbol}"
        );
    }

    // The deterministic clock starts at zero and only advances when the
    // scheduler fast-forwards to the earliest deadline, so the worker expiry
    // while the owner still holds the mutex is a deterministic deadline wake
    // rather than a real-time race.
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    state
        .set_program_arguments(&["msvc-mutex-timed.exe"])
        .unwrap();
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let result = run_synthetic_startup_scheduled(
        &image,
        StartupLayout {
            image_base: 0x2_5000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        imports,
        Arc::clone(&state),
        2_000_000,
        64,
        |_| {},
    )
    .unwrap_or_else(|error| panic!("timed mutex witness: {error}"));
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "{}",
        String::from_utf8_lossy(&state.standard_error())
    );
    assert_eq!(state.exit_status(), Some(0));

    std::fs::remove_dir_all(&output).expect("remove generated fixture images");
}
