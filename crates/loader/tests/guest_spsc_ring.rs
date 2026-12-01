// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding guest stressing single-producer/single-consumer
//! ring-buffer publication through the deterministic cooperative guest scheduler.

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
            .join(format!("spsc-ring-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/compat_fixtures/build-spsc-ring.sh");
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
    std::fs::read(output.join("spsc-ring.exe")).unwrap()
}

fn contains(bytes: &[u8], needle: &[u8]) -> usize {
    bytes
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

fn assert_locked_index_publication_encodings(bytes: &[u8]) {
    // Each sequentially consistent qword index store is an XCHG with memory,
    // which is implicitly locked on x86-64. One publishes the producer head
    // after the payload store and one publishes the consumer tail after the
    // payload read.
    let xchg_qword_memory = [0x48, 0x87, 0x05];
    assert!(
        contains(bytes, &xchg_qword_memory) >= 2,
        "fixture does not contain separate producer/consumer locked index publications"
    );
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
        20_000_000,
        quantum,
        |_| {},
    )
    .expect("start the SPSC ring guest");
    (
        result.execution.exit_reason,
        result.execution.instructions_executed,
        state.open_handle_count(),
    )
}

#[test]
fn compiled_spsc_ring_guest_completes_at_scheduler_quantum_boundaries() {
    let bytes = fixture();
    let report = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    assert_locked_index_publication_encodings(&bytes);
    for quantum in [1, 64, 1024] {
        let (exit, instructions, handles) = run(&bytes, quantum);
        assert_eq!(
            (exit, handles),
            (ExitReason::ProcessExit(0), 0),
            "quantum {quantum}; {instructions} guest instructions"
        );
        assert!(instructions < 20_000_000, "quantum {quantum}");
        println!("quantum {quantum}: {instructions} guest instructions");
    }
}
