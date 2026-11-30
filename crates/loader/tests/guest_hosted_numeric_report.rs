// SPDX-License-Identifier: GPL-3.0-or-later

//! Build and run the original hosted C numeric report with native MinGW-w64 GCC.
//!
//!     cargo test --locked --target aarch64-apple-darwin -p xenora-loader --test guest_hosted_numeric_report

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn hosted_numeric_report_checks_conversion_scaling_and_recovery() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("numeric-report-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/hosted-numeric-report/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the hosted numeric report");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    const VALID: &str = "1.25|-0x1.8p+1\n";
    let cases = [
        ("valid", VALID, 0, Some([10.0_f64, -24.0])),
        ("trailing junk", "1.25x|-0x1.8p+1\n", 22, None),
        ("missing field", "1.25|\n", 22, None),
        ("parse overflow", "1.25|1e400\n", 34, None),
        ("scaling overflow", "1.25|-0x1p+1022\n", 35, None),
        ("fresh replay", VALID, 0, Some([10.0_f64, -24.0])),
        (
            "different record",
            "-0.75|0x1.2p-2\n",
            0,
            Some([-6.0_f64, 2.25]),
        ),
    ];

    for optimization in ["O1", "O2"] {
        let name = format!("numeric-report-{optimization}.exe");
        let image = std::fs::read(output.join(&name)).expect("read the compiled PE");
        let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect PE imports");
        assert_eq!(probe.import_error, None, "{name}");
        for symbol in ["strtod", "ldexp", "_errno", "fread", "fwrite"] {
            assert!(
                probe.imports.iter().any(|entry| {
                    entry.dll.eq_ignore_ascii_case("ucrtbase.dll") && entry.symbol == symbol
                }),
                "{name}: missing UCRT import {symbol}"
            );
        }

        for (mode, record, status, report) in cases {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            state.set_program_arguments(&[&name, record]).unwrap();
            let mut registry = ImportRegistry::new();
            register_standard_services(&mut registry, Arc::clone(&state));
            let run = run_synthetic_startup_scheduled(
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
            .unwrap_or_else(|error| panic!("{name} {mode}: {error}"));

            assert!(run.dbt_metrics.native_bytes_emitted > 0, "{name} {mode}");
            assert_eq!(
                run.execution.exit_reason,
                ExitReason::ProcessExit(status),
                "{name} {mode}"
            );
            assert_eq!(state.exit_status(), Some(status), "{name} {mode}");
            assert!(state.standard_error().is_empty(), "{name} {mode}");
            let expected = report.map(|values| values.map(f64::to_le_bytes).concat());
            assert_eq!(
                state.file_contents("numeric-report.bin").as_deref(),
                expected.as_deref(),
                "{name} {mode}"
            );
            assert_eq!(
                state.file_contents("numeric-input.txt"),
                None,
                "{name} {mode}"
            );
            assert_eq!(state.open_handle_count(), 0, "{name} {mode}");
        }
    }
}
