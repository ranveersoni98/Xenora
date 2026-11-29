// SPDX-License-Identifier: GPL-3.0-or-later

//! Original GNU C++ DLLs with compiler-emitted thread-local storage.
//!
//! Run with native MinGW-w64 using `cargo test --locked --target
//! aarch64-apple-darwin -p xenora --test guest_gnu_dll_tls_destructor_boundary`.
//! The scalar control runs through the guest worker. The nontrivial variant
//! exposes the exact dependency that currently prevents guest entry.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;
use xenora_loader::import_table::ImportName;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::package::{
    ImportDisposition, ImportFailure, PackageStartupError, PackageStartupLayout,
    run_package_startup_with_entry_observer,
};
use xenora_loader::{ImportRegistry, MockClock, ServicesState, register_standard_services};

const PROVIDER: &str = "xenora_tls_object.dll";
const ROOT_IMAGE: &str = "tls-destructor.exe";
const DESTRUCTOR_MODULE: &str = "libstdc++-6.dll";
const DESTRUCTOR_SYMBOL: &str = "__cxa_thread_atexit";

fn run(directory: &Path, variant: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xenora"))
        .args([
            "run",
            "--experimental",
            "--startup-report",
            "--max-steps",
            "1000000",
            "--wall-seconds",
            "8",
            "--pe",
        ])
        .arg(directory.join(ROOT_IMAGE))
        .arg("--package")
        .arg(directory.join(variant).join(PROVIDER))
        .output()
        .expect("run the original C++ package")
}

fn report<'a>(output: &'a Output, stage: &str, expected_status: i32) -> &'a str {
    let diagnostics = std::str::from_utf8(&output.stderr).expect("UTF-8 startup diagnostics");
    assert_eq!(
        output.status.code(),
        Some(expected_status),
        "{stage}: stdout: {}\nstderr: {diagnostics}",
        String::from_utf8_lossy(&output.stdout),
    );
    let mut reports = diagnostics
        .lines()
        .filter_map(|line| line.strip_prefix("xenora-startup "));
    let record = reports
        .next()
        .unwrap_or_else(|| panic!("{stage}: missing startup report: {diagnostics}"));
    assert!(
        reports.next().is_none(),
        "{stage}: duplicate startup report"
    );
    assert!(
        record.contains(r#""protocol":"complete""#),
        "{stage}: {record}"
    );
    record
}

fn check_unresolved_destructor(directory: &Path) {
    let consumer = std::fs::read(directory.join(ROOT_IMAGE)).expect("read the generated EXE");
    let provider = std::fs::read(directory.join("destructor").join(PROVIDER))
        .expect("read the generated nontrivial DLL");
    let package = [
        PackageModule {
            file_name: ROOT_IMAGE,
            bytes: &consumer,
        },
        PackageModule {
            file_name: PROVIDER,
            bytes: &provider,
        },
    ];
    let layout = PackageStartupLayout {
        arena: ModuleLayoutArena {
            base: 0x1_4000_0000,
            size: 0x8000_0000,
        },
        stack_top: 0x2_0001_0000,
        thread_tls_base: 0x3_0000_0000,
    };
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let diagnostics = match run_package_startup_with_entry_observer(
        &package,
        layout,
        0,
        registry,
        1_000_000,
        None,
        |event| panic!("unresolved destructor reached an entry event: {event:?}"),
    ) {
        Err(PackageStartupError::UnresolvedImports(diagnostics)) => diagnostics,
        Err(error) => panic!("expected one unresolved destructor import: {error}"),
        Ok(_) => panic!("the nontrivial DLL unexpectedly completed startup"),
    };
    assert!(diagnostics.initialization.is_empty());
    let mut missing = diagnostics.unresolved_imports();
    let item = missing.next().expect("the destructor must be unresolved");
    assert_eq!(item.image_index, 1);
    assert_eq!(item.file_name, PROVIDER);
    assert_eq!(item.requested_module, DESTRUCTOR_MODULE);
    assert_eq!(item.symbol, ImportName::Name(DESTRUCTOR_SYMBOL.to_owned()));
    assert_eq!(
        item.disposition,
        ImportDisposition::Unresolved(ImportFailure::MissingExport {
            module: DESTRUCTOR_MODULE.to_owned(),
            symbol: DESTRUCTOR_SYMBOL.to_owned(),
        }),
    );
    assert!(missing.next().is_none(), "unexpected extra missing imports");
}

#[test]
fn gnu_dll_tls_destructor_import_is_refused_before_worker_entry() {
    let builder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/gnu-dll-tls-destructor-boundary/build.sh");
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("gnu-dll-tls-destructor-{}", std::process::id()));
    let built = Command::new("sh")
        .arg(builder)
        .arg(&output)
        .output()
        .expect("build both original GNU C++ packages");
    assert!(
        built.status.success(),
        "fixture build failed:\n{}\n{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr),
    );

    for level in ["O1", "O2"] {
        let directory = output.join(level);
        for variant in ["control", "destructor", "control"] {
            let stage = format!("{level}/{variant}");
            let result = run(&directory, variant);
            assert!(result.stdout.is_empty(), "{stage}");
            if variant == "destructor" {
                let evidence = report(&result, &stage, 125);
                assert!(
                    evidence.contains(r#""events":[],"last_completed_stage":null"#)
                        && evidence.contains(r#""kind":"known_failure","phase":"startup""#)
                        && evidence
                            .contains("1 required imports are unresolved (missing-export=1)"),
                    "{stage}: {evidence}"
                );
                check_unresolved_destructor(&directory);
            } else {
                let evidence = report(&result, &stage, 0);
                assert!(
                    evidence.contains(r#""last_completed_stage":"entry_returned""#)
                        && evidence
                            .contains(r#""kind":"guest_exit","guest_status":0,"worker_code":0"#),
                    "{stage}: {evidence}"
                );
            }
        }
    }
}
