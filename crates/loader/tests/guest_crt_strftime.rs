// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use xenora_loader::import_table::ImportName;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

fn fixtures() -> &'static Path {
    static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("crt-strftime-{}", std::process::id()));
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/crt-strftime/build.sh");
        let build = Command::new("sh")
            .arg(script)
            .arg(&directory)
            .output()
            .unwrap();
        assert!(build.status.success(), "{build:?}");
        directory
    })
}

fn check_fixture(name: &str, symbol: &str) {
    let bytes = std::fs::read(fixtures().join(format!("{name}.exe"))).unwrap();
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None, "{name}");
    let import = ImportName::Name(symbol.into());
    let libraries: Vec<_> = probe
        .imports
        .iter()
        .filter(|entry| entry.import_name == import)
        .map(|entry| entry.dll.as_str())
        .collect();
    assert_eq!(libraries, ["api-ms-win-crt-time-l1-1-0.dll"], "{name}");

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let result = run_synthetic_startup_scheduled(
        &bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x4_0000_0000,
        },
        registry,
        Arc::clone(&state),
        100_000,
        64,
        |_| {},
    )
    .unwrap_or_else(|error| panic!("{name}: {error}"));
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "{name}"
    );
    assert_eq!(state.exit_status(), Some(0), "{name}");
}

#[test]
fn compiled_strftime_preserves_literal_bytes_and_expands_time_directives() {
    check_fixture("literal", "strftime");
    check_fixture("directives", "strftime");
}

#[test]
fn compiled_calendar_preserves_wide_literals_and_counts_utf16_units() {
    for optimization in [1, 2] {
        check_fixture(&format!("calendar-narrow-O{optimization}"), "strftime");
        check_fixture(&format!("calendar-wide-O{optimization}"), "wcsftime");
    }
}
