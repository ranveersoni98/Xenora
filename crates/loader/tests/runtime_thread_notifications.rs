// SPDX-License-Identifier: GPL-3.0-or-later

//! Public loader notifications from source-built guest PE files.

use std::{fs, path::Path, process::Command, sync::Arc};
use xenora_loader::cpu::CpuState;
use xenora_loader::imports::ENTRY_RETURN;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::pe::ParsedPe;
use xenora_loader::scheduler::{Outcome, Scheduler};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

const ROOT: &str = "runtime-thread-notifications.exe";
const DLL: &str = "xenora_runtime_thread_notifications.dll";

fn instance(provider: &Arc<[u8]>) -> (Arc<ServicesState>, ImportRegistry) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut store = ProvisionedModuleStore::new();
    store.insert(DLL, Arc::clone(provider), &registry).unwrap();
    state.set_provisioned_modules(store);
    (state, registry)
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
            (region.end - region.start) as usize,
            MemoryPermissions::READ_WRITE,
        )
        .unwrap();
}

fn interpreter_fixture(image: &[u8], registry: &mut ImportRegistry) -> (GuestMemory, CpuState) {
    // Explicit initial context for this TLS-free EXE at its preferred PE
    // base. The loaded DLL's TLS is prepared by the actual runtime loader.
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

#[test]
fn callbacks_observe_the_lifetime_and_tls_of_the_actual_guest_thread() {
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "runtime-thread-notifications-{}",
        std::process::id()
    ));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/runtime-thread-notifications/build.sh");
    let build = Command::new("sh").arg(script).arg(&out).output().unwrap();
    assert!(
        build.status.success(),
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let image = fs::read(out.join(ROOT)).unwrap();
    let provider: Arc<[u8]> = fs::read(out.join(DLL)).unwrap().into();

    for quantum in [1, 7, 64, 1024] {
        let (state, registry) = instance(&provider);
        let result = run_synthetic_startup_scheduled(
            &image,
            layout(),
            registry,
            Arc::clone(&state),
            400_000,
            quantum,
            |_| {},
        )
        .unwrap();
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "DBT quantum {quantum}"
        );
        assert_eq!(state.open_handle_count(), 0);

        let (state, mut registry) = instance(&provider);
        let (mut memory, cpu) = interpreter_fixture(&image, &mut registry);
        let report = Scheduler::new(Arc::clone(&state), quantum)
            .run_interpreter(&registry, &mut memory, &cpu, 400_000)
            .unwrap();
        assert!(
            matches!(
                report.outcome,
                Outcome::Fault {
                    reason: ExitReason::ProcessExit(0),
                    ..
                }
            ),
            "interpreter quantum {quantum}: {:?}",
            report.outcome
        );
        assert_eq!(state.open_handle_count(), 0);

        let (state, registry) = instance(&provider);
        state.set_environment_variable("XENORA_MAIN_EXIT_ONLY", Some("1"));
        let result = run_synthetic_startup_scheduled(
            &image,
            layout(),
            registry,
            Arc::clone(&state),
            400_000,
            quantum,
            |_| {},
        )
        .unwrap();
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::Halt,
            "DBT main ExitThread quantum {quantum}"
        );
        assert_eq!(
            state
                .environment_variable_value("XENORA_MAIN_EXIT_WITNESS")
                .as_deref(),
            Some("ok")
        );

        let (state, mut registry) = instance(&provider);
        state.set_environment_variable("XENORA_MAIN_EXIT_ONLY", Some("1"));
        let (mut memory, cpu) = interpreter_fixture(&image, &mut registry);
        let report = Scheduler::new(Arc::clone(&state), quantum)
            .run_interpreter(&registry, &mut memory, &cpu, 400_000)
            .unwrap();
        assert_eq!(report.outcome, Outcome::AllThreadsExited);
        assert_eq!(
            state
                .environment_variable_value("XENORA_MAIN_EXIT_WITNESS")
                .as_deref(),
            Some("ok")
        );
    }

    // An explicit main ExitThread can stop on the total budget while its DLL
    // detach callback is still active. Resume the exact published context at
    // one instruction per invocation; the continuation and notification lock
    // must survive each scheduler attachment until clean completion.
    let (state, mut registry) = instance(&provider);
    state.set_environment_variable("XENORA_MAIN_EXIT_ONLY", Some("1"));
    let (mut memory, mut cpu) = interpreter_fixture(&image, &mut registry);
    let scheduler = Scheduler::new(state.clone(), 1);
    let mut finished = false;
    for _ in 0..400_000 {
        let report = scheduler
            .run_interpreter(&registry, &mut memory, &cpu, 1)
            .unwrap();
        match report.outcome {
            Outcome::BudgetExhausted => cpu = report.main,
            Outcome::AllThreadsExited => {
                finished = true;
                break;
            }
            other => panic!("split main-thread notification: {other:?}"),
        }
    }
    assert!(finished, "split main-thread notification never completed");
    assert_eq!(
        state
            .environment_variable_value("XENORA_MAIN_EXIT_WITNESS")
            .as_deref(),
        Some("ok")
    );
    fs::remove_dir_all(out).unwrap();
}
