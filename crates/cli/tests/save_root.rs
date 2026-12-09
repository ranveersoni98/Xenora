// SPDX-License-Identifier: GPL-3.0-or-later

//! Exercise offline save persistence across two ordinary CLI workers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "xenora-cli-saves-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture(name: &str) -> PathBuf {
    static OUTPUT: OnceLock<PathBuf> = OnceLock::new();
    OUTPUT
        .get_or_init(|| {
            let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("cli-save-fixtures-{}", std::process::id()));
            let script = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/compat_fixtures/build-xgamesave-guest.sh");
            let build = Command::new("sh")
                .arg(script)
                .arg(&path)
                .arg("--ordinary")
                .output()
                .unwrap();
            assert_status(&build, 0);
            path
        })
        .join(name)
}

fn invocation(name: &str, cwd: &Path, root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command
        .current_dir(cwd)
        .env_remove("XENORA_LOCAL_PROFILE")
        .env_remove("XENORA_PROFILE_ROOT")
        .env("XENORA_SAVE_ROOT", root)
        .args(["run", "--experimental", "--pe"])
        .arg(fixture(name))
        .args([
            "--gdk-runtime",
            "synthetic",
            "--env",
            "XENORA_SAVE_ROOT=guest-override",
        ]);
    command
}

fn run(name: &str, cwd: &Path, root: &Path) -> Output {
    invocation(name, cwd, root).output().unwrap()
}

fn assert_status(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn offline_saves_persist_across_ordinary_cli_workers() {
    let scratch = Scratch::new();
    let root = scratch.0.join("saves");
    assert_status(&run("xgamesave-write.exe", &scratch.0, &root), 0);
    assert!(root.join("sessions").is_dir());
    assert_status(&run("xgamesave-read.exe", &scratch.0, &root), 0);
    assert!(!scratch.0.join("guest-override").exists());
}

#[test]
fn rejected_async_save_starts_leave_committed_bytes_unchanged() {
    let scratch = Scratch::new();
    let root = scratch.0.join("saves");
    assert_status(&run("xgamesave-write.exe", &scratch.0, &root), 0);
    // The writer uses the legacy fixture session and container "slot1".
    let snapshot = root
        .join("sessions/u1-eGVub3JhLXhnYW1lc2F2ZS1maXh0dXJl/containers/736c6f7431/container.xnsv");
    let committed = fs::read(&snapshot).unwrap();

    assert_status(&run("xgamesave-reject-async.exe", &scratch.0, &root), 0);
    assert_eq!(fs::read(snapshot).unwrap(), committed);
    // The original reader checks both blob names, their lengths and exact bytes.
    assert_status(&run("xgamesave-read.exe", &scratch.0, &root), 0);
}

#[test]
fn invalid_host_save_root_refuses_the_provider() {
    let scratch = Scratch::new();
    for invalid in ["", "relative-saves"] {
        // Exit 21 is the fixture's provider initialization failure.
        assert_status(
            &run("xgamesave-write.exe", &scratch.0, Path::new(invalid)),
            21,
        );
    }
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 0);
}

fn profile_command(action: &str, profiles: &Path, key: Option<&str>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command.args(["profiles", action]);
    if let Some(key) = key {
        command.arg(key);
    }
    command.arg("--root").arg(profiles);
    command
}

fn create_profile(profiles: &Path, key: &str, display: &str) -> Output {
    profile_command("create", profiles, Some(key))
        .args([
            "--display-name",
            display,
            "--locale",
            "fr-CA",
            "--region",
            "CA",
        ])
        .output()
        .unwrap()
}

fn named_invocation(
    name: &str,
    scratch: &Path,
    saves: &Path,
    profiles: &Path,
    key: &str,
) -> Command {
    let mut command = invocation(name, scratch, saves);
    command
        .env("XENORA_LOCAL_PROFILE", key)
        .env("XENORA_PROFILE_ROOT", profiles);
    command
}

fn observed_profile(output: &Output, expected_tag: &str) -> u64 {
    assert_status(output, 0);
    let id = u64::from_le_bytes(output.stdout[..8].try_into().unwrap());
    assert_eq!(output.stdout[8..].last(), Some(&0));
    assert_eq!(
        &output.stdout[8..output.stdout.len() - 1],
        expected_tag.as_bytes()
    );
    id
}

