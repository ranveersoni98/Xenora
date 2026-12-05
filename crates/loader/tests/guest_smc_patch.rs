// SPDX-License-Identifier: GPL-3.0-or-later

//! Adversarial cross-thread self-modifying-code witness: one worker executes
//! generated machine code in a loop while the main thread patches it on a
//! near page and a distant page, synchronizes with `FlushInstructionCache`
//! and a release store, and every subsequent call must observe the patch.
//! Under parallel native workers this is the conservative cross-worker SMC
//! boundary's hostile input.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup_scheduled, run_synthetic_startup_scheduled_parallel,
};

const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_4000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};

fn fixture() -> Vec<u8> {
    static OUTPUT: OnceLock<PathBuf> = OnceLock::new();
    let output = OUTPUT.get_or_init(|| {
        let output = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("smc-patch-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/compat_fixtures/build-smc-patch.sh");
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
    std::fs::read(output.join("smc-patch.exe")).unwrap()
}

fn run(bytes: &[u8], quantum: usize, parallel_workers: Option<usize>) -> (ExitReason, usize) {
    let clock = Arc::new(MockClock::new(0));
    let state = Arc::new(ServicesState::new(clock));
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let result = if let Some(workers) = parallel_workers {
        run_synthetic_startup_scheduled_parallel(
            bytes,
            LAYOUT,
            imports,
            Arc::clone(&state),
            40000000,
            quantum,
            workers,
            |_| {},
        )
    } else {
        run_synthetic_startup_scheduled(
            bytes,
            LAYOUT,
            imports,
            Arc::clone(&state),
            40000000,
            quantum,
            |_| {},
        )
    }
    .expect("start the SMC patch guest");
    (
        result.execution.exit_reason,
        result.execution.instructions_executed,
    )
}

#[test]
fn compiled_smc_patch_guest_completes_cooperatively() {
    let bytes = fixture();
    for quantum in [1, 64, 1024] {
        let (exit, instructions) = run(&bytes, quantum, None);
        assert_eq!(
            exit,
            ExitReason::ProcessExit(0),
            "quantum {quantum}; {instructions} guest instructions"
        );
        assert!(instructions < 40_000_000, "quantum {quantum}");
    }
}

#[test]
fn parallel_workers_observe_the_cross_thread_patch() {
    let bytes = fixture();
    for workers in [2, 4] {
        let (exit, instructions) = run(&bytes, 64, Some(workers));
        assert_eq!(
            exit,
            ExitReason::ProcessExit(0),
            "parallel workers {workers}; {instructions} guest instructions"
        );
        assert!(instructions < 40_000_000, "parallel workers {workers}");
    }
}
