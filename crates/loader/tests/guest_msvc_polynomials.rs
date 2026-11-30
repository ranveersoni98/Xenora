// SPDX-License-Identifier: GPL-3.0-or-later

//! Compiler-built Win64 calls to MSVCP140_2 polynomial exports.
//! Run on native Apple Silicon with
//! `cargo test --locked -p xenora-loader --test guest_msvc_polynomials`.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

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
        let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect guest imports");
        assert_eq!(probe.import_error, None);
        let imported: Vec<_> = probe
            .imports
            .iter()
            .filter(|import| import.dll.eq_ignore_ascii_case("msvcp140_2.dll"))
            .map(|import| import.symbol.as_str())
            .collect();
        assert_eq!(imported.len(), imports.len(), "{name}: {imported:?}");
        for symbol in imports {
            assert!(imported.contains(symbol), "{name}: missing import {symbol}");
        }

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        state.set_program_arguments(&[name]).unwrap();
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let result = run_synthetic_startup_scheduled(
            &image,
            StartupLayout {
                image_base: 0x2_5000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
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
    fs::remove_dir_all(directory).expect("remove generated images");
}
