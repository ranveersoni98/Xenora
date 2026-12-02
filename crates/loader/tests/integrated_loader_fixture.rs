// SPDX-License-Identifier: GPL-3.0-or-later

//! Source-built PE loader integration, covering native DBT and the interpreter.
//! The original fixture's checks use public PE/Win32 contracts under Xenora.

use std::{fs, path::Path, process::Command, sync::Arc};
use xenora_loader::cpu::CpuState;
use xenora_loader::imports::ENTRY_RETURN;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::pe::ParsedPe;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::scheduler::{Outcome, Scheduler};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

const EXE: &str = "integrated-loader.exe";
const ROOT: &str = "xenora_integrated_root.dll";
const PROVIDER: &str = "xenora_integrated_provider.dll";

fn instance(root: &Arc<[u8]>, provider: &Arc<[u8]>) -> (Arc<ServicesState>, ImportRegistry) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut store = ProvisionedModuleStore::new();
    store.insert(ROOT, Arc::clone(root), &registry).unwrap();
    store
        .insert(PROVIDER, Arc::clone(provider), &registry)
        .unwrap();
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
    // Construct the entry context for the TLS-free executable with the public
    // checked PE mapper. Runtime TLS setup and calls belong to the loader.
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

fn assert_shutdown(state: &ServicesState) {
    assert_eq!(state.exit_status(), Some(0));
    assert_eq!(state.open_handle_count(), 0);
    assert_eq!(
        state
            .environment_variable_value("XENORA_INTEGRATED_ROOT")
            .as_deref(),
        Some("s")
    );
    assert_eq!(
        state
            .environment_variable_value("XENORA_INTEGRATED_PROVIDER")
            .as_deref(),
        Some("d")
    );
}

#[test]
fn worker_tls_runtime_loading_and_delay_imports_share_a_guest_lifecycle() {
    let out = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("integrated-loader-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/integrated-loader/build.sh");
    let build = Command::new("sh").arg(script).arg(&out).output().unwrap();
    assert!(
        build.status.success(),
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let image = fs::read(out.join(EXE)).unwrap();
    let root: Arc<[u8]> = fs::read(out.join(ROOT)).unwrap().into();
    let provider: Arc<[u8]> = fs::read(out.join(PROVIDER)).unwrap().into();

    // Verify that the linker emitted actual standard delay imports, including
    // the NONAME ordinal, and no eager import of the provider.
    assert!(ParsedPe::parse(&root).unwrap().size_of_image <= 0x10000);
    let report = probe_pe_bytes(&root, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    assert_eq!(report.delay_import_error, None);
    assert!(report.imports.iter().all(|entry| entry.dll != PROVIDER));
    let mut symbols: Vec<_> = report
        .delayed_imports
        .iter()
        .map(|entry| {
            assert_eq!(entry.dll, PROVIDER);
            entry.symbol.as_str()
        })
        .collect();
    symbols.sort_unstable();
    assert_eq!(symbols, ["NamedValue", "Ordinal#7"]);

    for quantum in [1, 7, 64, 1024] {
        let (state, registry) = instance(&root, &provider);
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
        assert_shutdown(&state);

        let (state, mut registry) = instance(&root, &provider);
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
        assert_shutdown(&state);
    }
}
