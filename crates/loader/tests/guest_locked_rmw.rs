// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding guest stressing locked integer read-modify-write
//! operations through the deterministic cooperative guest scheduler.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};

const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_4000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};

fn fixture() -> Vec<u8> {
    static OUTPUT: OnceLock<PathBuf> = OnceLock::new();
    let output = OUTPUT.get_or_init(|| {
        let output = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("locked-rmw-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/compat_fixtures/build-locked-rmw.sh");
        let build = Command::new("sh")
            .arg(script)
            .arg(&output)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        output
    });
    std::fs::read(output.join("locked-rmw.exe")).unwrap()
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|window| window == needle)
}

fn assert_representative_locked_rmw_encodings(bytes: &[u8]) {
    // Exact encodings in the current freestanding fixture. The operation set,
    // rather than the exact RIP displacement, is what matters here.
    let cases: &[(&str, &[u8])] = &[
        ("lock inc byte", &[0xF0, 0xFE, 0x05]),
        ("lock inc word", &[0x66, 0xF0, 0xFF, 0x05]),
        ("lock inc dword", &[0xF0, 0xFF, 0x05]),
        ("lock inc qword", &[0xF0, 0x48, 0xFF, 0x05]),
        ("lock or dword", &[0xF0, 0x09, 0x05]),
        ("lock and dword", &[0xF0, 0x21, 0x15]),
        ("lock xor dword", &[0xF0, 0x31, 0x05]),
        ("xchg dword", &[0x87, 0x05]),
        ("lock cmpxchg dword", &[0xF0, 0x0F, 0xB1, 0x0D]),
    ];
    for &(name, needle) in cases {
        assert!(
            contains(bytes, needle),
            "fixture contains no {name} encoding"
        );
    }
}

fn run(bytes: &[u8], quantum: usize) -> (ExitReason, usize, usize) {
    let clock = Arc::new(MockClock::new(0));
    let state = Arc::new(ServicesState::new(clock));
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let result = run_synthetic_startup_scheduled(
        bytes,
        LAYOUT,
        imports,
        Arc::clone(&state),
        30_000_000,
        quantum,
        |_| {},
    )
    .expect("start the locked-RMW guest");
    (
        result.execution.exit_reason,
        result.execution.instructions_executed,
        state.open_handle_count(),
    )
}

#[test]
fn compiled_locked_rmw_guest_completes_at_scheduler_quantum_boundaries() {
    let bytes = fixture();
    let report = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    assert_representative_locked_rmw_encodings(&bytes);
    for quantum in [1, 64, 1024] {
        let (exit, instructions, handles) = run(&bytes, quantum);
        assert_eq!(
            (exit, handles),
            (ExitReason::ProcessExit(0), 0),
            "quantum {quantum}; {instructions} guest instructions"
        );
        assert!(instructions < 30_000_000, "quantum {quantum}");
        println!("quantum {quantum}: {instructions} guest instructions");
    }
}
