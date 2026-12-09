// SPDX-License-Identifier: GPL-3.0-or-later

//! Original compiler-linked Win64 XAudio2 voice callback code exercised
//! through PE IAT binding and the scheduled ARM64 translator.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{
    Clock, MockClock, ServicesState, SystemClock, register_standard_services,
};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};

fn run_fixture(clock: Arc<dyn Clock>, variant: &str, expected_failures: u64) -> Arc<ServicesState> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "xaudio2-callbacks-{variant}-{}",
        std::process::id()
    ));
    let build = Command::new("sh")
        .arg(root.join("fixtures/pe/xaudio2-callbacks/build.sh"))
        .arg(&out)
        .arg(variant)
        .output()
        .expect("run native fixture builder");
    assert!(
        build.status.success(),
        "XAudio2 callback fixture build failed:\n{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let bytes = fs::read(out.join("xaudio2-callbacks.exe")).unwrap();
    fs::remove_dir_all(out).unwrap();

    let state = Arc::new(ServicesState::new(clock));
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
    .expect("start the authored XAudio2 callback fixture");
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "see the numbered guest checks in entry.c; audio diagnostics: {:?}",
        state.guest_audio_diagnostics()
    );
    assert_eq!(state.xaudio2_diagnostics().engines, 0);
    let pcm = state.take_guest_audio_samples();
    let mut prefix = [
        1000, -1000, 2000, -2000, 3000, -3000, 2000, -2000, 3000, -3000, 4000, -4000, 5000, -5000,
        6000, -6000,
    ]
    .map(|sample| sample as f32 / 32768.0);
    if variant == "timing" {
        // Gain from the first callback affects the current pass, while the
        // synchronized ordinary CommitNow and CommitChanges wait until the
        // following pass. A later callback can adjust its own buffer gain.
        for sample in &mut prefix[..12] {
            *sample *= 0.5;
        }
        let next = [1000, -1000, 2000, -2000, 3000, -3000, 4000, -4000]
            .map(|sample| sample as f32 / 32768.0 * 0.125);
        assert_eq!(&pcm[960..960 + next.len()], &next);
    }
    assert_eq!(&pcm[..prefix.len()], &prefix);
    assert!(
        pcm[prefix.len()..480 * 2]
            .iter()
            .all(|sample| *sample == 0.0)
    );
    assert_eq!(state.guest_audio_diagnostics().failures, expected_failures);
    state
}

#[test]
fn guest_xaudio2_voice_callbacks_preserve_order_and_abi() {
    run_fixture(Arc::new(MockClock::new(0)), "offline", 0);
}

#[test]
fn guest_xaudio2_voice_error_preserves_other_sources() {
    run_fixture(Arc::new(MockClock::new(0)), "error", 1);
}

#[test]
fn guest_xaudio2_callback_gain_is_immediate_but_ordinary_operations_wait() {
    run_fixture(Arc::new(MockClock::new(0)), "timing", 0);
}

#[test]
#[ignore = "requires an available CoreAudio output device and XENORA_AUDIO_OUTPUT=coreaudio"]
fn guest_xaudio2_samples_reach_native_output() {
    // Core Audio is the automatic default; an explicit offline override
    // would make this native-output assertion meaningless.
    assert_ne!(
        std::env::var("XENORA_AUDIO_OUTPUT").as_deref(),
        Ok("offline")
    );
    let state = run_fixture(Arc::new(SystemClock), "native", 0);
    let diagnostics = state.guest_audio_diagnostics();
    let native = diagnostics
        .native
        .expect("native CoreAudio output counters");
    assert!(
        native.rendered_frames > 0,
        "the native audio callback must have consumed frames"
    );
}