#[test]
fn host_selected_profiles_keep_user_identity_and_save_namespaces_across_workers() {
    let scratch = Scratch::new();
    let saves = scratch.0.join("saves");
    let profiles = scratch.0.join("profiles");
    let alpha = "Équipe Québec 東京";
    let beta = "Player Two";
    assert_status(&create_profile(&profiles, "beta", beta), 0);
    assert_status(&create_profile(&profiles, "alpha", alpha), 0);
    assert_status(&create_profile(&profiles, "alpha", "Changed"), 1);
    let listed = profile_command("list", &profiles, None).output().unwrap();
    assert_status(&listed, 0);
    assert_eq!(listed.stdout, b"alpha\nbeta\n");
    let inspection = profile_command("inspect", &profiles, Some("alpha"))
        .output()
        .unwrap();
    assert_status(&inspection, 0);
    let inspection = String::from_utf8(inspection.stdout).unwrap();
    assert!(inspection.contains(&format!("{alpha:?}")), "{inspection}");
    assert!(inspection.contains("fr-CA"), "{inspection}");
    assert!(
        inspection
            .lines()
            .any(|line| { line.to_ascii_lowercase().starts_with("region") && line.contains("CA") }),
        "{inspection}"
    );

    // A guest environment in the worker can claim beta but cannot select it,
    // even if it supplies a genuine named profile root.
    let mut default_probe = invocation("xgamesave-profile.exe", &scratch.0, &saves);
    default_probe
        .args(["--env", "XENORA_LOCAL_PROFILE=beta", "--env"])
        .arg(format!("XENORA_PROFILE_ROOT={}", profiles.display()));
    let legacy_id = observed_profile(&default_probe.output().unwrap(), "XenoraLocal");
    assert_eq!(legacy_id, 0x5845_4e4f_0000_0001);
    assert_status(&run("xgamesave-write.exe", &scratch.0, &saves), 0);

    let named = |name, key| named_invocation(name, &scratch.0, &saves, &profiles, key);
    let alpha_probe = named("xgamesave-profile.exe", "alpha")
        .args([
            "--env",
            "XENORA_LOCAL_PROFILE=beta",
            "--env",
            "XENORA_PROFILE_ROOT=wrong-root",
        ])
        .output()
        .unwrap();
    let alpha_id = observed_profile(&alpha_probe, alpha);
    let beta_id = observed_profile(
        &named("xgamesave-profile.exe", "beta").output().unwrap(),
        beta,
    );
    assert_ne!(alpha_id, beta_id);
    assert_eq!((alpha_id >> 56, beta_id >> 56), (0xd5, 0xd5));
    assert_eq!(
        observed_profile(
            &named("xgamesave-profile.exe", "alpha").output().unwrap(),
            alpha
        ),
        alpha_id
    );

    for (name, key) in [
        ("xgamesave-missing.exe", "alpha"),
        ("xgamesave-write.exe", "alpha"),
        ("xgamesave-missing.exe", "beta"),
        ("xgamesave-write.exe", "beta"),
        ("xgamesave-read.exe", "alpha"),
        ("xgamesave-read.exe", "beta"),
    ] {
        assert_status(&named(name, key).output().unwrap(), 0);
    }
    assert_status(&run("xgamesave-read.exe", &scratch.0, &saves), 0);

    // Keep the user fixed and change only the guest service configuration ID.
    for name in [
        "xgamesave-missing.exe",
        "xgamesave-write.exe",
        "xgamesave-read.exe",
    ] {
        let output = named(name, "alpha")
            .args(["--env", "XENORA_TEST_SAVE_SCID=a different title"])
            .output()
            .unwrap();
        assert_status(&output, 0);
    }
    for invalid in ["\u{7f}".to_owned(), "x".repeat(256)] {
        let output = named("xgamesave-write.exe", "alpha")
            .arg("--env")
            .arg(format!("XENORA_TEST_SAVE_SCID={invalid}"))
            .output()
            .unwrap();
        assert_status(&output, 21);
    }

    let mut sessions: Vec<String> = fs::read_dir(saves.join("sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    sessions.sort();
    assert_eq!(
        sessions,
        [
            "p1-9956349e7eee37d596295c7dc69b6e0374757a669c3f125913a34a25",
            "p1-d57b071abe80a02653ca1545e7f99f90fcee01766624a26448404f96",
            "p1-db883b2c90d562579521e7ad20166bda20f46e23b095c7ccc32be67f",
            "u1-eGVub3JhLXhnYW1lc2F2ZS1maXh0dXJl",
        ]
    );
}

#[test]
fn explicit_bad_profile_refuses_user_add_without_a_result_or_save_fallback() {
    let scratch = Scratch::new();
    let saves = scratch.0.join("saves");
    let profiles = scratch.0.join("profiles");
    assert_status(&create_profile(&profiles, "broken", "Broken fixture"), 0);
    fs::write(
        profiles.join("broken/guest-profile.xnpr"),
        b"invalid profile",
    )
    .unwrap();

    for key in [
        "",
        "UPPER",
        "../broken",
        "local-fixture-user",
        "missing",
        "broken",
    ] {
        let output = named_invocation("xgamesave-profile.exe", &scratch.0, &saves, &profiles, key)
            .output()
            .unwrap();
        // The guest verifies immediate E_INVALIDARG and that XUserAddResult
        // also fails, leaving no result handle to consume.
        assert_status(&output, 10);
        assert!(output.stdout.is_empty());
    }
    assert_status(&create_profile(&profiles, "healthy", "Healthy fixture"), 0);
    for root in [None, Some(Path::new("profiles")), Some(Path::new(""))] {
        let mut command = invocation("xgamesave-profile.exe", &scratch.0, &saves);
        command.env("XENORA_LOCAL_PROFILE", "healthy");
        if let Some(root) = root {
            command.env("XENORA_PROFILE_ROOT", root);
        }
        let output = command.output().unwrap();
        assert_status(&output, 10);
        assert!(output.stdout.is_empty());
    }
    assert!(!saves.exists());
}
