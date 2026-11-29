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
fn compiled_wide_formatters_distinguish_buffer_capacity_modes() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("wide-format-capacity-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/crt-wide-format-capacity/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original wide formatter guests");
    assert!(build.status.success(), "{build:?}");

    for optimization in ["O1", "O2"] {
        let bytes = std::fs::read(output.join(format!("wide-format-capacity-{optimization}.exe")))
            .expect("read the source-built guest");
        let report =
            probe_pe_bytes(&bytes, &ProbeConfig::default()).expect("inspect guest imports");
        assert_eq!(report.import_error, None, "{optimization}");
        let formatter_libraries: Vec<_> = report
            .imports
            .iter()
            .filter(|entry| entry.symbol == "__stdio_common_vswprintf")
            .map(|entry| entry.dll.as_str())
            .collect();
        assert_eq!(formatter_libraries, ["api-ms-win-crt-stdio-l1-1-0.dll"]);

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
        .expect("run the original wide formatter guest");
        assert_eq!(
            run.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "{optimization}: guest failure bits 1=default capacity, 2=default zero, 4=legacy, 8=sized"
        );
        assert_eq!(state.exit_status(), Some(0), "{optimization}");
    }
}
