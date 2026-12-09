// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

const EXECUTABLE: &str = env!("CARGO_BIN_EXE_xenora-pe-session");
const JOURNAL: &str = r"C:\authored-session.bin";
const PLAN: &[u8] = b"10\n21\n10\n";
const JOURNAL_BYTES: [u8; 24] = [
    1, 0, 0, 0, 10, 0, 0, 0, 2, 0, 0, 0, 21, 0, 0, 0, 3, 0, 0, 0, 10, 0, 0, 0,
];

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "pe-session-recording-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn stdin(&self, bytes: &[u8]) -> File {
        let path = self.0.join("stdin.txt");
        fs::write(&path, bytes).unwrap();
        File::open(path).unwrap()
    }

    fn assert_no_staging(&self) {
        assert!(fs::read_dir(&self.0).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".xenora-export-")
        }));
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command(image: &str) -> Command {
    static FIXTURES: OnceLock<Scratch> = OnceLock::new();
    let fixtures = FIXTURES.get_or_init(|| {
        let scratch = Scratch::new();
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/authored-session/build-authored-session.sh");
        assert_status(
            &Command::new("sh")
                .arg(script)
                .arg(&scratch.0)
                .output()
                .unwrap(),
            0,
        );
        scratch
    });
    let mut command = Command::new(EXECUTABLE);
    command
        .args(["--experimental", "--graphics-backend", "reference", "--pe"])
        .arg(fixtures.0.join(format!("{image}.exe")));
    command
}

fn assert_status(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn recording_replays_the_same_verified_frames_and_guest_journal() {
    let scratch = Scratch::new();
    let plan = scratch.0.join("accepted inputs.txt");
    let journal = scratch.0.join("recorded.bin");
    let replayed_journal = scratch.0.join("replayed.bin");
    let recorded = command("authored-session")
        .args(["--pixels", "--record-replay"])
        .arg(&plan)
        .args(["--export-guest-file", JOURNAL])
        .arg(&journal)
        .stdin(Stdio::from(scratch.stdin(b"10\n21\n10\nstop\n99\n")))
        .output()
        .unwrap();
    assert_status(&recorded, 0);
    assert!(recorded.stdout.ends_with(b"done frames=3\n"));
    assert_eq!(fs::read(&plan).unwrap(), PLAN);
    assert_eq!(fs::read(&journal).unwrap(), JOURNAL_BYTES);

    let replayed = command("authored-session")
        .args(["--pixels", "--replay"])
        .arg(plan)
        .args(["--export-guest-file", JOURNAL])
        .arg(&replayed_journal)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_status(&replayed, 0);
    assert_eq!(replayed.stdout, recorded.stdout);
    assert_eq!(fs::read(replayed_journal).unwrap(), JOURNAL_BYTES);
    scratch.assert_no_staging();
}

#[test]
fn clean_stop_before_any_input_publishes_an_empty_replay() {
    let scratch = Scratch::new();
    let plan = scratch.0.join("empty.txt");
    let recorded = command("authored-session")
        .arg("--record-replay")
        .arg(&plan)
        .stdin(Stdio::from(scratch.stdin(b"stop\n")))
        .output()
        .unwrap();
    assert_status(&recorded, 0);
    assert_eq!(recorded.stdout, b"ready\ndone frames=0\n");
    assert_eq!(fs::read(&plan).unwrap(), b"");
    let replayed = command("authored-session")
        .arg("--replay")
        .arg(plan)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_status(&replayed, 0);
    assert_eq!(replayed.stdout, recorded.stdout);
    scratch.assert_no_staging();
}

#[test]
fn unclean_shutdown_does_not_publish_a_recording() {
    let scratch = Scratch::new();
    let plan = scratch.0.join("failed.txt");
    let output = command("authored-session-leak")
        .arg("--record-replay")
        .arg(&plan)
        .stdin(Stdio::from(scratch.stdin(b"10\nstop\n")))
        .output()
        .unwrap();
    assert_status(&output, 125);
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    assert!(stdout.lines().any(|line| line.starts_with("frame 1 ")));
    assert!(!stdout.lines().any(|line| line.starts_with("done ")));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("open runtime handles"), "{stderr}");
    assert!(!plan.exists());
    scratch.assert_no_staging();
}

#[test]
fn later_recording_publication_failure_leaves_the_guest_export_intact() {
    let scratch = Scratch::new();
    let destination = scratch.0.join("shared destination.bin");
    let output = command("authored-session")
        .arg("--record-replay")
        .arg(&destination)
        .args(["--export-guest-file", JOURNAL])
        .arg(&destination)
        .stdin(Stdio::from(scratch.stdin(PLAN)))
        .output()
        .unwrap();
    assert_status(&output, 125);
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    assert!(!stdout.lines().any(|line| line.starts_with("done ")));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot publish replay recording"),
        "{stderr}"
    );
    assert_eq!(fs::read(destination).unwrap(), JOURNAL_BYTES);
    scratch.assert_no_staging();
}

#[test]
fn recording_is_rejected_with_replay_or_a_direct_worker() {
    let scratch = Scratch::new();
    let plan = scratch.0.join("plan.txt");
    for options in [&["--replay", "unused.txt"][..], &["--worker"][..]] {
        let output = command("authored-session")
            .args(options)
            .arg("--record-replay")
            .arg(&plan)
            .output()
            .unwrap();
        assert_status(&output, 2);
        assert!(output.stdout.is_empty());
        assert!(!plan.exists());
    }
}
