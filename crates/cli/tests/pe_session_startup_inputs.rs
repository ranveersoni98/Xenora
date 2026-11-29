// SPDX-License-Identifier: GPL-3.0-or-later

//! The authored session control stream and guest startup stdin are independent.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

const GUEST_ARGUMENTS: [&str; 4] = ["two words", "", "say\"hello", "Δ🚀"];
const GUEST_INPUT: &[u8] = &[0x41, 0, 0x0d, 0x0a, 0xff, 0x0d, 0x42, 0x0a];

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "xenora authored startup Δ-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::write(
            path.join("Boot guest.exe"),
            include_bytes!(
                "../../../fixtures/pe/xtre-startup-inputs/xtre-startup-inputs-persistent.exe"
            ),
        )
        .unwrap();
        Self(path)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xenora-pe-session"));
        command
            .args(["--experimental", "--phase-seconds", "5", "--pe"])
            .arg(self.0.join("Boot guest.exe"))
            .stdin(Stdio::null());
        command
    }

    fn guest_input(&self) -> PathBuf {
        let path = self.0.join("guest bytes Ω.bin");
        fs::write(&path, GUEST_INPUT).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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

fn assert_finished(output: &Output) {
    assert_status(output, 0);
    assert_eq!(output.stdout, b"ready\ndone frames=0\n");
}

#[test]
fn authored_manual_control_eof_is_independent_of_guest_stdin_and_argv() {
    let scratch = Scratch::new();
    let output = scratch
        .command()
        .arg("--deterministic-clock")
        .arg("--stdin-file")
        .arg(scratch.guest_input())
        .arg("--")
        .args(GUEST_ARGUMENTS)
        .output()
        .unwrap();
    assert_finished(&output);
}

#[test]
fn empty_replay_ignores_host_control_input_and_keeps_guest_startup_inputs() {
    let scratch = Scratch::new();
    let replay = scratch.0.join("empty plan.txt");
    fs::write(&replay, b"").unwrap();
    let host_control = scratch.0.join("unrelated controls.txt");
    fs::write(&host_control, b"invalid interactive input\n").unwrap();

    let output = scratch
        .command()
        .arg("--replay")
        .arg(replay)
        .arg("--stdin-file")
        .arg(scratch.guest_input())
        .arg("--")
        .args(GUEST_ARGUMENTS)
        .stdin(File::open(host_control).unwrap())
        .output()
        .unwrap();
    assert_finished(&output);
}

fn assert_refused(output: &Output, code: i32, diagnostic: &str) {
    assert_status(output, code);
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(diagnostic),
        "{output:?}"
    );
}

#[test]
fn stdin_file_admission_rejects_oversize_and_nonregular_files_before_ready() {
    let scratch = Scratch::new();
    let oversized = scratch.0.join("too much guest input.bin");
    File::create(&oversized)
        .unwrap()
        .set_len((1 << 20) + 1)
        .unwrap();
    let absent = scratch.0.join("absent stdin.bin");
    for (source, reason) in [
        (oversized.as_path(), Some("exceeds 1048576 bytes")),
        (scratch.0.as_path(), Some("expected a regular file")),
        (absent.as_path(), None),
    ] {
        let output = scratch
            .command()
            .arg("--stdin-file")
            .arg(source)
            .arg("--")
            .args(GUEST_ARGUMENTS)
            .output()
            .unwrap();
        assert_refused(&output, 125, "guest standard input file");
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            diagnostic.contains(source.to_str().unwrap()),
            "{diagnostic}"
        );
        if let Some(reason) = reason {
            assert!(diagnostic.contains(reason), "{diagnostic}");
        }
    }
}

#[test]
fn missing_or_duplicate_stdin_file_option_is_a_usage_error() {
    let scratch = Scratch::new();
    let valid = scratch.guest_input();
    for arguments in [
        vec![Path::new("--stdin-file")],
        vec![
            Path::new("--stdin-file"),
            &valid,
            Path::new("--stdin-file"),
            &valid,
        ],
    ] {
        let output = scratch.command().args(arguments).output().unwrap();
        assert_refused(&output, 2, "--stdin-file");
    }
}

#[test]
fn guest_arguments_keep_the_raw_and_quoted_startup_limits() {
    let scratch = Scratch::new();
    let raw = scratch
        .command()
        .arg("--")
        .arg("a".repeat(32_767))
        .output()
        .unwrap();
    assert_refused(&raw, 2, "guest program arguments exceed 32767 bytes");

    let quoted = scratch
        .command()
        .arg("--")
        .arg("\"".repeat(16_384))
        .output()
        .unwrap();
    assert_refused(&quoted, 125, "quoted command line exceeds");
}
