// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end execution of native-LLVM-linked PE32+ delay import thunks.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::import_table::ImportName;
use xenora_loader::imports::ENTRY_RETURN;
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::reloc::apply_relocations;
use xenora_loader::scheduler::{Outcome, Scheduler};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    CpuState, ExitReason, GuestMemory, ImportRegistry, MemoryPermissions, MockClock, ParsedPe,
    ServicesState, register_standard_services,
};

const MODULE: &str = "xenora_delay.dll";
const PROVIDER: &str = "xenora_delay.dll";
const MISSING_EXPORT: &str = "xenora_delay_missing.dll";
const CONSUMER: &str = "delay-consumer.exe";

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/delay-runtime")
}

#[test]
fn compiler_linked_import_tables_separate_ordinary_and_delayed_slots() {
    let bytes = fs::read(fixtures().join(CONSUMER)).unwrap();
    let report = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    assert_eq!(report.delay_import_error, None);
    assert_eq!(report.imports.len(), 6);
    assert!(
        report
            .imports
            .iter()
            .all(|entry| entry.dll == "kernel32.dll")
    );
    let imports: Vec<_> = report
        .delayed_imports
        .iter()
        .map(|entry| (entry.dll.as_str(), entry.import_name.clone()))
        .collect();
    assert_eq!(
        imports,
        [
            (MODULE, ImportName::Name("DelayNamed".into())),
            (MODULE, ImportName::Ordinal(7)),
            (
                "xenora_unused_delay.dll",
                ImportName::Name("DelayUnused".into())
            ),
        ]
    );
}

