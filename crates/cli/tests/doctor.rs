// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn doctor() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command.arg("doctor");
    command
}

fn report(output: Output, expected_code: i32) -> String {
    assert_eq!(output.status.code(), Some(expected_code), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).expect("UTF-8 diagnostics")
}

#[test]
fn doctor_skips_unconfigured_inputs() {
    let summary = report(doctor().output().expect("launch Xenora"), 0);
    assert!(summary.contains(&format!("Build architecture: {}", std::env::consts::ARCH)));
    assert!(summary.contains("macOS release:"));
    assert!(summary.contains("Native Metal backend:"));
    for label in [
        "PE headers",
        "Content directory",
        "Save directory",
        "MicrosoftGame.config",
    ] {
        assert!(summary.contains(&format!("{label}: skipped (unconfigured)")));
    }
}

#[test]
fn doctor_reports_native_device_snapshots_without_requiring_hardware() {
    let summary = report(doctor().output().expect("launch Xenora"), 0);
    let field = |prefix| {
        summary
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap_or_else(|| panic!("missing {prefix} in {summary}"))
    };
    let audio_count = field("CoreAudio devices: ");
    let default_output = field("CoreAudio default output: ");
    let controller_count = field("GameController connected controllers: ");
    // These are discovery snapshots. Zero is valid, and a query error remains
    // informational. The test does not claim playback or physical input works.
    if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        assert!(audio_count == "unavailable" || audio_count.parse::<u32>().is_ok());
        assert!(matches!(default_output, "present" | "none" | "unavailable"));
        assert!(controller_count == "unavailable" || controller_count.parse::<usize>().is_ok());
    } else {
        assert_eq!(
            [audio_count, default_output, controller_count],
            ["unavailable"; 3]
        );
    }
}

#[test]
fn doctor_checks_inputs_without_disclosing_paths_or_creating_files() {
    let authored =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/delay-imports.exe");
    let temp =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("doctor-{}", std::process::id()));
    fs::create_dir_all(&temp).unwrap();
    let fixture = temp.join("private-fixture.exe");
    fs::copy(authored, &fixture).unwrap();
    let directory = temp.join("private-location");
    fs::create_dir(&directory).unwrap();

    let summary = report(
        doctor()
            .arg("--pe")
            .arg(&fixture)
            .arg("--content")
            .arg(&directory)
            .arg("--save-dir")
            .arg(&directory)
            .output()
            .expect("launch Xenora"),
        0,
    );
    assert!(summary.contains("PE headers: valid AMD64 PE32+"));
    assert!(summary.contains("Content directory: readable"));
    assert!(summary.contains("Save directory: readable (write access unchecked)"));
    assert!(!summary.contains("private-"));
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);

    let invalid = temp.join("private-bad.exe");
    fs::write(&invalid, b"private-binary-content").unwrap();
    let missing = temp.join("private-missing");
    let summary = report(
        doctor()
            .arg("--pe")
            .arg(&invalid)
            .arg("--content")
            .arg(&fixture)
            .arg("--save-dir")
            .arg(&missing)
            .output()
            .expect("launch Xenora"),
        1,
    );
    assert!(summary.contains("PE headers: expected a readable AMD64 PE32+ file"));
    assert!(summary.contains("Content directory: expected a readable directory"));
    assert!(summary.contains("Save directory: expected a readable directory"));
    assert!(!summary.contains("private-"));
    assert!(!missing.exists());
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn doctor_json_mode_is_versioned_and_never_echoes_private_paths() {
    let temp =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("doctor-json-{}", std::process::id()));
    fs::create_dir_all(&temp).unwrap();
    let fixture = temp.join("private-fixture.exe");
    let authored =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/delay-imports.exe");
    fs::copy(authored, &fixture).unwrap();

    let summary = report(
        doctor()
            .arg("--json")
            .arg("--pe")
            .arg(&fixture)
            .output()
            .expect("launch Xenora"),
        0,
    );
    assert!(summary.contains("\"schema_version\": 1"), "{summary}");
    assert!(summary.contains("\"status\": \"PASS\""), "{summary}");
    assert!(summary.contains("\"name\": \"PE headers\""), "{summary}");
    assert!(
        !summary.contains("private-"),
        "JSON must not echo input paths: {summary}"
    );
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn doctor_markdown_mode_groups_sections_once() {
    let summary = report(
        doctor().arg("--markdown").output().expect("launch Xenora"),
        0,
    );
    assert!(summary.contains("# Xenora Doctor report"), "{summary}");
    assert_eq!(summary.matches("## metal").count(), 1, "{summary}");
    assert!(summary.contains("| PASS |"), "{summary}");
}

