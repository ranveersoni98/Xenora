// SPDX-License-Identifier: GPL-3.0-or-later

//! Rebuild with `fixtures/pe/msvc-formatting-controls/build.sh
//! artifacts/msvc-formatting-controls`. The original guest checks the exact
//! decorated formatting controls, prior-value answers, the 16-bit format
//! mask, signed stream sizes, non-ASCII fill bytes, independent objects and
//! the unitbuf flush integration. The invalid receiver control expects a
//! guest memory fault.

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
        .join("../../fixtures/pe/msvc-formatting-controls/build.sh");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-formatting-controls-{}", std::process::id()));
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native formatting-controls fixture builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    directory
}

fn run_image(directory: &Path, name: &str) -> ExitReason {
    let bytes = fs::read(directory.join(name)).expect("read the compiled guest image");
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    run_synthetic_startup(
        &bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        2_000_000,
    )
    .expect("the guest starts")
    .execution
    .exit_reason
}

#[test]
fn narrow_formatting_controls_follow_the_public_semantics() {
    let directory = build_fixture();
    assert_eq!(
        run_image(&directory, "msvc-formatting-controls.exe"),
        ExitReason::ProcessExit(0)
    );
    assert!(
        matches!(
            run_image(&directory, "msvc-formatting-controls-invalid.exe"),
            ExitReason::MemoryFault(_)
        ),
        "the invalid receiver must fault as guest memory"
    );
    fs::remove_dir_all(&directory).expect("remove generated fixture images");
}
