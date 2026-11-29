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
fn ansi_environment_value_limit_preserves_existing_values() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("environment-ansi-limit-{}", std::process::id()));
    let builder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/environment-ansi-limit/build.sh");
    let build = Command::new("sh")
        .arg(builder)
        .arg(&directory)
        .output()
        .expect("build the original ANSI environment guests");
    assert!(build.status.success(), "{build:?}");

    for optimization in ["O1", "O2"] {
        let bytes =
            std::fs::read(directory.join(format!("environment-ansi-limit-{optimization}.exe")))
                .expect("read the source-built guest");
        let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).expect("inspect guest imports");
        assert_eq!(probe.import_error, None, "{optimization}");
        for symbol in [
            "SetEnvironmentVariableA",
            "GetEnvironmentVariableA",
            "GetEnvironmentVariableW",
            "ExpandEnvironmentStringsA",
        ] {
            assert!(
                probe.imports.iter().any(|entry| {
                    entry.dll.eq_ignore_ascii_case("kernel32.dll") && entry.symbol == symbol
                }),
                "{optimization}: missing Kernel32 import {symbol}"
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
                tls_base: 0x3_0000_0000,
            },
            registry,
            16_000_000,
        )
        .expect("run the original ANSI environment guest");
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "{optimization}: failure bits 1=ASCII limit, 2=oversized ASCII, 4=long ASCII, 8=UTF-8, 16=UTF-16 units, 32=deletion, 64=maximum UTF-8 byte count, 128=over-limit UTF-8 byte count"
        );
        assert_eq!(state.exit_status(), Some(0), "{optimization}");
    }
}
