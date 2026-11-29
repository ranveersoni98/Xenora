// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn ldexp_sets_guest_errno_for_both_overflow_signs() {
    let directory =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ldexp-{}", std::process::id()));
    let builder =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/crt-ldexp/build.sh");
    let build = Command::new("sh")
        .arg(builder)
        .arg(&directory)
        .output()
        .expect("build the original ldexp fixtures");
    assert!(build.status.success(), "{build:?}");

    for optimization in [1, 2] {
        let bytes = std::fs::read(directory.join(format!("ldexp-O{optimization}.exe")))
            .expect("read the source-built ldexp fixture");
        let report =
            probe_pe_bytes(&bytes, &ProbeConfig::default()).expect("inspect guest imports");
        assert_eq!(report.import_error, None);
        let mut imports: Vec<_> = report
            .imports
            .iter()
            .map(|entry| (entry.dll.as_str(), entry.symbol.as_str()))
            .collect();
        imports.sort_unstable();
        assert_eq!(
            imports,
            [
                ("api-ms-win-crt-math-l1-1-0.dll", "ldexp"),
                ("api-ms-win-crt-runtime-l1-1-0.dll", "_errno"),
                ("kernel32.dll", "ExitProcess"),
            ]
        );

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let run = run_synthetic_startup(
            &bytes,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            250_000,
        )
        .expect("run the original ldexp fixture");
        assert_eq!(
            run.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "-O{optimization} checked value or guest errno differs: {:?}",
            state.exit_status()
        );
    }
}
