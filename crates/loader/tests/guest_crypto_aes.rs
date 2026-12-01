// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding guest exercising compiled AES-NI round, key-generation,
//! inverse-mix and PCLMULQDQ instructions through normal loader startup and the
//! ARM64 DBT.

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

fn assert_crypto_encoding_evidence(bytes: &[u8]) {
    for (name, needle) in [
        ("AESENC", &[0x66, 0x0F, 0x38, 0xDC][..]),
        ("AESENCLAST", &[0x66, 0x0F, 0x38, 0xDD][..]),
        ("AESDEC", &[0x66, 0x0F, 0x38, 0xDE][..]),
        ("AESDECLAST", &[0x66, 0x0F, 0x38, 0xDF][..]),
        ("AESIMC", &[0x66, 0x0F, 0x38, 0xDB][..]),
        ("AESKEYGENASSIST", &[0x66, 0x0F, 0x3A, 0xDF][..]),
        ("PCLMULQDQ", &[0x66, 0x0F, 0x3A, 0x44][..]),
    ] {
        assert!(
            contains(bytes, needle),
            "fixture contains no {name} encoding"
        );
    }
}

#[test]
fn compiled_crypto_aes_guest_executes_exact_vectors() {
    let output =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("crypto-aes-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compat_fixtures/build-crypto-aes.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original AES/PCLMUL guest");
    assert!(
        build.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let bytes = std::fs::read(output.join("crypto-aes.exe")).unwrap();
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    assert_crypto_encoding_evidence(&bytes);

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
    .expect("run the original AES/PCLMUL guest");
    assert!(result.dbt_metrics.native_bytes_emitted > 0);
    assert_eq!(
        (result.execution.exit_reason, state.exit_status()),
        (ExitReason::ProcessExit(0), Some(0))
    );
}
