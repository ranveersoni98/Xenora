// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;
use std::process::{Command, Output};

fn xenora_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_xenora"))
}

fn first_light_pe() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/phoenix-first-light-120.exe")
}

fn run_xenora(args: &[&str]) -> Output {
    Command::new(xenora_bin())
        .args(args)
        .output()
        .expect("execute xenora CLI")
}

#[test]
fn resolution_flags_reject_invalid_combinations_and_non_metal_backends() {
    let pe = first_light_pe();
    let pe = pe.to_str().unwrap();

    for (args, expected) in [
        (
            vec![
                "run",
                "--pe",
                pe,
                "--experimental",
                "--graphics-backend",
                "reference",
                "--resolution",
                "1080p",
            ],
            "require --graphics-backend metal",
        ),
        (
            vec![
                "run",
                "--pe",
                pe,
                "--experimental",
                "--graphics-backend",
                "metal",
                "--resolution",
                "900p",
            ],
            "--resolution needs 720p, 1080p, 1440p, 1800p, 2160p or 4k",
        ),
        (
            vec![
                "run",
                "--pe",
                pe,
                "--experimental",
                "--graphics-backend",
                "metal",
                "--resolution",
                "1080p",
                "--width",
                "1280",
            ],
            "cannot be combined",
        ),
        (
            vec![
                "run",
                "--pe",
                pe,
                "--experimental",
                "--graphics-backend",
                "metal",
                "--width",
                "1280",
            ],
            "must be specified together",
        ),
        (
            vec![
                "run",
                "--pe",
                pe,
                "--experimental",
                "--graphics-backend",
                "metal",
                "--fullscreen",
            ],
            "--fullscreen requires --present-window",
        ),
    ] {
        let out = run_xenora(&args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected),
            "args={args:?} stderr={stderr:?} expected={expected:?}"
        );
    }
}

#[test]
fn cli_headless_resolution_presets_present_120_guest_frames_with_resource_reuse() {
    if !cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        return;
    }
    let pe = first_light_pe();
    let pe = pe.to_str().unwrap();

    for (preset, expected_output) in [
        ("1080p", "1920x1080"),
        ("1440p", "2560x1440"),
        ("4k", "3840x2160"),
    ] {
        let out = run_xenora(&[
            "run",
            "--pe",
            pe,
            "--experimental",
            "--graphics-backend",
            "metal",
            "--resolution",
            preset,
            "--trace",
            "--wall-seconds",
            "20",
        ]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "preset={preset} failed status={:?} stderr={stderr}",
            out.status.code()
        );
        assert!(
            stderr.contains(
                "trace graphics backend=metal frames=120 last_draws=1 width=64 height=64"
            ),
            "stderr={stderr}"
        );
        let expected_present = format!(
            "trace present output={expected_output} source=64x64 frames=120 upscaler=bilinear tex_allocs=3 tex_reuses=117 staging_allocs=0"
        );
        assert!(
            stderr.contains(&expected_present),
            "missing '{expected_present}' in stderr:\n{stderr}"
        );
    }
}

#[test]
fn cli_present_window_defaults_to_1080p_and_supports_1440p() {
    if !cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        return;
    }
    let pe = first_light_pe();
    let pe = pe.to_str().unwrap();

    // Default --present-window uses 1080p (1920x1080).
    let out_default = run_xenora(&[
        "run",
        "--pe",
        pe,
        "--experimental",
        "--graphics-backend",
        "metal",
        "--present-window",
        "--wall-seconds",
        "20",
    ]);
    let stderr_default = String::from_utf8_lossy(&out_default.stderr);
    assert!(
        out_default.status.success(),
        "default window failed: {stderr_default}"
    );
    assert!(
        stderr_default.contains("presented 120 guest frames on native CAMetalLayer")
            && stderr_default.contains("output=1920x1080")
            && stderr_default.contains("tex_allocs=3, tex_reuses=117"),
        "stderr={stderr_default}"
    );

    // High-quality 1440p mode uses 2560x1440.
    let out_1440p = run_xenora(&[
        "run",
        "--pe",
        pe,
        "--experimental",
        "--graphics-backend",
        "metal",
        "--present-window",
        "--resolution",
        "1440p",
        "--wall-seconds",
        "20",
    ]);
    let stderr_1440p = String::from_utf8_lossy(&out_1440p.stderr);
    assert!(
        out_1440p.status.success(),
        "1440p window failed: {stderr_1440p}"
    );
    assert!(
        stderr_1440p.contains("presented 120 guest frames on native CAMetalLayer")
            && stderr_1440p.contains("output=2560x1440")
            && stderr_1440p.contains("tex_allocs=3, tex_reuses=117"),
        "stderr={stderr_1440p}"
    );
}

#[test]
fn cli_headless_nearest_upscaler_is_forwarded_to_metal_presentation() {
    if !cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        return;
    }
    let pe = first_light_pe();
    let pe = pe.to_str().unwrap();
    let out = run_xenora(&[
        "run",
        "--pe",
        pe,
        "--experimental",
        "--graphics-backend",
        "metal",
        "--resolution",
        "720p",
        "--upscaler",
        "nearest",
        "--trace",
        "--wall-seconds",
        "20",
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "nearest run failed: {stderr}");
    assert!(
        stderr.contains("trace present output=1280x720 source=64x64 frames=120 upscaler=nearest"),
        "stderr={stderr}"
    );
}

#[test]
fn present_diagnostic_accepts_4k_alias_and_checks_exact_pixels() {
    if !cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        return;
    }
    let out = run_xenora(&[
        "present",
        "--mode",
        "headless",
        "--resolution",
        "4k",
        "--frames",
        "2",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "present 4k failed stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("16588800 exact RGBA8 pixels checked at 3840x2160"),
        "stdout={stdout}"
    );
}
