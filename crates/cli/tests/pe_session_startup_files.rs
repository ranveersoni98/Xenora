// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const ORIGINAL: [u8; 8] = [0, 0x96, 0x0d, 0x0a, 0xff, 1, 0, 0x73];

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "pe-session-startup-files-{}-{id}",
            std::process::id()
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
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/xtre-startup-files")
        .join(name)
}

fn session(scratch: &Scratch) -> Command {
    let replay = scratch.0.join("empty-replay.txt");
    fs::write(&replay, []).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora-pe-session"));
    command
        .args(["--experimental", "--pe"])
        .arg(fixture("xtre-startup-files-persistent.exe"))
        .args(["--phase-seconds", "3", "--replay"])
        .arg(replay);
    command
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn fresh_pe_session_reopens_an_explicit_file_from_an_earlier_worker() {
    let scratch = Scratch::new();
    let original = scratch.0.join("original.bin");
    let modified = scratch.0.join("modified.bin");
    let produced = Command::new(env!("CARGO_BIN_EXE_xenora"))
        .args(["run", "--experimental", "--pe"])
        .arg(fixture("xtre-startup-files-producer.exe"))
        .args(["--export-guest-file", r"C:\Journal.bin"])
        .arg(&original)
        .output()
        .unwrap();
    assert_exit(&produced, 0);
    assert_eq!(fs::read(&original).unwrap(), ORIGINAL);

    let isolated = session(&scratch).output().unwrap();
    assert_exit(&isolated, 125);
    assert!(isolated.stdout.is_empty());

    let resumed = session(&scratch)
        .args(["--startup-file", r"C:\JoUrNaL.bin"])
        .arg(&original)
        .args(["--export-guest-file", r"C:\Journal.bin"])
        .arg(&modified)
        .output()
        .unwrap();
    assert_exit(&resumed, 0);
    assert_eq!(resumed.stdout, b"ready\ndone frames=0\n");
    let mut changed = ORIGINAL;
    changed[0] = 0xa5;
    assert_eq!(fs::read(&modified).unwrap(), changed);
    assert_eq!(fs::read(&original).unwrap(), ORIGINAL);
}

#[test]
fn export_matches_startup_file_with_unicode_case_variants() {
    let scratch = Scratch::new();
    let journal = scratch.0.join("journal.bin");
    fs::write(&journal, ORIGINAL).unwrap();
    let source = scratch.0.join("metadata.bin");
    let payload = b"\0\xffsidecar\r\n";
    fs::write(&source, payload).unwrap();
    let destination = scratch.0.join("metadata-export.bin");

    let output = session(&scratch)
        .args(["--startup-file", r"C:\Journal.bin"])
        .arg(&journal)
        .args(["--startup-file", r"C:\État.bin"])
        .arg(&source)
        .args(["--export-guest-file", r"C:\.\ÉTAT.BIN"])
        .arg(&destination)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(output.stdout, b"ready\ndone frames=0\n");
    assert_eq!(fs::read(destination).unwrap(), payload);
    assert_eq!(fs::read(source).unwrap(), payload);
}

#[test]
fn startup_file_admission_refuses_bad_batches_before_ready() {
    let scratch = Scratch::new();
    let source = scratch.0.join("seed.bin");
    fs::write(&source, ORIGINAL).unwrap();
    let destination = scratch.0.join("forbidden-export.bin");

    let duplicate = session(&scratch)
        .args(["--startup-file", "Journal.bin"])
        .arg(&source)
        .args(["--startup-file", r"C:\JOURNAL.BIN"])
        .arg(&source)
        .args(["--export-guest-file", r"C:\Journal.bin"])
        .arg(&destination)
        .output()
        .unwrap();
    assert_exit(&duplicate, 125);
    assert!(duplicate.stdout.is_empty());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("duplicate startup file path"));
    assert!(!destination.exists());

    let directory = session(&scratch)
        .args(["--startup-file", "Journal.bin"])
        .arg(&scratch.0)
        .output()
        .unwrap();
    assert_exit(&directory, 125);
    assert!(directory.stdout.is_empty());
    assert!(String::from_utf8_lossy(&directory.stderr).contains("expected a regular file"));

    let first = scratch.0.join("first.bin");
    File::create(&first).unwrap().set_len(8 << 20).unwrap();
    let second = scratch.0.join("second.bin");
    File::create(&second)
        .unwrap()
        .set_len((8 << 20) + 1)
        .unwrap();
    let oversized = session(&scratch)
        .args(["--startup-file", "Journal.bin"])
        .arg(first)
        .args(["--startup-file", "second.bin"])
        .arg(second)
        .output()
        .unwrap();
    assert_exit(&oversized, 125);
    assert!(oversized.stdout.is_empty());
    assert!(String::from_utf8_lossy(&oversized.stderr).contains("exceeds 8388608 bytes"));
}

#[test]
fn missing_startup_file_operand_is_a_usage_error() {
    let scratch = Scratch::new();
    let output = session(&scratch)
        .args(["--startup-file", "Journal.bin"])
        .output()
        .unwrap();
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--startup-file needs a host path"));
}
