// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::import_table::ImportName;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

#[test]
fn stdin_pushback_is_shared_by_stdio_readers() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("crt-stdin-pushback-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/crt-stdin-pushback/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");

    for optimization in [1, 2] {
        let bytes =
            std::fs::read(output.join(format!("stdin-pushback-O{optimization}.exe"))).unwrap();
        let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
        assert_eq!(probe.import_error, None);
        assert!(probe.imports.iter().any(|entry| {
            entry.dll == "api-ms-win-crt-stdio-l1-1-0.dll"
                && entry.import_name == ImportName::Name("ungetc".into())
        }));

        for (scenario, input) in [
            ("pushback readers", &b"wxabc"[..]),
            ("exact fread", &b"eab"[..]),
            ("short fread", &b"sab"[..]),
            ("short fread with pushback", &b"pab"[..]),
            ("zero read through stdin descriptor", &b"za"[..]),
            ("zero read through duplicated stdin descriptor", &b"da"[..]),
        ] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            state.set_standard_input(input);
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
            .unwrap();
            assert_eq!(
                result.execution.exit_reason,
                ExitReason::ProcessExit(0),
                "{scenario} at -O{optimization}"
            );
            assert_eq!(
                state.exit_status(),
                Some(0),
                "{scenario} at -O{optimization}"
            );
        }
    }
}
