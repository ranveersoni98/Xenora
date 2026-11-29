// SPDX-License-Identifier: GPL-3.0-or-later

//! Check FormatMessage allocation sizes and ownership through an original PE.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::import_table::ImportName;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn compiled_format_message_allocates_minimum_capacity_in_each_width() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("format-message-allocation-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/format-message-allocation/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original FormatMessage allocation guest");
    assert!(build.status.success(), "{build:?}");

    let bytes = std::fs::read(output.join("format-message-allocation.exe")).unwrap();
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    for (dll, symbol) in [
        ("api-ms-win-core-localization-l1-2-0.dll", "FormatMessageA"),
        ("kernel32.dll", "FormatMessageW"),
        ("kernel32.dll", "LocalSize"),
        ("kernel32.dll", "LocalFree"),
        ("kernel32.dll", "GetLastError"),
        ("kernel32.dll", "ExitProcess"),
    ] {
        let name = ImportName::Name(symbol.into());
        assert!(
            probe
                .imports
                .iter()
                .any(|entry| entry.dll == dll && entry.import_name == name),
            "{dll}!{symbol}"
        );
    }

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let result = run_synthetic_startup(
        &bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x4_0000_0000,
        },
        registry,
        100_000,
    )
    .unwrap();
    assert_eq!(result.bound_imports, 6);
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));
}
