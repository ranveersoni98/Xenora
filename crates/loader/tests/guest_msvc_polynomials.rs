// SPDX-License-Identifier: GPL-3.0-or-later

//! Compiler-built Win64 calls to MSVCP140_2 polynomial exports.
//! Run on native Apple Silicon with
//! `cargo test --locked -p xenora-loader --test guest_msvc_polynomials`.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

const EXPORTS: [&str; 10] = [
    "__std_smf_hermite",
    "__std_smf_hermitef",
    "__std_smf_laguerre",
    "__std_smf_laguerref",
    "__std_smf_assoc_laguerre",
    "__std_smf_assoc_laguerref",
    "__std_smf_legendre",
    "__std_smf_legendref",
    "__std_smf_assoc_legendre",
    "__std_smf_assoc_legendref",
];

const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x2_5000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};

fn assert_named_imports(image: &[u8], name: &str, dll: &str, expected: &[&str]) {
    let probe = probe_pe_bytes(image, &ProbeConfig::default()).expect("inspect guest imports");
    assert_eq!(probe.import_error, None, "{name}");
    let imported: Vec<_> = probe
        .imports
        .iter()
        .filter(|import| import.dll.eq_ignore_ascii_case(dll))
        .map(|import| import.symbol.as_str())
        .collect();
    assert_eq!(imported.len(), expected.len(), "{name}: {imported:?}");
    for symbol in expected {
        assert!(imported.contains(symbol), "{name}: missing import {symbol}");
    }
}

#[test]
fn polynomial_guests_verify_all_ten_exports_and_supported_inputs() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-polynomials-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/msvc-polynomials/build.sh");
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native polynomial guest builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    for (name, imports, exit, status) in [
        (
            "msvc-polynomials.exe",
            EXPORTS.as_slice(),
            ExitReason::ProcessExit(0),
            Some(0),
        ),
        (
            "msvc-polynomials-refused.exe",
            &EXPORTS[..1],
            ExitReason::IllegalInstruction(0xFE),
            None,
        ),
        (
            "msvc-polynomials-refused-order.exe",
            &["__std_smf_assoc_laguerre"][..],
            ExitReason::IllegalInstruction(0xFE),
            None,
        ),
        (
            "msvc-polynomials-refused-domain.exe",
            &["__std_smf_legendref"][..],
            ExitReason::IllegalInstruction(0xFE),
            None,
        ),
        (
            "msvc-polynomials-refused-infinity.exe",
            &["__std_smf_laguerre"][..],
            ExitReason::IllegalInstruction(0xFE),
            None,
        ),
    ] {
        let image =
            fs::read(directory.join(name)).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_named_imports(&image, name, "msvcp140_2.dll", imports);

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.set_program_arguments(&[name]).unwrap();
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let result = run_synthetic_startup_scheduled(
            &image,
            LAYOUT,
            registry,
            Arc::clone(&state),
            2_000_000,
            64,
            |_| {},
        )
        .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(result.bound_imports, imports.len() + 1, "{name}");
        assert_eq!(result.execution.exit_reason, exit, "{name}");
        assert_eq!(state.exit_status(), status, "{name}");
        assert_eq!(state.open_handle_count(), 0, "{name}");
    }
    assert_runtime_loaded_polynomials(&directory);
    fs::remove_dir_all(directory).expect("remove generated images");
}

fn assert_runtime_loaded_polynomials(directory: &Path) {
    let executable = "msvc-polynomials-load.exe";
    let module = "msvc-polynomial-provider.dll";
    let image = fs::read(directory.join(executable)).expect("read runtime-load guest");
    let provider: Arc<[u8]> = fs::read(directory.join(module))
        .expect("read polynomial provider")
        .into();
    let loader_imports = [
        "ExitProcess",
        "LoadLibraryA",
        "GetModuleHandleA",
        "GetProcAddress",
        "GetLastError",
        "FreeLibrary",
    ];
    assert_named_imports(&image, executable, "kernel32.dll", &loader_imports);
    assert_named_imports(&image, executable, "msvcp140_2.dll", &[]);
    assert_named_imports(&provider, module, "msvcp140_2.dll", &EXPORTS);

    for (provision, expected_exit, quantum) in [
        (false, 11, 64),
        (true, 0, 1),
        (true, 0, 64),
        (true, 0, 1024),
    ] {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.set_program_arguments(&[executable]).unwrap();
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut store = ProvisionedModuleStore::new();
        if provision {
            store
                .insert(module, Arc::clone(&provider), &registry)
                .expect("provision the polynomial provider");
        }
        state.set_provisioned_modules(store);

        let result = run_synthetic_startup_scheduled(
            &image,
            LAYOUT,
            registry,
            Arc::clone(&state),
            2_000_000,
            quantum,
            |_| {},
        )
        .expect("run the polynomial provider consumer");
        assert_eq!(result.bound_imports, loader_imports.len());
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(expected_exit),
            "provider provisioned: {provision}, quantum: {quantum}"
        );
        assert_eq!(state.exit_status(), Some(expected_exit));
        assert_eq!(state.open_handle_count(), 0);
    }
}
