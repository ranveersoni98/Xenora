// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const SCENE_PATH: &str = r"C:\hosted-scene.txt";
static NEXT_DIRECTORY: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        loop {
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "xenora graphics backend {} {sequence}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create test directory {}: {error}", path.display()),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn the_hosted_textured_shader_binds_the_guest_texture_and_sampler() {
    let msl = xenora::hosted_graphics::compile_sampled_shader().expect("translate image_sample_lz");
    assert!(
        msl.contains("texture2d<float, access::sample> tex0 [[texture(0)]]"),
        "{msl}"
    );
    assert!(msl.contains("sampler samp0 [[sampler(0)]]"), "{msl}");
    assert!(msl.contains("tex0.sample(samp0, float2("), "{msl}");
}

fn runner(image: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command.args(["run", "--experimental", "--pe"]).arg(image);
    command
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_graphics_trace(output: &Output, expected: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let graphics: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("trace graphics "))
        .collect();
    assert_eq!(graphics, [expected], "{stderr}");
}

fn build_hosted_guest(scratch: &Scratch) -> PathBuf {
    let output_dir = scratch.0.join("hosted");
    let build = Command::new("sh")
        .arg(root().join("tests/compat_fixtures/build-hosted-graphics.sh"))
        .arg(&output_dir)
        .output()
        .expect("build the original hosted graphics guest");
    assert_exit(&build, 0);
    output_dir.join("hosted-graphics-O2.exe")
}

fn run_hosted_guest(image: &Path, export: &Path, backend: Option<&str>) -> Output {
    let mut command = runner(image);
    command
        .args(["--trace", "--max-steps", "1000000", "--wall-seconds", "15"])
        .args(["--export-guest-file", SCENE_PATH])
        .arg(export);
    if let Some(backend) = backend {
        command.args(["--graphics-backend", backend]);
    }
    command
        .args(["--", SCENE_PATH])
        .output()
        .expect("run the original hosted graphics guest")
}

#[test]
fn default_and_explicit_reference_render_the_same_hosted_guest() {
    let scratch = Scratch::new();
    let image = build_hosted_guest(&scratch);
    for (backend, name) in [(None, "default"), (Some("reference"), "explicit")] {
        let export = scratch.0.join(format!("{name}-scene.txt"));
        let output = run_hosted_guest(&image, &export, backend);
        assert_exit(&output, 0);
        assert_eq!(output.stdout, b"hosted graphics: two frames\r\n");
        if backend.is_some() {
            assert_graphics_trace(
                &output,
                "trace graphics backend=reference frames=2 last_draws=1 width=8 height=8",
            );
        } else {
            assert!(!String::from_utf8_lossy(&output.stderr).contains("trace graphics "));
        }
        assert_eq!(fs::read(export).unwrap(), b"inside\r\noutside\r\n");
    }
}

#[test]
fn packaged_program_with_no_draw_reports_no_presentation() {
    let fixtures = root().join("fixtures/pe/multidll");
    let output = runner(&fixtures.join("multidll-consumer.exe"))
        .args(["--trace", "--graphics-backend", "reference", "--package"])
        .arg(fixtures.join("xenora_chain.dll"))
        .arg("--package")
        .arg(fixtures.join("xenora_math.dll"))
        .output()
        .expect("run the original multi-DLL guest");
    assert_exit(&output, 70);
    assert!(output.stdout.is_empty());
    assert_graphics_trace(
        &output,
        "trace graphics backend=none frames=0 last_draws=0 width=0 height=0",
    );
}

#[test]
fn graphics_backend_rejects_missing_unknown_and_duplicate_values() {
    let image = root().join("fixtures/pe/guest-fence.exe");
    for flags in [
        &["--graphics-backend"][..],
        &["--graphics-backend", "invalid"],
        &[
            "--graphics-backend",
            "reference",
            "--graphics-backend",
            "metal",
        ],
    ] {
        let output = runner(&image).args(flags).output().expect("run xenora");
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("--graphics-backend"));
    }
}

#[test]
fn graphics_backend_option_is_refused_for_the_trusted_fixture() {
    let image = root().join("fixtures/pe/trusted-runner.exe");
    for backend in ["reference", "metal"] {
        let output = runner(&image)
            .args(["--graphics-backend", backend])
            .output()
            .expect("run xenora");
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("--graphics-backend"));
    }
}

#[test]
#[ignore = "requires a native Metal device and validation enabled"]
fn metal_renders_and_verifies_two_hosted_frames() {
    let scratch = Scratch::new();
    let image = build_hosted_guest(&scratch);
    let export = scratch.0.join("metal-scene.txt");
    let output = run_hosted_guest(&image, &export, Some("metal"));
    assert_exit(&output, 0);
    assert_eq!(output.stdout, b"hosted graphics: two frames\r\n");
    assert_graphics_trace(
        &output,
        "trace graphics backend=metal frames=2 last_draws=1 width=8 height=8",
    );
    assert_eq!(fs::read(export).unwrap(), b"inside\r\noutside\r\n");
}

