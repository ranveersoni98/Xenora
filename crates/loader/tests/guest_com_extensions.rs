// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding C++20 guests built from declarations independent of
//! the Rust service implementations. Each exit status identifies a guest check.
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::ImportError;
use xenora_loader::services::{MockClock, ServicesState, com_fixture, register_standard_services};
use xenora_loader::startup::{StartupEvent, StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{ExitReason, ImportRegistry};

#[test]
fn guest_com_extensions() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("com-extensions-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/com-extensions/build.sh");
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the COM extension fixture builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    for (name, quantum, enabled) in [
        ("com", 1024, false),
        ("com", 1024, true),
        ("com", 8, true),
        ("winrt", 1024, true),
        ("winrt", 8, true),
        ("automation", 1024, true),
        ("stale", 1024, true),
        ("com", 1024, true),
    ] {
        let executable =
            fs::read(directory.join(format!("{name}.exe"))).expect("read the guest PE");
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        for (module, symbol) in [
            ("combase.dll", "RoInitialize"),
            ("combase.dll", "WindowsCreateString"),
            ("oleaut32.dll", "VariantCopy"),
            ("oleaut32.dll", "VariantChangeType"),
        ] {
            assert!(
                registry
                    .resolve(module, &ImportName::Name(symbol.to_owned()))
                    .is_some()
            );
        }
        for (module, symbol) in [
            ("xenora_winrt_fixture.dll", "RoInitialize"),
            ("xenora_winrt_fixture.dll", "WindowsCreateString"),
            ("xenora_automation_fixture.dll", "VariantChangeType"),
            ("xenora_automation_fixture.dll", "SafeArrayCreateVector"),
            ("oleaut32.dll", "SafeArrayCreateVector"),
        ] {
            assert!(
                registry
                    .resolve(module, &ImportName::Name(symbol.to_owned()))
                    .is_none()
            );
        }
        if enabled {
            com_fixture::register_extensions(&mut registry, &state);
        }
        let mut entering = false;
        let result = run_synthetic_startup_scheduled(
            &executable,
            StartupLayout {
                image_base: 0x2_5000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            Arc::clone(&state),
            2_000_000,
            quantum,
            |event| entering |= matches!(event, StartupEvent::Entering { .. }),
        );
        assert_eq!(state.open_handle_count(), 0, "{name}, quantum {quantum}");
        if !enabled {
            let Err(error) = result else {
                panic!("guest entered without opting in to the fixture");
            };
            assert_eq!(
                error.downcast_ref::<ImportError>(),
                Some(&ImportError::UnresolvedImport {
                    module: "xenora_com_fixture.dll".to_owned(),
                    symbol: "DllCanUnloadNow".to_owned(),
                })
            );
            assert!(!entering);
            continue;
        }
        let run = result.unwrap_or_else(|error| panic!("{name}, quantum {quantum}: {error:#}"));
        assert!(entering);
        assert!(run.dbt_metrics.native_bytes_emitted > 0);
        if name == "stale" {
            assert!(
                matches!(run.execution.exit_reason, ExitReason::MemoryFault(_)),
                "{name}: {:?}",
                run.execution.exit_reason
            );
        } else {
            assert_eq!(
                run.execution.exit_reason,
                ExitReason::ProcessExit(0),
                "{name}, quantum {quantum}"
            );
            assert_eq!(state.exit_status(), Some(0));
        }
    }
}
