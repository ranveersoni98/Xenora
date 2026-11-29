// SPDX-License-Identifier: GPL-3.0-or-later

//! A C compiler exercises the Win64 register and output widths with exact
//! UCRT math API-set imports. The source derives its expected binary32
//! results from the public contracts, independently of the Rust handlers.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn original_guest_checks_binary32_math_through_exact_ucrt_api_set() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ucrt-math-rounding-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compat_fixtures/build-ucrt-math-rounding.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&directory)
        .output()
        .expect("run the original C guest build");
    assert!(
        build.status.success(),
        "original C guest build failed:\n{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    for optimization in [1, 2] {
        let bytes =
            std::fs::read(directory.join(format!("ucrt-math-rounding-O{optimization}.exe")))
                .expect("read the source-built guest PE");
        let report = probe_pe_bytes(&bytes, &ProbeConfig::default()).expect("inspect the guest PE");
        assert_eq!(report.import_error, None);
        let mut imports: Vec<_> = report
            .imports
            .iter()
            .map(|entry| (entry.dll.to_ascii_lowercase(), entry.symbol.as_str()))
            .collect();
        imports.sort_unstable();
        let math = "api-ms-win-crt-math-l1-1-0.dll";
        assert_eq!(
            imports,
            [
                (math.into(), "lroundf"),
                (math.into(), "modff"),
                (math.into(), "remainderf"),
                ("kernel32.dll".into(), "ExitProcess"),
            ],
            "-O{optimization} import table"
        );

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let result = run_synthetic_startup(
            &bytes,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            250_000,
        )
        .expect("start the original math guest");
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "-O{optimization}, guest exit status encodes failed case: {:#x?}",
            state.exit_status()
        );
    }
}