#[test]
fn doctor_self_test_verifies_supporting_libraries() {
    let summary = report(
        doctor().arg("--self-test").output().expect("launch Xenora"),
        0,
    );
    for name in ["Save round-trip", "Import CSV parse", "Decoder smoke"] {
        assert!(summary.contains(&format!("[PASS] {name}:")), "{summary}");
    }
}

#[test]
fn doctor_output_writes_the_report_to_the_requested_file_only() {
    let temp =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("doctor-out-{}", std::process::id()));
    fs::create_dir_all(&temp).unwrap();
    let target = temp.join("report.txt");
    let summary = report(
        doctor()
            .arg("--output")
            .arg(&target)
            .output()
            .expect("launch Xenora"),
        0,
    );
    assert!(
        !summary.contains("Build architecture:"),
        "stdout stays a confirmation: {summary}"
    );
    let written = fs::read_to_string(&target).expect("report file written");
    assert!(written.contains("Build architecture:"), "{written}");
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn doctor_rejects_conflicting_output_modes() {
    let output = doctor()
        .args(["--json", "--markdown"])
        .output()
        .expect("launch Xenora");
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[test]
fn doctor_rejects_bad_syntax_without_echoing_arguments() {
    for args in [
        &["--private-argument"][..],
        &["--save-dir"],
        &["--pe", "--content", "private-value"],
        &["--pe", "private-first", "--pe", "private-second"],
        &["--microsoft-game-config", "private-config"],
        &["--pe", "private-pe", "--microsoft-game-config"],
    ] {
        let output = doctor().args(args).output().expect("launch Xenora");
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).expect("UTF-8 diagnostics");
        assert!(stderr.starts_with("usage: xenora doctor"));
        assert!(!stderr.contains("private-"));
    }
}

#[cfg(target_os = "macos")]
fn manifest_test_directory(suffix: &str) -> std::path::PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "doctor-private-manifest-{}-{suffix}",
        std::process::id()
    ));
    fs::create_dir(&path).unwrap();
    let authored =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/delay-imports.exe");
    fs::copy(authored, path.join("private-selected PE.exe")).unwrap();
    path
}

