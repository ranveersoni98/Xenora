// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::memory::MemoryError;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::package::{
    InitializationOutcome, InitializationPhase, PackageStartupLayout, run_package_startup,
};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{ExitReason, ImportRegistry};

#[test]
fn package_shutdown_retains_completed_tls_callbacks_and_reports_the_fault() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("package-tls-detach-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/package-tls-detach-failure/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");
    let executable = std::fs::read(output.join("root.exe")).unwrap();
    for fail in [false, true] {
        let provider = std::fs::read(
            output
                .join(if fail { "1" } else { "0" })
                .join("provider.dll"),
        )
        .unwrap();
        let package = [
            PackageModule {
                file_name: "root.exe",
                bytes: &executable,
            },
            PackageModule {
                file_name: "provider.dll",
                bytes: &provider,
            },
        ];
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut imports = ImportRegistry::new();
        register_standard_services(&mut imports, Arc::clone(&state));
        let result = run_package_startup(
            &package,
            PackageStartupLayout {
                arena: ModuleLayoutArena {
                    base: 0x1_5000_0000,
                    size: 0x20_0000,
                },
                stack_top: 0x2_0001_0000,
                thread_tls_base: 0x3_0000_0000,
            },
            0,
            imports,
            20_000,
            Some((Arc::clone(&state), 64)),
        )
        .unwrap();

        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(42));
        assert_eq!(state.open_handle_count(), 0);
        let attach = &result.diagnostics.initialization;
        assert_eq!(attach.len(), 5);
        let shutdown = &result.diagnostics.shutdown;
        let expected_callbacks = if fail { 2 } else { 3 };
        assert_eq!(shutdown.len(), expected_callbacks + 1, "fault={fail}");
        for index in 0..expected_callbacks {
            let record = &shutdown[index];
            assert_eq!(record.file_name, "provider.dll");
            assert_eq!(
                record.phase,
                InitializationPhase::TlsDetach {
                    callback_index: index
                }
            );
            assert_eq!(
                attach[index].phase,
                InitializationPhase::TlsCallback {
                    callback_index: index
                }
            );
            assert_eq!(attach[index].outcome, InitializationOutcome::Completed);
            assert_eq!(record.address, attach[index].address);
            let expected = if fail && index == 1 {
                InitializationOutcome::Fault(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                    0x1000,
                )))
            } else {
                InitializationOutcome::Completed
            };
            assert_eq!(record.outcome, expected);
        }
        let dll_detach = &shutdown[expected_callbacks];
        assert_eq!(dll_detach.file_name, "provider.dll");
        assert_eq!(dll_detach.phase, InitializationPhase::DllDetach);
        assert_eq!(
            dll_detach.outcome,
            InitializationOutcome::Returned(if fail { 12 } else { 123 })
        );
    }
}
