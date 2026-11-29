// SPDX-License-Identifier: GPL-3.0-or-later

//! Reproduce on Apple Silicon with `cargo test --locked --target
//! aarch64-apple-darwin -p xenora-loader --test guest_hosted_crt_report`.
//! The test builds the original hosted C program with native MinGW-w64
//! GCC at `-O1` and `-O2`. To build the images separately, run
//! `sh fixtures/pe/hosted-crt-report/build.sh OUTPUT`.
//!
//! A valid input is normalized in an allocated buffer, scanned as a record,
//! and converted to a wide report. The guest checks the C locale, exact UTC
//! calendar and floating-point values, stream orientation, and independent
//! worker errno. Exit handlers commit the report and remove the input.
//! Malformed or missing input still runs both handlers and leaves no report.
//! The `wide-eof` mode checks the stream indicators across exhausted wide
//! reads, successful positioning, and requests that stop before EOF.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

const INPUT: &str = "C:\\hosted-crt-input.bin";
const REPORT: &str = "C:\\hosted-crt-report.bin";
const EOF_TAIL: &str = "C:\\hosted-crt-eof-tail.bin";
const REPORT_BYTES: &[u8] = b"C-ledger|2024-02-29 00:00:00|17|0.25\ncommit\n";

#[test]
fn hosted_crt_report_checks_supported_runtime_families() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("hosted-crt-report-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/hosted-crt-report/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original hosted C report program");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    for optimization in ["O1", "O2"] {
        let name = format!("hosted-crt-report-{optimization}.exe");
        let image = std::fs::read(output.join(&name)).expect("read the compiled PE");
        let probe = probe_pe_bytes(&image, &ProbeConfig::default()).expect("inspect PE imports");
        assert_eq!(probe.import_error, None, "{name}");
        for symbol in [
            "memmove",
            "realloc",
            "mbsrtowcs",
            "fputws",
            "fgetws",
            "_errno",
            "_putenv",
            "_gmtime64",
            "strftime",
            "_beginthreadex",
        ] {
            assert!(
                probe.imports.iter().any(|import| import.symbol == symbol),
                "{name}: missing hosted import {symbol}"
            );
        }

        for (mode, expected_status, expected_report) in [
            ("valid", 0, Some(REPORT_BYTES)),
            ("malformed", 22, None),
            ("missing", 23, None),
            ("wide-eof", 0, Some(REPORT_BYTES)),
            ("valid", 0, Some(REPORT_BYTES)),
        ] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            state.set_program_arguments(&[&name, mode]).unwrap();
            let mut imports = ImportRegistry::new();
            register_standard_services(&mut imports, Arc::clone(&state));
            let result = run_synthetic_startup_scheduled(
                &image,
                StartupLayout {
                    image_base: 0x2_5000_0000,
                    stack_top: 0x2_0001_0000,
                    tls_base: 0x3_0000_0000,
                },
                imports,
                Arc::clone(&state),
                2_000_000,
                64,
                |_| {},
            )
            .unwrap_or_else(|error| panic!("{name} {mode}: {error}"));
            assert!(result.dbt_metrics.native_bytes_emitted > 0, "{name} {mode}");
            assert_eq!(
                result.execution.exit_reason,
                ExitReason::ProcessExit(expected_status),
                "{name} {mode}: {}",
                String::from_utf8_lossy(&state.standard_error())
            );
            assert_eq!(state.exit_status(), Some(expected_status), "{name} {mode}");
            let expected_stdout = format!("report: {mode}\r\nexit: second\r\nexit: first\r\n");
            assert_eq!(
                state.standard_output(),
                expected_stdout.as_bytes(),
                "{name} {mode}"
            );
            assert!(state.standard_error().is_empty(), "{name} {mode}");
            assert_eq!(state.file_contents(INPUT), None, "{name} {mode}");
            assert_eq!(state.file_contents(EOF_TAIL), None, "{name} {mode}");
            assert_eq!(
                state.file_contents(REPORT).as_deref(),
                expected_report,
                "{name} {mode}"
            );
            assert_eq!(state.open_handle_count(), 0, "{name} {mode}");
        }
    }
}
