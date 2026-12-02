// SPDX-License-Identifier: GPL-3.0-or-later

//! Compiled multi-threaded chunked-streaming guest through overlapped I/O and
//! paging-backed shared memory mappings.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn compiled_streaming_guest_decompresses_shared_chunks_across_threads() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("stream-archive-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compat_fixtures/build-stream-archive.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&directory)
        .output()
        .expect("build the original streaming archive guest");
    assert!(
        build.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let bytes = std::fs::read(directory.join("stream-archive.exe")).unwrap();
    let inspected = probe_pe_bytes(&bytes, &ProbeConfig::default()).expect("inspect the guest PE");
    assert_eq!(inspected.import_error, None);
    for symbol in [
        "CreateFileW",
        "CreateIoCompletionPort",
        "ReadFile",
        "WriteFile",
        "GetQueuedCompletionStatus",
        "CreateFileMappingA",
        "MapViewOfFile",
        "CreateThread",
        "WaitForSingleObject",
        "GetExitCodeThread",
        "UnmapViewOfFile",
        "CloseHandle",
        "GetLastError",
        "GetTickCount64",
    ] {
        assert!(
            inspected
                .imports
                .iter()
                .any(|entry| entry.dll.eq_ignore_ascii_case("kernel32.dll")
                    && entry.symbol == symbol),
            "guest must import kernel32.dll!{symbol}"
        );
    }

    for quantum in [1, 64] {
        let started = Instant::now();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let result = run_synthetic_startup_scheduled(
            &bytes,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            Arc::clone(&state),
            60_000_000,
            quantum,
            |_| {},
        )
        .expect("start the original streaming archive guest");

        assert_eq!(
            (
                result.execution.exit_reason,
                state.exit_status(),
                state.open_handle_count(),
            ),
            (ExitReason::ProcessExit(0), Some(0), 0),
            "quantum {quantum}; instructions {} after {:?}",
            result.execution.instructions_executed,
            started.elapsed(),
        );
        assert!(
            result.execution.instructions_executed < 60_000_000,
            "quantum {quantum}"
        );
        eprintln!(
            "streaming archive quantum {quantum}: {} guest instructions in {:?}",
            result.execution.instructions_executed,
            started.elapsed(),
        );
    }
}