#[cfg(target_os = "macos")]
#[test]
fn doctor_matches_an_explicit_manifest_to_the_selected_pe_without_disclosing_paths() {
    let directory = manifest_test_directory("match");
    let manifest = directory.join("private-config.xml");
    let bytes = br#"<?xml version="1.0" encoding="utf-8"?>
        <!-- The private file stays on the host. -->
        <Game configVersion="1">
          <Identity Publisher="private publisher" />
          <ExecutableList>
            <Executable Name = 'PRIVATE-SELECTED PE.EXE' TargetDeviceFamily = "Scarlett"/>
          </ExecutableList>
        </Game>"#;
    fs::write(&manifest, bytes).unwrap();

    let summary = report(
        doctor()
            .current_dir(&directory)
            .args(["--pe", "private-selected PE.exe"])
            .arg("--microsoft-game-config")
            .arg(&manifest)
            .output()
            .unwrap(),
        0,
    );
    assert!(
        summary.contains("selected executable declaration matched (declared target: Scarlett)")
    );
    assert!(!summary.contains("private-") && !summary.contains("private publisher"));
    assert_eq!(fs::read(&manifest).unwrap(), bytes);
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);

    fs::write(
        &manifest,
        br#"<Game><ExecutableList><Executable Name="private-selected PE.exe"/></ExecutableList></Game>"#,
    )
    .unwrap();
    let summary = report(
        doctor()
            .arg("--pe")
            .arg(directory.join("private-selected PE.exe"))
            .arg("--microsoft-game-config")
            .arg(&manifest)
            .output()
            .unwrap(),
        0,
    );
    assert!(summary.contains("declared target: unspecified"));
    fs::remove_dir_all(directory).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn doctor_rejects_bad_manifest_declarations_without_printing_input_values() {
    let directory = manifest_test_directory("bad");
    let manifest = directory.join("private-config.xml");
    for invalid in [
        &br#"<Game><ExecutableList><Executable Name="private-unselected.exe"/></ExecutableList></Game>"#[..],
        &br#"<Game></Game><ExecutableList><Executable Name="private-selected PE.exe"/></ExecutableList>"#[..],
        &br#"<Game><ExecutableList><Executable Name="private-selected PE.exe"/></Game>"#[..],
        &br#"<Game><ExecutableList><Executable Name="private-selected PE.exe" TargetDeviceFamily="PC" TargetDeviceFamily="Scarlett"/></ExecutableList></Game>"#[..],
        &br#"<Game><ExecutableList><Executable Name="./private-selected PE.exe"/></ExecutableList></Game>"#[..],
    ] {
        fs::write(&manifest, invalid).unwrap();
        let summary = report(
            doctor()
                .arg("--pe")
                .arg(directory.join("private-selected PE.exe"))
                .arg("--microsoft-game-config")
                .arg(&manifest)
                .output()
                .unwrap(),
            1,
        );
        assert!(summary.contains("MicrosoftGame.config:"));
        assert!(!summary.contains("declaration matched") && !summary.contains("private-"));
    }
    fs::remove_dir_all(directory).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn doctor_refuses_oversized_and_nonregular_manifest_files() {
    use std::os::unix::fs::symlink;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let directory = manifest_test_directory("files");
    let pe = directory.join("private-selected PE.exe");
    let oversized = directory.join("private-large.xml");
    fs::File::create(&oversized)
        .unwrap()
        .set_len(256 * 1024 + 1)
        .unwrap();
    let regular = directory.join("private-target.xml");
    fs::write(
        &regular,
        br#"<Game><ExecutableList><Executable Name="private-selected PE.exe"/></ExecutableList></Game>"#,
    )
    .unwrap();
    let linked = directory.join("private-link.xml");
    symlink(&regular, &linked).unwrap();
    let pipe = directory.join("private-pipe");
    assert!(
        Command::new("/usr/bin/mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );

    for (path, reason) in [
        (&oversized, "manifest exceeds the 256 KiB limit"),
        (&linked, "expected a readable regular manifest file"),
        (&directory, "expected a readable regular manifest file"),
        (&pipe, "expected a readable regular manifest file"),
    ] {
        let mut child = doctor()
            .arg("--pe")
            .arg(&pe)
            .arg("--microsoft-game-config")
            .arg(path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("manifest preflight did not return");
            }
            std::thread::yield_now();
        }
        let summary = report(child.wait_with_output().unwrap(), 1);
        assert!(summary.contains(reason), "{summary}");
        assert!(!summary.contains("private-"));
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn doctor_self_test_is_a_repeatable_supporting_systems_witness() {
    // IRONHEART V1 (§30/§31): the opt-in self-test exercises the production
    // CLI path across save, import metadata, decoder, media clock, input
    // routing, filesystem, configuration, profile and cache roots. Running
    // it three times back-to-back is a bounded stability check: every run
    // must produce the same nine passing probes with no leftover probe
    // directories and no paths in the report.
    let probes = [
        "Save round-trip",
        "Import CSV parse",
        "Decoder smoke",
        "Media timestamp conversion",
        "Input state transition",
        "Filesystem round-trip",
        "Configuration validation",
        "Profile fixture isolation",
        "Cache roots",
    ];
    for run in 0..3 {
        let summary = report(
            doctor()
                .arg("--self-test")
                .arg("--json")
                .output()
                .expect("launch Xenora"),
            0,
        );
        for probe in probes {
            let needle = format!("\"name\": \"{probe}\", \"status\": \"PASS\"");
            assert!(
                summary.contains(&needle),
                "run {run}: missing {needle}\n{summary}"
            );
        }
        assert!(!summary.contains("xenora-doctor-"), "run {run}: {summary}");
        assert!(!summary.contains("private-"), "run {run}: {summary}");
    }
    let leftovers: Vec<_> = fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("xenora-doctor-"))
        })
        .collect();
    assert!(leftovers.is_empty(), "probe leftovers: {leftovers:?}");
}
