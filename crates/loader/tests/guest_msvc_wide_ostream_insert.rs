// SPDX-License-Identifier: GPL-3.0-or-later

//! Original compiled x64 guest for wide `basic_ostream<wchar_t>` formatted
//! insertion. The guest is built locally without vendor headers or binaries.
//! It checks the decorated imports, two-byte fill and digits, width reset and
//! the exact UTF-16 put-area output. This is local Apple Silicon evidence only;
//! it is not Windows, Xbox hardware, game execution or independent acceptance.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

fn build_fixture() -> PathBuf {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/msvc-wide-ostream-insert/build.sh");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-wide-ostream-insert-{}", std::process::id()));
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native wide ostream insertion fixture builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    directory
}

#[test]
fn microsoft_x64_wide_ostream_formatted_insertion_runs_in_an_original_guest() {
    let directory = build_fixture();
    let bytes = fs::read(directory.join("wide-ostream-insert.exe"))
        .expect("read the compiled wide insertion guest");
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let result = run_synthetic_startup(
        &bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        2_000_000,
    )
    .expect("the original wide insertion guest starts");
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    fs::remove_dir_all(&directory).expect("remove generated fixture image");
}
