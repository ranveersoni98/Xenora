// SPDX-License-Identifier: GPL-3.0-or-later

//! Reproduce on Apple Silicon with `cargo test --locked --target
//! aarch64-apple-darwin -p xenora-loader --test guest_msvc_thread_create`.
//! The test builds the original witness with native ARM64 clang and lld.
//! To build the image separately, run
//! `sh fixtures/pe/msvc-thread-create/build.sh OUTPUT`.
//!
//! The witness covers the startup handoff, a worker waiting for the creator
//! to continue, the signed exit status consumed through the descriptor through
//! `_Thrd_join`, the automatic condition notification delivery, the
//! descriptor lifetime and the failure answers for invalid arguments.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn thrd_create_handoff_and_completion_follow_the_microsoft_contract() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-thread-create-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/msvc-thread-create/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original thread-create witness");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let image = std::fs::read(output.join("msvc-thread-create.exe")).expect("read the compiled PE");
    let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect PE imports");
    assert_eq!(probe.import_error, None);
    for symbol in ["_Thrd_create", "_Thrd_join"] {
        assert!(
            probe.imports.iter().any(|import| {
                import.dll.eq_ignore_ascii_case("msvcp140.dll") && import.symbol == symbol
            }),
            "missing msvcp140.dll!{symbol}"
        );
    }

    // Several quanta: the handoff and the notification drain hold however
    // the scheduler interleaves the creator and the worker.
    for quantum in [1, 7, 64] {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state
            .set_program_arguments(&["msvc-thread-create.exe"])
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
            quantum,
            |_| {},
        )
        .unwrap_or_else(|error| panic!("thread-create witness at quantum {quantum}: {error}"));
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "quantum {quantum}: {}",
            String::from_utf8_lossy(&state.standard_error())
        );
        assert_eq!(state.exit_status(), Some(0), "quantum {quantum}");
        assert_eq!(state.open_handle_count(), 0, "quantum {quantum}");
    }

    std::fs::remove_dir_all(&output).expect("remove generated fixture images");
}
