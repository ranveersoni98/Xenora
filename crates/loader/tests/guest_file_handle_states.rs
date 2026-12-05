// SPDX-License-Identifier: GPL-3.0-or-later

//! File handle states of the synthetic drive as original x86-64 PE guests see
//! them, on the interpreter and on the ARM64 translator: seeks without a high
//! pointer, handles with no file content behind them, and the C runtime beside
//! open kernel handles. The guest checks what each call answers and exits with
//! the failing line of `fixtures/pe/guest-file-handle-states/entry.c`.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, OnceLock};

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::ENTRY_RETURN;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;
use xenora_loader::scheduler::{Outcome, Scheduler};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[derive(Clone, Copy, Debug)]
enum Engine {
    Translator,
    Interpreter,
}

const ENGINES: [Engine; 2] = [Engine::Translator, Engine::Interpreter];

fn image() -> &'static [u8] {
    static IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("guest-file-handle-states-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/guest-file-handle-states/build.sh");
        let build = Command::new("sh")
            .arg(script)
            .arg(&output)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}{}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        let image = fs::read(output.join("guest-file-handle-states.exe")).unwrap();
        fs::remove_dir_all(&output).unwrap();
        image
    })
}

fn layout() -> StartupLayout {
    StartupLayout {
        image_base: 0x1_5000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    }
}

fn map(memory: &mut GuestMemory, region: std::ops::Range<u64>) {
    memory
        .map_region(
            region.start,
            usize::try_from(region.end - region.start).unwrap(),
            MemoryPermissions::READ_WRITE,
        )
        .unwrap();
}

/// The initial context of this TLS-free executable at its preferred base.
fn interpreter_context(image: &[u8], registry: &mut ImportRegistry) -> (GuestMemory, CpuState) {
    let layout = layout();
    let pe = ParsedPe::parse(image).unwrap();
    assert_eq!(pe.image_base, layout.image_base);
    let mut loaded = pe.load_into_memory(image).unwrap();
    let memory = &mut loaded.memory;
    map(memory, layout.stack_range(Some(image)).unwrap());
    map(memory, layout.tls_array_range().unwrap());
    let teb = layout.teb_range().unwrap();
    let gs_base = teb.start;
    map(memory, teb);
    memory.write_u64(gs_base + 0x30, gs_base).unwrap();
    memory.write_u64(gs_base + 0x58, layout.tls_base).unwrap();
    registry
        .bind_imports(&pe, image, pe.image_base, memory)
        .unwrap();
    let rsp = layout.stack_top - 40;
    memory.write_u64(rsp, ENTRY_RETURN).unwrap();
    let mut cpu = CpuState::new(loaded.entry_point, rsp);
    cpu.gs_base = gs_base;
    (loaded.memory, cpu)
}

/// Runs a scenario in a fresh process state on one engine. It has to exit with
/// status 0 and close every handle.
fn run(engine: Engine, scenario: &str) {
    const QUANTUM: usize = 1024;
    const BUDGET: usize = 1_000_000;
    let image = image();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    state.set_environment_variable("XENORA_SCENARIO", Some(scenario));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let status = match engine {
        Engine::Translator => {
            let result = run_synthetic_startup_scheduled(
                image,
                layout(),
                registry,
                Arc::clone(&state),
                BUDGET,
                QUANTUM,
                |_| {},
            )
            .unwrap();
            match result.execution.exit_reason {
                ExitReason::ProcessExit(status) => status,
                other => panic!("{scenario} on {engine:?} stopped: {other:?}"),
            }
        }
        Engine::Interpreter => {
            let (mut memory, cpu) = interpreter_context(image, &mut registry);
            let report = Scheduler::new(Arc::clone(&state), QUANTUM)
                .run_interpreter(&registry, &mut memory, &cpu, BUDGET)
                .unwrap();
            match report.outcome {
                Outcome::Fault {
                    reason: ExitReason::ProcessExit(status),
                    ..
                } => status,
                other => panic!("{scenario} on {engine:?} stopped: {other:?}"),
            }
        }
    };
    assert_eq!(
        status, 0,
        "{scenario} on {engine:?} failed at entry.c:{status}"
    );
    assert_eq!(state.open_handle_count(), 0, "{engine:?} {scenario}");
}

fn on_both_engines(scenario: &str) {
    for engine in ENGINES {
        run(engine, scenario);
    }
}

#[test]
fn seeks_without_a_high_pointer_are_signed_and_stay_within_32_bits() {
    on_both_engines("seek");
}

#[test]
fn handles_without_file_content_answer_or_refuse() {
    on_both_engines("devices");
}

#[test]
fn the_c_runtime_leaves_a_file_a_kernel_handle_holds() {
    on_both_engines("held");
}

#[test]
fn a_handle_whose_file_was_removed_fails_instead_of_stopping_the_host() {
    on_both_engines("orphaned");
}
