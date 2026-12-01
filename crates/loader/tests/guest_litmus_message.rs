// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding guest stressing the message-passing litmus pattern
//! through the deterministic cooperative guest scheduler.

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
            .join(format!("litmus-message-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/compat_fixtures/build-litmus-message.sh");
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
    std::fs::read(output.join("litmus-message.exe")).unwrap()
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|window| window == needle)
}

fn assert_locked_publication_encodings(bytes: &[u8]) {
    // The producer and consumer both use LOCK CMPXCHG on a qword flag. Their
    // REX bytes differ because the current compilation keeps one replacement
    // value in an extended register.
    for (name, needle) in [
        ("producer lock cmpxchg", &[0xF0, 0x4C, 0x0F, 0xB1]),
        ("consumer lock cmpxchg", &[0xF0, 0x48, 0x0F, 0xB1]),
    ] {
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
    .expect("start the message-passing litmus guest");
    (
        result.execution.exit_reason,
        result.execution.instructions_executed,
        state.open_handle_count(),
    )
}

#[test]
fn compiled_litmus_message_guest_completes_at_scheduler_quantum_boundaries() {
    let bytes = fixture();
    let report = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    assert_locked_publication_encodings(&bytes);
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
