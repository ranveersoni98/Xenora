// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end execution of native-LLVM-linked PE32+ delay import thunks.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::import_table::ImportName;
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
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
                let bytes: Arc<[u8]> = fs::read(directory.join(provider)).unwrap().into();
                store.insert(MODULE, bytes, &registry).unwrap();
            }
            state.set_provisioned_modules(store);
            let result = run_synthetic_startup_scheduled(
                &image,
                StartupLayout {
                    image_base: 0x2_5000_0000,
                    stack_top: 0x2_0001_0000,
                    tls_base: 0x3_0000_0000,
                },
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
        }
    }
}
