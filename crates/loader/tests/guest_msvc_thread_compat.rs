// SPDX-License-Identifier: GPL-3.0-or-later

//! Reproduce on Apple Silicon with `cargo test --locked --target
//! aarch64-apple-darwin -p xenora-loader --test guest_msvc_thread_compat`.
//! The test builds the original witness with native ARM64 clang and lld.
//! To build the image separately, run
//! `sh fixtures/pe/msvc-thread-compat/build.sh OUTPUT`.
//!
//! The witness covers the hardware-concurrency topology matching the Win32
//! system information processor count, and the abrupt abort exit taken from
//! the main thread and from a worker thread: the process ends with the CRT
//! abort status and never runs the trailing normal exit.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

fn build_witness(output: &Path) {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/msvc-thread-compat/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(output)
        .output()
        .expect("build the original thread-compat witness");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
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
    .unwrap_or_else(|error| panic!("{name} witness: {error}"));
    (result.execution.exit_reason, state)
}

#[test]
fn thread_compat_topology_and_abort_follow_the_microsoft_contract() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-thread-compat-{}", std::process::id()));
    build_witness(&output);

    let image = std::fs::read(output.join("msvc-thread-compat.exe")).expect("read the compiled PE");
    let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect PE imports");
    assert_eq!(probe.import_error, None);
    assert!(
        probe
            .imports
            .iter()
            .any(|import| import.symbol == "_Thrd_hardware_concurrency"),
        "missing import _Thrd_hardware_concurrency"
    );

    // The topology run compares the STL answer with the Win32 system
    // information processor count inside the guest and exits normally.
    let (reason, state) = run(&image, "msvc-thread-compat.exe");
    assert_eq!(
        reason,
        ExitReason::ProcessExit(0),
        "{}",
        String::from_utf8_lossy(&state.standard_error())
    );
    assert_eq!(state.exit_status(), Some(0));

    // Both abort runs end with the CRT abort status: the trailing normal
    // exits with their distinctive codes never run, which is also the
    // absence of normal exit callbacks the contract documents.
    for (binary, unreachable) in [
        ("msvc-thread-abort-main.exe", 90),
        ("msvc-thread-abort-worker.exe", 92),
    ] {
        let image = std::fs::read(output.join(binary)).expect("read the compiled PE");
        let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect PE imports");
        assert!(
            probe
                .imports
                .iter()
                .any(|import| import.symbol == "_Thrd_abort"),
            "{binary}: missing import _Thrd_abort"
        );
        let (reason, state) = run(&image, binary);
        assert_eq!(
            reason,
            ExitReason::ProcessExit(3),
            "{binary}: the abort status is 3, neither {unreachable} nor 0"
        );
        assert_eq!(state.exit_status(), Some(3));
    }

    std::fs::remove_dir_all(&output).expect("remove generated fixture images");
}
