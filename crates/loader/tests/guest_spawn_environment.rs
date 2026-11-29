// SPDX-License-Identifier: GPL-3.0-or-later

//! An original hosted C guest checks how synchronous same-image spawn transfers
//! the parent's CRT environment and an explicit replacement vector.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const FRESH_OUTPUT: &str = "fresh: no inherited fixture values\r\n";
const PARENT_OUTPUT: &str = concat!(
    "inherit: CRT snapshot in both child views\r\n",
    "parent: inherit status 41\r\n",
    "replace: explicit vector in both child views\r\n",
    "parent: replace status 42\r\n",
    "parent: both copies unchanged\r\n",
);

#[test]
fn compiled_spawn_copies_or_replaces_the_child_environment() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("spawn-environment-{}", std::process::id()));
    let builder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compat_fixtures/build-guest-spawn-environment.sh");
    let build = Command::new("sh")
        .arg(builder)
        .arg(&directory)
        .output()
        .expect("build the original spawn environment guests");
    assert!(
        build.status.success(),
        "guest build failed:\n{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    for optimization in ["O1", "O2"] {
        let name = format!("spawn-environment-{optimization}.exe");
        let bytes = std::fs::read(directory.join(&name)).expect("read the original guest");
        let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).expect("inspect guest imports");
        assert_eq!(probe.import_error, None, "{name}");
        for (library, symbol) in [
            ("api-ms-win-crt-process-l1-1-0.dll", "_spawnve"),
            ("api-ms-win-crt-environment-l1-1-0.dll", "_putenv"),
            ("api-ms-win-crt-environment-l1-1-0.dll", "getenv"),
            ("kernel32.dll", "GetEnvironmentVariableA"),
            ("kernel32.dll", "SetEnvironmentVariableA"),
        ] {
            let import = ImportName::Name(symbol.to_owned());
            assert!(
                probe
                    .imports
                    .iter()
                    .any(|entry| entry.dll.eq_ignore_ascii_case(library)
                        && entry.import_name == import),
                "{name} must import {library}!{symbol}"
            );
        }

        for (mode, expected) in [
            ("fresh", FRESH_OUTPUT),
            ("parent", PARENT_OUTPUT),
            ("fresh", FRESH_OUTPUT),
        ] {
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            state.set_program_arguments(&[&name, mode]).unwrap();
            state.set_spawn_image(&name, &bytes);
            if mode == "parent" {
                state.set_environment_variable("SPAWN_SPLIT", Some("seed"));
            }
            let mut registry = ImportRegistry::new();
            register_standard_services(&mut registry, Arc::clone(&state));
            let result = run_synthetic_startup(
                &bytes,
                StartupLayout {
                    image_base: 0x2_5000_0000,
                    stack_top: 0x2_0001_0000,
                    tls_base: 0x3_0000_0000,
                },
                registry,
                20_000_000,
            )
            .unwrap_or_else(|error| panic!("{name}/{mode}: {error}"));
            let output = state.standard_output();
            assert_eq!(
                result.execution.exit_reason,
                ExitReason::ProcessExit(0),
                "{name}/{mode}: {}",
                String::from_utf8_lossy(&output)
            );
            assert_eq!(state.exit_status(), Some(0), "{name}/{mode}");
            assert_eq!(output, expected.as_bytes(), "{name}/{mode}");
            assert_eq!(state.open_handle_count(), 0, "{name}/{mode}");
        }
    }
}