#[test]
#[ignore = "requires a native Metal device and validation enabled"]
fn metal_runs_the_existing_two_queue_guest_fence_fixture() {
    let image = root().join("fixtures/pe/guest-fence.exe");
    let output = runner(&image)
        .args([
            "--graphics-backend",
            "metal",
            "--trace",
            "--max-steps",
            "1000000",
            "--wall-seconds",
            "15",
        ])
        .output()
        .expect("run the guest fence fixture");
    assert_exit(&output, 0);
    assert!(output.stdout.is_empty());
    assert_graphics_trace(
        &output,
        "trace graphics backend=metal frames=2 last_draws=1 width=4 height=3",
    );
}

// Exercise the production hosted adapter, not an integration-test draw callback.
fn exported_texture_frame(backend: &str, fixture: &str, guest_path: &str) -> Vec<u8> {
    let scratch = Scratch::new();
    let images = scratch.0.join("images");
    let build = Command::new("sh")
        .arg(root().join("tests/compat_fixtures/build-guest-textured.sh"))
        .arg(&images)
        .output()
        .unwrap();
    assert_exit(&build, 0);
    let frame = scratch.0.join("frame.rgba");
    let run = runner(&images.join(fixture))
        .args([
            "--graphics-backend",
            backend,
            "--trace",
            "--max-steps",
            "1000000",
            "--wall-seconds",
            "15",
            "--export-guest-file",
            guest_path,
        ])
        .arg(&frame)
        .output()
        .unwrap();
    assert_exit(&run, 0);
    assert_graphics_trace(
        &run,
        &format!("trace graphics backend={backend} frames=1 last_draws=1 width=8 height=8"),
    );
    fs::read(frame).unwrap()
}

fn check_exported_bc1_frame(backend: &str) {
    let frame = exported_texture_frame(
        backend,
        "guest-textured-bc1-export-O1.exe",
        r"C:\bc1-frame.rgba",
    );
    assert_eq!(frame, [0, 255, 0, 255].repeat(64));
}

#[test]
fn reference_exports_the_guest_bc1_frame() {
    check_exported_bc1_frame("reference");
}

#[test]
#[ignore = "requires native Metal and BC texture support"]
fn metal_exports_the_guest_bc1_frame() {
    check_exported_bc1_frame("metal");
}

fn check_exported_mirror_frame(backend: &str) {
    let frame = exported_texture_frame(
        backend,
        "guest-textured-mirror-O1.exe",
        r"C:\mirror-frame.rgba",
    );
    // Point samples across one mirrored U period select 0,0,1,1,1,1,0,0.
    // With MIRROR_ONCE on V, the first six rows select the bottom texels.
    let top = [10, 10, 20, 20, 20, 20, 10, 10];
    let bottom = [30, 30, 40, 40, 40, 40, 30, 30];
    let expected: Vec<u8> = [bottom, bottom, bottom, bottom, bottom, bottom, top, top]
        .into_iter()
        .flatten()
        .flat_map(|r| [r, 0, 0, 255])
        .collect();
    assert_eq!(frame, expected);
}

#[test]
fn reference_exports_the_guest_mirror_frame() {
    check_exported_mirror_frame("reference");
}

#[test]
#[ignore = "requires a native Metal device"]
fn metal_exports_the_guest_mirror_frame() {
    check_exported_mirror_frame("metal");
}

fn check_guest_sampler_desc(backend: &str) {
    let pixels =
        exported_texture_frame(backend, "guest-textured-desc-O1.exe", r"C:\desc-frame.rgba");
    let top = [10, 10, 20, 20, 10, 10, 20, 20];
    let bottom = [30, 30, 40, 40, 30, 30, 40, 40];
    let white = [255; 8];
    let expected: Vec<u8> = [white, white, top, top, bottom, bottom, white, white]
        .into_iter()
        .flatten()
        .flat_map(|r| if r == 255 { [255; 4] } else { [r, 0, 0, 255] })
        .collect();
    assert_eq!(pixels, expected);
}
#[test]
fn reference_samples_guest_wrap_and_border_desc() {
    check_guest_sampler_desc("reference");
}
#[test]
#[ignore = "requires native Metal"]
fn metal_samples_guest_wrap_and_border_desc() {
    check_guest_sampler_desc("metal");
}

/// Every pixel samples the view's most detailed level at `(0.25, 0.5)`; the
/// texel values follow `guest_textured.c`: level `L` texel `i` is
/// `(10 + 60L + i, 200 - 60L, 5i, 255)`.
fn check_exported_mip_frames(backend: &str) {
    for (fixture, expected) in [
        // 4 by 4: texel (1, 2), index 9.
        ("guest-textured-mip0-O1.exe", [19, 200, 45, 255]),
        // 2 by 2: texel (0, 1), index 2.
        ("guest-textured-mip1-O2.exe", [72, 140, 10, 255]),
        // 1 by 1.
        ("guest-textured-mip2-O1.exe", [130, 80, 0, 255]),
        // Level 1 of the BC1 chain is the red block.
        ("guest-textured-mip-bc1-O1.exe", [255, 0, 0, 255]),
    ] {
        let frame = exported_texture_frame(backend, fixture, r"C:\mip-frame.rgba");
        assert_eq!(frame, expected.repeat(64), "{backend} {fixture}");
    }
}

#[test]
fn reference_samples_guest_mip_levels() {
    check_exported_mip_frames("reference");
}

#[test]
#[ignore = "requires native Metal and BC texture support"]
fn metal_samples_guest_mip_levels() {
    check_exported_mip_frames("metal");
}
