// SPDX-License-Identifier: GPL-3.0-or-later

use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use xenora_loader::module_graph::MAX_PACKAGE_MODULES;
use xenora_loader::module_store::{MAX_PROVISIONED_MODULES, MAX_PROVISIONED_TOTAL_BYTES};

const NOT_REGULAR: &str = "execution denied: a program must be a regular file";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "xenora-run-admission-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }

    fn run(&self, path: &Path, arguments: &[&str]) -> Output {
        let stdout = self.0.join("stdout");
        let stderr = self.0.join("stderr");
        // Files let the watchdog collect diagnostics even if a child worker
        // still holds its inherited descriptors when the supervisor is killed.
        let mut child = Command::new(env!("CARGO_BIN_EXE_xenora"))
            .args(["run", "--experimental", "--pe"])
            .arg(path)
            .args(["--startup-report", "--wall-seconds", "2"])
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(File::create(&stdout).unwrap())
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .expect("launch xenora run");
        let deadline = Instant::now() + Duration::from_secs(8);
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll xenora run") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().expect("reap stalled xenora run");
                panic!("xenora run stalled on {}", path.display());
            }
            thread::sleep(Duration::from_millis(10));
        };
        Output {
            status,
            stdout: fs::read(stdout).unwrap(),
            stderr: fs::read(stderr).unwrap(),
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn failure_report(output: &Output) -> &str {
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(125), "{stderr}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let mut reports = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("xenora-startup "));
    let report = reports.next().expect("expected one startup report");
    assert!(reports.next().is_none(), "{stderr}");
    assert!(report.contains(r#""protocol":"complete""#), "{report}");
    report
}

fn module_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/multidll")
        .join(name)
}

fn assert_module_admission_failure(output: &Output, reason: &str) {
    let report = failure_report(output);
    assert!(
        report.contains(r#""events":[],"last_completed_stage":null"#),
        "{report}"
    );
    assert!(
        report.contains(r#""kind":"known_failure","phase":"admission"#),
        "{report}"
    );
    assert!(report.contains(reason), "{report}");
}

#[test]
fn module_counts_are_checked_before_paths_are_opened() {
    let scratch = Scratch::new();
    let root = module_fixture("multidll-consumer.exe");
    let missing = scratch.0.join("missing.dll");
    let math = module_fixture("xenora_math.dll");

    let max_companions = MAX_PACKAGE_MODULES - 1;
    let mut companions = ["--package", math.to_str().unwrap()].repeat(max_companions);
    companions.extend(["--package", missing.to_str().unwrap()]);
    assert_module_admission_failure(
        &scratch.run(&root, &companions),
        &format!("{max_companions} companions"),
    );

    let mut provisioned = Vec::new();
    for index in 0..=MAX_PROVISIONED_MODULES {
        let path = if index == MAX_PROVISIONED_MODULES {
            &missing
        } else {
            &math
        };
        provisioned.push("--module".to_owned());
        provisioned.push(format!("provider-{index}.dll={}", path.display()));
    }
    let arguments: Vec<_> = provisioned.iter().map(String::as_str).collect();
    assert_module_admission_failure(
        &scratch.run(&root, &arguments),
        &format!("{MAX_PROVISIONED_MODULES} provisioned modules"),
    );
}

#[test]
fn module_identity_refusals_are_reported_as_admission() {
    let scratch = Scratch::new();
    let root = module_fixture("multidll-consumer.exe");
    let math = module_fixture("xenora_math.dll");
    let path = math.to_str().unwrap();
    let service = format!("kernel32.dll={path}");
    let first = format!("runtime_provider.dll={path}");
    let duplicate = format!("RUNTIME_PROVIDER.DLL={path}");
    let reserved = format!("XENORA_MATH.DLL={path}");
    let alias = scratch.0.join("XENORA_MATH.DLL");
    symlink(&math, &alias).unwrap();

    for (arguments, reason) in [
        (&["--module", &service][..], "collides with service module"),
        (&["--module", &first, "--module", &duplicate], "collides"),
        (&["--package", path, "--module", &reserved], "collides"),
        (
            &["--package", path, "--package", alias.to_str().unwrap()],
            "named more than once",
        ),
    ] {
        assert_module_admission_failure(&scratch.run(&root, arguments), reason);
    }
}

#[test]
fn invalid_companion_image_is_an_admission_failure() {
    let scratch = Scratch::new();
    let root = module_fixture("multidll-consumer.exe");
    let empty = scratch.0.join("empty.dll");
    File::create(&empty).unwrap();
    assert_module_admission_failure(
        &scratch.run(&root, &["--package", empty.to_str().unwrap()]),
        "not a supported PE32+ image",
    );
    let math = module_fixture("xenora_math.dll");
    let output = scratch.run(&empty, &["--package", math.to_str().unwrap()]);
    let report = failure_report(&output);
    assert!(
        report.contains(r#""kind":"known_failure","phase":"startup"#),
        "{report}"
    );
    assert!(report.contains("package index 0"), "{report}");
}

#[test]
fn module_snapshot_reads_use_the_remaining_byte_budget() {
    let scratch = Scratch::new();
    let root = module_fixture("multidll-consumer.exe");
    let math = module_fixture("xenora_math.dll");
    let remaining = MAX_PROVISIONED_TOTAL_BYTES - fs::metadata(&math).unwrap().len();
    let padded = scratch.0.join("padded.dll");
    fs::copy(&math, &padded).unwrap();
    File::options()
        .write(true)
        .open(&padded)
        .unwrap()
        .set_len(remaining + 1)
        .unwrap();

    let first = format!("first.dll={}", math.display());
    let second = format!("second.dll={}", padded.display());
    let expected = format!("exceeds the {remaining} byte budget");
    assert_module_admission_failure(
        &scratch.run(&root, &["--module", &first, "--module", &second]),
        &expected,
    );
    assert_module_admission_failure(
        &scratch.run(
            &root,
            &[
                "--package",
                math.to_str().unwrap(),
                "--package",
                padded.to_str().unwrap(),
            ],
        ),
        &expected,
    );
    let per_image = fs::metadata(&root)
        .unwrap()
        .len()
        .max(fs::metadata(&math).unwrap().len());
    let per_image_arg = per_image.to_string();
    assert_module_admission_failure(
        &scratch.run(
            &root,
            &[
                "--max-executable-bytes",
                &per_image_arg,
                "--module",
                &second,
            ],
        ),
        &format!("exceeds the {per_image} byte budget"),
    );
}

#[test]
fn valid_companions_and_a_provisioned_image_reach_guest_exit() {
    let scratch = Scratch::new();
    let root = module_fixture("multidll-consumer.exe");
    let math = module_fixture("xenora_math.dll");
    let chain = module_fixture("xenora_chain.dll");
    let provisioned = format!("separate.dll={}", math.display());
    let output = scratch.run(
        &root,
        &[
            "--trace",
            "--module",
            &provisioned,
            "--package",
            chain.to_str().unwrap(),
            "--package",
            math.to_str().unwrap(),
        ],
    );
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(70), "{stderr}");
    assert!(
        stderr.contains("trace provisioned-modules=1 store-bytes="),
        "{stderr}"
    );
    assert!(
        stderr.contains(r#""last_completed_stage":"entry_returned""#),
        "{stderr}"
    );
    assert!(
        stderr.contains(r#""kind":"guest_exit","guest_status":70"#),
        "{stderr}"
    );
}

#[test]
fn nonregular_programs_fail_admission_without_waiting_for_a_writer() {
    let scratch = Scratch::new();
    let fifo = scratch.0.join("program.fifo");
    let fifo_link = scratch.0.join("program.fifo.link");
    assert!(
        Command::new("/usr/bin/mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    symlink(&fifo, &fifo_link).unwrap();

    for (path, args) in [
        (fifo.as_path(), &[][..]),
        (fifo_link.as_path(), &["--sha256", &"0".repeat(64)][..]),
        (scratch.0.as_path(), &[][..]),
    ] {
        let output = scratch.run(path, args);
        let report = failure_report(&output);
        assert!(
            report.contains(r#""events":[],"last_completed_stage":null"#),
            "{report}"
        );
        assert!(
            report.contains(r#""kind":"known_failure","phase":"admission""#),
            "{report}"
        );
        assert!(report.contains(NOT_REGULAR), "{report}");
        assert!(
            std::str::from_utf8(&output.stderr)
                .unwrap()
                .lines()
                .any(|line| line == format!("run failed: {NOT_REGULAR}")),
            "{output:?}"
        );
    }
}

#[test]
fn regular_symlink_preserves_startup_and_digest_pinning() {
    let scratch = Scratch::new();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/delay-imports.exe");
    let link = scratch.0.join("program.exe");
    symlink(&fixture, &link).unwrap();

    let plain = scratch.run(&fixture, &[]);
    let expected = failure_report(&plain);
    assert!(
        expected.contains(r#""last_completed_stage":"relocated""#),
        "{expected}"
    );
    assert!(
        expected.contains(r#""kind":"known_failure","phase":"startup""#),
        "{expected}"
    );
    assert!(
        expected.contains("fixture-ordinary.dll!OrdinaryByName"),
        "{expected}"
    );
    assert_eq!(failure_report(&scratch.run(&link, &[])), expected);

    let digest = format!("{:x}", Sha256::digest(fs::read(&fixture).unwrap()));
    assert_eq!(
        failure_report(&scratch.run(&link, &["--sha256", &digest])),
        expected
    );
    let wrong_digest = scratch.run(&link, &["--sha256", &"0".repeat(64)]);
    let report = failure_report(&wrong_digest);
    assert!(
        report.contains(r#""kind":"known_failure","phase":"admission""#),
        "{report}"
    );
    assert!(report.contains("SHA-256 is not the one given"), "{report}");
}
