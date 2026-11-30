// SPDX-License-Identifier: GPL-3.0-or-later

//! Reproduce on Apple Silicon with `cargo test --locked --target
//! aarch64-apple-darwin -p xenora-loader --test guest_msvc_condition`.
//! The test builds the original witness with native ARM64 clang and lld.
//! To build the images separately, run
//! `sh fixtures/pe/msvc-condition/build.sh OUTPUT`.
//!
//! The witness covers heap and in-situ lifetimes, wake-one versus broadcast
//! ordering, Win32 wake interoperability on the shared cell, absolute
//! deadlines, and the explicit boundary for a wait on an unowned mutex.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

fn build(tag: &str) -> std::path::PathBuf {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-condition-{tag}-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/msvc-condition/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original condition witness");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    output
}

fn run(image: &[u8], name: &str) -> (ExitReason, Arc<ServicesState>) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    state.set_program_arguments(&[name]).unwrap();
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let result = run_synthetic_startup_scheduled(
        image,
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
    .unwrap_or_else(|error| panic!("{name}: {error}"));
    (result.execution.exit_reason, state)
}

#[test]
fn condition_waits_follow_the_microsoft_contract() {
    let output = build("positive");
    let image = std::fs::read(output.join("msvc-condition.exe")).expect("read the compiled PE");
    let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect PE imports");
    assert_eq!(probe.import_error, None);
    for symbol in [
        "_Cnd_init",
        "_Cnd_init_in_situ",
        "_Cnd_destroy",
        "_Cnd_destroy_in_situ",
        "_Cnd_wait",
        "_Cnd_timedwait",
        "_Cnd_signal",
        "_Cnd_broadcast",
    ] {
        assert!(
            probe.imports.iter().any(|import| import.symbol == symbol),
            "missing import {symbol}"
        );
    }

    let (reason, state) = run(&image, "msvc-condition.exe");
    assert_eq!(
        reason,
        ExitReason::ProcessExit(0),
        "{}",
        String::from_utf8_lossy(&state.standard_error())
    );
    assert_eq!(state.exit_status(), Some(0));

    std::fs::remove_dir_all(&output).expect("remove generated fixture images");
}

#[test]
fn condition_wait_on_an_unowned_mutex_meets_the_boundary() {
    let output = build("negative");
    let image =
        std::fs::read(output.join("msvc-condition-negative.exe")).expect("read the compiled PE");
    let (reason, _) = run(&image, "msvc-condition-negative.exe");
    assert!(
        !matches!(reason, ExitReason::ProcessExit(0)),
        "the unowned wait must not pass: {reason:?}"
    );

    std::fs::remove_dir_all(&output).expect("remove generated fixture images");
}
