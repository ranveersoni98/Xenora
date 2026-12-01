// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding guest exercising compiled BMI1/BMI2 scalar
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

fn has_three_byte_vex_opcode(bytes: &[u8], opcode: u8) -> bool {
    bytes
        .windows(4)
        .any(|window| window[0] == 0xC4 && window[3] == opcode)
}

fn has_bzhi_encoding(bytes: &[u8]) -> bool {
    // BZHI uses the same 0xF5 opcode byte as PDEP/PEXT but the no-prefix
    // scalar VEX form: VEX.L is zero and VEX.pp is zero. VEX.W and vvvv vary.
    bytes
        .windows(4)
        .any(|window| window[0] == 0xC4 && window[3] == 0xF5 && window[2] & 0x07 == 0)
}

fn assert_bmi_encoding_evidence(bytes: &[u8]) {
    // VEX opcode bytes used by the fixture: ANDN; BEXTR/SHLX/SHRX/SARX;
    // BLSI/BLSMSK/BLSR; MULX; PDEP/PEXT; RORX. Register and operand details
    // differ because clang chooses allocation, but these opcode bytes only
    // appear here as part of three-byte VEX encodings.
    for (name, opcode) in [
        ("ANDN", 0xF2),
        ("BEXTR/shift", 0xF7),
        ("BLS", 0xF3),
        ("MULX", 0xF6),
        ("PDEP/PEXT", 0xF5),
        ("RORX", 0xF0),
    ] {
        assert!(
            has_three_byte_vex_opcode(bytes, opcode),
            "fixture contains no VEX {name} encoding"
        );
    }
    assert!(
        has_bzhi_encoding(bytes),
        "fixture contains no scalar no-prefix VEX BZHI encoding"
    );
    assert!(
        contains(bytes, &[0xF3, 0x0F, 0xBC]),
        "fixture contains no TZCNT encoding"
    );
    assert!(
        contains(bytes, &[0xF3, 0x0F, 0xBD]),
        "fixture contains no LZCNT encoding"
    );
}

#[test]
fn compiled_bmi_guest_executes_exact_scalar_vectors() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("bmi-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/compat_fixtures/build-bmi.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original BMI guest");
    assert!(
        build.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let bytes = std::fs::read(output.join("bmi.exe")).unwrap();
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    assert_bmi_encoding_evidence(&bytes);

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
    .expect("run the original BMI guest");
    assert!(result.dbt_metrics.native_bytes_emitted > 0);
    assert_eq!(
        (result.execution.exit_reason, state.exit_status()),
        (ExitReason::ProcessExit(0), Some(0))
    );
}
