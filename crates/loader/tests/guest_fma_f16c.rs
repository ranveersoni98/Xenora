// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding guest exercising compiled 128-bit FMA3 and F16C
//! instructions through the normal loader startup and ARM64 DBT.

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

fn assert_fma_f16c_encoding_evidence(bytes: &[u8]) {
    // VEX map-2 opcode bytes used by the fixture. The second prefix byte varies
    // with operand width and embedded inversion bits, while these opcode bytes
    // identify the addition/subtraction and sign families exercised here.
    for (name, opcode) in [
        ("VFMADD", 0xA8),
        ("VFMSUB", 0xAA),
        ("VFNMADD", 0xAC),
        ("VFNMSUB", 0xAE),
    ] {
        assert!(
            bytes
                .windows(4)
                .any(|window| window[0] == 0xC4 && window[1] == 0xE2 && window[3] == opcode),
            "fixture contains no VEX {name} encoding"
        );
    }
    assert!(
        contains(bytes, &[0xC4, 0xE2, 0x79, 0x13]),
        "fixture contains no VCVTPh2PS encoding"
    );
    assert!(
        contains(bytes, &[0xC4, 0xE3, 0x79, 0x1D]),
        "fixture contains no VCVTPS2Ph encoding"
    );
}

#[test]
fn compiled_fma_f16c_guest_executes_exact_vectors() {
    let output =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("fma-f16c-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/compat_fixtures/build-fma-f16c.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original FMA/F16C guest");
    assert!(
        build.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let bytes = std::fs::read(output.join("fma-f16c.exe")).unwrap();
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    assert_fma_f16c_encoding_evidence(&bytes);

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
        2_000_000,
    )
    .expect("run the original FMA/F16C guest");
    assert!(result.dbt_metrics.native_bytes_emitted > 0);
    assert_eq!(
        (result.execution.exit_reason, state.exit_status()),
        (ExitReason::ProcessExit(0), Some(0))
    );
}