// Public CLI maps the executable at a nonpreferred base and uses the ordinary
// runtime module admission boundary. The exact exit codes are guest witnesses.
#[test]
fn compiler_linked_delay_imports_run_through_cli() {
    for (provider, skip, expected) in [
        (Some(PROVIDER), false, 70),
        (None, true, 10),
        (None, false, 21),
        (Some(MISSING_EXPORT), false, 22),
    ] {
        let directory = fixtures();
        let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
        // This matrix witnesses explicit provisioned admission. Without
        // the opt-out, the delay-loaded provider beside the exe is
        // auto-packaged instead (see the auto-discovery test below).
        command.env("XENORA_NO_AUTO_PACKAGE", "1");
        command
            .args(["run", "--experimental", "--max-steps", "200000"])
            .args(["--wall-seconds", "10", "--pe"])
            .arg(directory.join(CONSUMER));
        if let Some(provider) = provider {
            command
                .arg("--module")
                .arg(format!("{MODULE}={}", directory.join(provider).display()));
        }
        if skip {
            command.args(["--", "skip"]);
        }
        let output = command
            .output()
            .expect("run the original delay import fixture");
        assert_eq!(
            output.status.code(),
            Some(expected),
            "provider={provider:?}, skip={skip}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn delay_loaded_title_dll_beside_the_exe_is_auto_packaged() {
    // No --module and no --package: the delay-load directory names
    // xenora_delay.dll, a title DLL sitting beside the exe, so discovery
    // admits it as a package module eagerly. The consumer's entry witness
    // requires delay providers to begin unloaded, so an eagerly mapped
    // provider is observable as guest exit 11 (GetModuleHandleA found it).
    let output = Command::new(env!("CARGO_BIN_EXE_xenora"))
        .args(["run", "--experimental", "--trace", "--max-steps", "200000"])
        .args(["--wall-seconds", "10", "--pe"])
        .arg(fixtures().join(CONSUMER))
        .output()
        .expect("run the original delay import fixture");
    assert_eq!(
        output.status.code(),
        Some(11),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("trace auto package module xenora_delay.dll"),
        "{stderr}"
    );
}

fn instance(provider: Option<&str>, skip: bool) -> (Arc<ServicesState>, ImportRegistry) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let arguments = if skip {
        vec![CONSUMER, "skip"]
    } else {
        vec![CONSUMER]
    };
    state.set_program_arguments(&arguments).unwrap();
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let mut store = ProvisionedModuleStore::new();
    if let Some(provider) = provider {
        store
            .insert(
                MODULE,
                fs::read(fixtures().join(provider)).unwrap(),
                &registry,
            )
            .unwrap();
    }
    state.set_provisioned_modules(store);
    (state, registry)
}

fn layout() -> StartupLayout {
    StartupLayout {
        image_base: 0x2_5000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    }
}

fn interpreted_fixture(image: &[u8], registry: &mut ImportRegistry) -> (GuestMemory, CpuState) {
    // The consumer is a TLS-free EXE that never inspects the main image
    // catalog or unwinds exceptions. Prepare its checked PE mapping and
    // rebase with the public loader primitives, then use the same scheduler
    // and registry for every guest instruction and runtime import.
    let layout = layout();
    let pe = ParsedPe::parse(image).unwrap();
    let mut memory = GuestMemory::new();
    let entry = pe
        .map_into_memory(image, &mut memory, layout.image_base)
        .unwrap()
        .unwrap();
    assert!(
        apply_relocations(&pe, image, layout.image_base, &mut memory)
            .unwrap()
            .applied_dir64
            > 0
    );
    let teb = layout.teb_range().unwrap();
    let gs_base = teb.start;
    let stack = layout.stack_range(Some(image)).unwrap();
    let stack_base = stack.start;
    for range in [stack, layout.tls_array_range().unwrap(), teb] {
        memory
            .map_region(
                range.start,
                (range.end - range.start) as usize,
                MemoryPermissions::READ_WRITE,
            )
            .unwrap();
    }
    memory.write_u64(gs_base + 0x08, layout.stack_top).unwrap();
    memory.write_u64(gs_base + 0x10, stack_base).unwrap();
    memory.write_u64(gs_base + 0x30, gs_base).unwrap();
    memory.write_u64(gs_base + 0x58, layout.tls_base).unwrap();
    assert_eq!(
        registry
            .bind_imports(&pe, image, layout.image_base, &mut memory)
            .unwrap(),
        6
    );
    let rsp = layout.stack_top - 40;
    memory.write_u64(rsp, ENTRY_RETURN).unwrap();
    let mut cpu = CpuState::new(entry, rsp);
    cpu.gs_base = gs_base;
    (memory, cpu)
}

#[test]
fn compiler_linked_delay_imports_survive_rebased_startup_and_scheduler_quanta() {
    let directory = fixtures();
    let image = fs::read(directory.join(CONSUMER)).unwrap();
    for quantum in [1, 64, 1024] {
        for (provider, skip, expected) in [
            (Some(PROVIDER), false, 70),
            (None, true, 10),
            (None, false, 21),
            (Some(MISSING_EXPORT), false, 22),
        ] {
            let (state, registry) = instance(provider, skip);
            let result = run_synthetic_startup_scheduled(
                &image,
                layout(),
                registry,
                Arc::clone(&state),
                200_000,
                quantum,
                |_| {},
            )
            .unwrap();
            assert_eq!(result.bound_imports, 6);
            assert!(result.dbt_metrics.native_bytes_emitted > 0);
            assert_eq!(
                result.execution.exit_reason,
                ExitReason::ProcessExit(expected),
                "provider={provider:?}, skip={skip}, quantum={quantum}"
            );
            assert_eq!(state.exit_status(), Some(expected));

            let (state, mut registry) = instance(provider, skip);
            let (mut memory, cpu) = interpreted_fixture(&image, &mut registry);
            let report = Scheduler::new(state.clone(), quantum)
                .run_interpreter(&registry, &mut memory, &cpu, 200_000)
                .unwrap();
            assert!(
                matches!(report.outcome, Outcome::Fault { reason: ExitReason::ProcessExit(status), .. } if status == expected),
                "interpreter provider={provider:?}, skip={skip}, quantum={quantum}: {:?}",
                report.outcome
            );
            assert_eq!(state.exit_status(), Some(expected));
        }
    }
}
