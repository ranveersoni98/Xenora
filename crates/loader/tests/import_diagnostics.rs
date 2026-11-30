// SPDX-License-Identifier: GPL-3.0-or-later

//! Structured missing-import diagnostics validated with originally authored
//! PE and DLL fixtures. Rebuild with
//! `fixtures/pe/import-diagnostics/build.sh`. No Windows, Xbox, game-execution
//! or independent-acceptance claim is made; these are local Apple Silicon
//! observations of Xenora's own loader.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportKind;
use xenora_loader::imports::{ImportDiagnosticStatus, ImportError, ImportRegistry, ServiceStatus};
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::package::PackageStartupError;
use xenora_loader::pe::ParsedPe;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{PackageStartupLayout, run_package_startup};

fn build_fixture() -> PathBuf {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/import-diagnostics/build.sh");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("import-diagnostics-{}", std::process::id()));
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native import-diagnostics fixture builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    directory
}

fn standard_registry() -> ImportRegistry {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    registry
}

#[test]
fn missing_import_from_a_compiled_guest_is_reported_exactly() {
    let directory = build_fixture();
    let bytes = fs::read(directory.join("import-diag-MISSING.exe")).unwrap();
    let pe = ParsedPe::parse(&bytes).unwrap();
    let mut memory = pe.load_into_memory(&bytes).unwrap().memory;
    let mut registry = standard_registry();

    // Normal rejection is preserved: the image is not bound and no slot is
    // silently given a fabricated value.
    let error = registry
        .bind_imports(&pe, &bytes, pe.image_base, &mut memory)
        .unwrap_err();
    assert_eq!(
        error,
        ImportError::UnresolvedImport {
            module: "xenora_absent.dll".to_owned(),
            symbol: "AbsentName".to_owned(),
        }
    );

    let diagnostics = registry.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let missing = &diagnostics[0];
    assert_eq!(missing.module, "xenora_absent.dll");
    assert_eq!(missing.symbol, "AbsentName");
    assert_eq!(missing.kind, ImportKind::Name);
    assert!(missing.iat_rva.is_some());
    assert_eq!(missing.image, None);
    assert_eq!(missing.status, ImportDiagnosticStatus::Missing);
}

#[test]
fn invoked_explicit_stub_is_reported_and_never_returns_a_value() {
    let directory = build_fixture();
    let bytes = fs::read(directory.join("import-diag-TRAP.exe")).unwrap();
    let mut registry = standard_registry();
    registry.register_with_status(
        "xenora_trap.dll",
        "TrapMe",
        ServiceStatus::Stub,
        |_, _, _| Err(ExitReason::IllegalInstruction(0xFE)),
    );
    let log = registry.diagnostic_log();

    let result = run_synthetic_startup(
        &bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        2_000_000,
    )
    .expect("the original guest starts");
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::IllegalInstruction(0xFE)
    );

    let diagnostics = log.snapshot();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let observed = &diagnostics[0];
    assert_eq!(observed.module, "xenora_trap.dll");
    assert_eq!(observed.symbol, "TrapMe");
    assert_eq!(observed.kind, ImportKind::Name);
    assert_eq!(observed.status, ImportDiagnosticStatus::UnsupportedStub);
    // The diagnostic layer did not turn the unsupported call into success.
    assert!(matches!(
        result.execution.exit_reason,
        ExitReason::IllegalInstruction(0xFE)
    ));
}

#[test]
fn package_missing_import_reports_the_owning_image() {
    let directory = build_fixture();
    let read = |name: &str| fs::read(directory.join(name)).unwrap();
    let images = [
        read("import-diag-package.exe"),
        read("xenora_diag_library.dll"),
    ];
    let package = [
        PackageModule {
            file_name: "import-diag-package.exe",
            bytes: &images[0],
        },
        PackageModule {
            file_name: "xenora_diag_library.dll",
            bytes: &images[1],
        },
    ];
    let layout = PackageStartupLayout {
        arena: ModuleLayoutArena {
            base: 0x1_0000_0000,
            size: 0x1000_0000,
        },
        stack_top: 0x2_0001_0000,
        thread_tls_base: 0x3_0000_0000,
    };
    let services = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, services);

    let result = run_package_startup(&package, layout, 0, registry, 20_000, None);
    let PackageStartupError::UnresolvedImports(diagnostics) = result.err().unwrap() else {
        panic!("the package with an absent DLL import must be refused");
    };
    let missing: Vec<_> = diagnostics
        .unresolved_imports()
        .filter(|import| import.symbol.to_string() == "AbsentFromLibrary")
        .collect();
    assert_eq!(missing.len(), 1, "{:?}", diagnostics.imports);
    assert_eq!(
        missing[0].requested_module.to_ascii_lowercase(),
        "xenora_absent.dll"
    );
    assert_eq!(missing[0].file_name, "xenora_diag_library.dll");
}
