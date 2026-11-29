// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};

const UTILITY: &str = "api-ms-win-crt-utility-l1-1-0.dll";

#[test]
fn compiled_secure_search_and_sort_validate_arguments_before_comparison() {
    let builder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/crt-secure-search-sort/build.sh");
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("crt-secure-search-sort-{}", std::process::id()));
    let built = Command::new("sh")
        .arg(builder)
        .arg(&output)
        .output()
        .expect("build secure CRT guests");
    assert!(
        built.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr),
    );

    for optimization in [1, 2] {
        for case in 0..=9 {
            let name = format!("O{optimization}-{case}.exe");
            let bytes = std::fs::read(output.join(&name)).unwrap();
            let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
            assert_eq!(probe.import_error, None, "{name}");
            let mut symbols: Vec<_> = probe
                .imports
                .iter()
                .filter(|entry| entry.dll == UTILITY)
                .map(|entry| entry.symbol.as_str())
                .collect();
            symbols.sort_unstable();
            let expected: &[&str] = match case {
                0 => &["bsearch_s", "qsort_s"],
                1..=4 => &["qsort_s"],
                _ => &["bsearch_s"],
            };
            assert_eq!(symbols, expected, "{name}");

            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
            let mut imports = ImportRegistry::new();
            register_standard_services(&mut imports, Arc::clone(&state));
            let startup = run_synthetic_startup_scheduled(
                &bytes,
                StartupLayout {
                    image_base: 0x1_4000_0000,
                    stack_top: 0x2_0001_0000,
                    tls_base: 0x4_0000_0000,
                },
                imports,
                Arc::clone(&state),
                100_000,
                64,
                |_| {},
            )
            .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(
                startup.execution.exit_reason,
                ExitReason::ProcessExit(0),
                "{name}"
            );
            assert_eq!(state.exit_status(), Some(0), "{name}");
        }
    }
}
