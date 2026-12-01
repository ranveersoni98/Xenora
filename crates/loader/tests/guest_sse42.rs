// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding guest exercising compiled SSE4.2 CRC32, packed
//! compare and string compare instructions through the normal loader startup
//! and ARM64 DBT.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|window| window == needle)
}

fn assert_sse42_encoding_evidence(bytes: &[u8]) {
    for (name, needle) in [
        ("CRC32 byte", &[0xF2, 0x0F, 0x38, 0xF0][..]),
        ("CRC32 word", &[0x66, 0xF2, 0x0F, 0x38, 0xF1][..]),
        ("CRC32 dword", &[0xF2, 0x0F, 0x38, 0xF1][..]),
        ("CRC32 qword", &[0xF2, 0x48, 0x0F, 0x38, 0xF1][..]),
        ("PCMPGTQ", &[0x66, 0x0F, 0x38, 0x37][..]),
        ("PCMPESTRI", &[0x66, 0x0F, 0x3A, 0x61][..]),
        ("PCMPISTRI", &[0x66, 0x0F, 0x3A, 0x63][..]),
    ] {
        assert!(
            contains(bytes, needle),
            "fixture contains no {name} encoding"
        );
    }
}

#[test]
fn compiled_sse42_guest_executes_exact_vectors() {
    let output =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sse42-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/compat_fixtures/build-sse42.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original SSE4.2 guest");
    assert!(
        build.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let bytes = std::fs::read(output.join("sse42.exe")).unwrap();
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    assert_sse42_encoding_evidence(&bytes);

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let result = run_synthetic_startup(
        &bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        1_000_000,
    )
    .expect("run the original SSE4.2 guest");
    assert!(result.dbt_metrics.native_bytes_emitted > 0);
    assert_eq!(
        (result.execution.exit_reason, state.exit_status()),
        (ExitReason::ProcessExit(0), Some(0))
    );
}
