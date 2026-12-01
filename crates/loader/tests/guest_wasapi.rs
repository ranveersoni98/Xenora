// SPDX-License-Identifier: GPL-3.0-or-later

//! Original compiler-linked Win64 WASAPI render code exercised
//! through PE IAT binding and the scheduled ARM64 translator.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};

#[test]
fn guest_wasapi_shared_mode_renders_via_com() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("wasapi-{}", std::process::id()));
    let build = Command::new("sh")
        .arg(root.join("fixtures/pe/wasapi/build.sh"))
        .arg(&out)
        .output()
        .expect("run native fixture builder");
    assert!(
        build.status.success(),
        "WASAPI fixture build failed:\n{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let bytes = fs::read(out.join("wasapi.exe")).unwrap();
    fs::remove_dir_all(out).unwrap();

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let result = run_synthetic_startup_scheduled(
        &bytes,
        StartupLayout {
            image_base: 0x1_5000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        Arc::clone(&state),
        100_000,
        64,
        |_| {},
    )
    .expect("start the authored WASAPI fixture");
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "see the numbered guest checks in entry.c"
    );
    let rendered = state.take_guest_audio_samples();
    assert!(rendered.len() >= 480 * 2);
    assert!(
        rendered[..480 * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .all(|frame| *frame == [0.25, -0.125])
    );
    assert!(!state.has_started_wasapi());
}
