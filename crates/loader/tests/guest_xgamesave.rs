// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end local XUser/XGameSave witnesses. A writer process commits two
//! blobs, then a fresh guest VM over the same host root reads them back and
//! exercises enumeration, lifetime and negative paths.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::gaming_runtime::register_synthetic_lifecycle;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup, run_synthetic_startup_interpreted_scheduled,
};

const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_4000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};

fn fixture(name: &str) -> Vec<u8> {
    static OUTPUT: OnceLock<PathBuf> = OnceLock::new();
    let output = OUTPUT.get_or_init(|| {
        let output = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("xgamesave-fixture-{}", std::process::id()));
        let build = Command::new("sh")
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../tests/compat_fixtures/build-xgamesave-guest.sh"),
            )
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
    std::fs::read(output.join(name)).unwrap()
}

fn save_root(test: &str) -> PathBuf {
    let unique = format!(
        "xenora-xgamesave-test-{test}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    std::env::temp_dir().join(unique)
}

#[derive(Clone, Copy)]
enum Engine {
    Dbt,
    Interpreter,
}

fn run_guest(bytes: &[u8], root: &Path, engine: Engine) -> ExitReason {
    let clock = Arc::new(MockClock::new(0));
    let state = Arc::new(ServicesState::new(clock));
    assert!(state.set_save_root(root));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    register_synthetic_lifecycle(&mut registry, Arc::clone(&state));
    let counted_state = Arc::clone(&state);
    registry.register("xenora-save-test.dll", "OpenHandleCount", move |_, _, _| {
        Ok(counted_state.open_handle_count() as u64)
    });
    match engine {
        Engine::Dbt => run_synthetic_startup(bytes, LAYOUT, registry, 2_000_000),
        Engine::Interpreter => run_synthetic_startup_interpreted_scheduled(
            bytes,
            LAYOUT,
            registry,
            state,
            2_000_000,
            64,
            |_| {},
        ),
    }
    .unwrap()
    .execution
    .exit_reason
}

#[test]
fn xgamesave_blobs_survive_a_fresh_guest_instance() {
    let writer = fixture("xgamesave-write.exe");
    let reader = fixture("xgamesave-read.exe");
    for (name, engine) in [("dbt", Engine::Dbt), ("interpreter", Engine::Interpreter)] {
        let root = save_root(&format!("roundtrip-{name}"));
        assert_eq!(
            run_guest(&writer, &root, engine),
            ExitReason::ProcessExit(0),
            "{name} writer"
        );
        assert_eq!(
            run_guest(&reader, &root, engine),
            ExitReason::ProcessExit(0),
            "{name} reader"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn xgamesave_async_variants_complete_and_roundtrip_payloads() {
    let fixture = fixture("xgamesave-async.exe");
    for (name, engine) in [("dbt", Engine::Dbt), ("interpreter", Engine::Interpreter)] {
        let root = save_root(&format!("async-{name}"));
        assert_eq!(
            run_guest(&fixture, &root, engine),
            ExitReason::ProcessExit(0),
            "{name} async witness"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
