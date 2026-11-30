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
fn file_stream_read_errors_set_the_error_indicator_without_setting_eof() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("file-read-indicator-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/file-read-indicator/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original CRT file guests");
    assert!(build.status.success(), "{build:?}");

    for optimization in ["O1", "O2"] {
        let bytes = std::fs::read(output.join(format!("file-read-indicator-{optimization}.exe")))
            .expect("read the original CRT file guest");
        let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).expect("inspect guest imports");
        assert_eq!(probe.import_error, None, "{optimization}");
        for symbol in [
            "fopen", "fwrite", "fread", "fgetc", "ferror", "feof", "clearerr", "fclose", "_fileno",
            "_read",
        ] {
            assert!(
                probe.imports.iter().any(|entry| {
                    entry
                        .dll
                        .eq_ignore_ascii_case("api-ms-win-crt-stdio-l1-1-0.dll")
                        && entry.symbol == symbol
                }),
                "{optimization}: missing CRT stdio API-set import {symbol}"
            );
        }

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
            1_000_000,
        )
        .expect("run the original CRT file guest");
        assert_eq!(
            run.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "{optimization}: guest failure bits 2=fread indicator, 8=fgetc indicator, 256=descriptor control"
        );
        assert_eq!(state.exit_status(), Some(0), "{optimization}");
        assert_eq!(state.open_handle_count(), 0, "{optimization}");
    }
}
