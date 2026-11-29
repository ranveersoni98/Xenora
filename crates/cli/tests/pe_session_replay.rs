// SPDX-License-Identifier: GPL-3.0-or-later

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

const JOURNAL: &str = r"C:\authored-session.bin";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "xenora-authored-replay-{}-{}",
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

fn fixtures() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("authored-replay-fixtures-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/authored-session/build-authored-session.sh");
        let output = Command::new("sh").arg(script).arg(&dir).output().unwrap();
        assert_status(&output, 0);
        dir
    })
}

fn command(image: &str, replay: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora-pe-session"));
    command
        .args([
            "--experimental",
            "--graphics-backend",
            "reference",
            "--phase-seconds",
            "5",
            "--pixels",
            "--pe",
        ])
        .arg(fixtures().join(format!("{image}.exe")))
        .arg("--replay")
        .arg(replay)
        .stdin(Stdio::null());
    command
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

fn assert_frames(output: &Output, frames: &[(u8, u32, u8)]) {
    assert_status(output, 0);
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let mut expected = vec!["ready".to_owned()];
    for &(sequence, input, blue) in frames {
        let mut rgba = Vec::new();
        let red_column = if input.is_multiple_of(2) { 0 } else { 3 };
        for _ in 0..3 {
            for column in 0..4 {
                let pixel = if column == red_column {
                    [255, 0, 0, 255]
                } else {
                    [input as u8, sequence, blue, 255]
                };
                rgba.extend_from_slice(&pixel);
            }
        }
        let hash = Sha256::digest(&rgba);
        let mut line = format!("frame {sequence} width=4 height=3 sha256={hash:x} rgba=");
        for byte in rgba {
            write!(&mut line, "{byte:02x}").unwrap();
        }
        expected.push(line);
    }
    expected.push(format!("done frames={}", frames.len()));
    assert_eq!(stdout.lines().collect::<Vec<_>>(), expected, "{stdout}");
}

#[test]
fn replay_repeats_exact_packaged_frames_and_journal() {
    let scratch = Scratch::new();
    let replay = scratch.0.join("input plan.txt");
    fs::write(&replay, b"10\r\n21\n10\n").unwrap();
    let unrelated_stdin = scratch.0.join("unrelated stdin.txt");
    fs::write(&unrelated_stdin, b"not an input\n").unwrap();

    for launch in 1..=2 {
        let destination = scratch.0.join(format!("journal-{launch}.bin"));
        let output = command("authored-session-package", &replay)
            .arg("--package")
            .arg(fixtures().join("xenora-authored-companion.dll"))
            .args(["--export-guest-file", JOURNAL])
            .arg(&destination)
            .stdin(fs::File::open(&unrelated_stdin).unwrap())
            .output()
            .unwrap();
        // The companion attaches with blue 0x40 and adds each input.
        assert_frames(&output, &[(1, 10, 0x4a), (2, 21, 0x5f), (3, 10, 0x69)]);
        assert_eq!(
            fs::read(&destination).unwrap(),
            [
                1, 0, 0, 0, 10, 0, 0, 0, 2, 0, 0, 0, 21, 0, 0, 0, 3, 0, 0, 0, 10, 0, 0, 0
            ]
        );
    }
}

#[test]
fn replay_enables_deterministic_clock_and_accepts_an_empty_plan() {
    let scratch = Scratch::new();
    let replay = scratch.0.join("clock.txt");
    fs::write(&replay, b"10\n10\n10\n").unwrap();
    let output = command("authored-session-deterministic-clock", &replay)
        .output()
        .unwrap();
    // Every input advances 16 ms. The guest also sleeps 5 ms between frames.
    assert_frames(&output, &[(1, 10, 16), (2, 10, 37), (3, 10, 58)]);

    fs::write(&replay, []).unwrap();
    let output = command("authored-session", &replay).output().unwrap();
    assert_frames(&output, &[]);
}

#[test]
fn replay_accepts_the_exact_byte_and_record_ceiling() {
    let scratch = Scratch::new();
    let replay = scratch.0.join("maximum plan.txt");
    fs::write(&replay, b"4294967295\r\n".repeat(64)).unwrap();
    let output = command("authored-session", &replay).output().unwrap();
    let frames = (1..=64)
        .map(|sequence| (sequence, u32::MAX, 0x3c))
        .collect::<Vec<_>>();
    assert_frames(&output, &frames);
}

#[test]
fn replay_rejects_invalid_records_before_any_output_or_export() {
    let scratch = Scratch::new();
    let replay = scratch.0.join("bad plan.txt");
    let destination = scratch.0.join("must remain absent.bin");
    for (inputs, line) in [
        (b"10\n21\n4294967296\n".to_vec(), Some(3)),
        (b"10\n21".to_vec(), Some(2)),
        (b"10\n\n".to_vec(), Some(2)),
        (b"1\n".repeat(65), Some(65)),
        (vec![b'1'; 64 * 12 + 1], None),
    ] {
        fs::write(&replay, inputs).unwrap();
        let output = command("authored-session", &replay)
            .args(["--export-guest-file", JOURNAL])
            .arg(&destination)
            .output()
            .unwrap();
        assert_status(&output, 125);
        assert!(output.stdout.is_empty());
        let diagnostics = String::from_utf8(output.stderr).unwrap();
        assert!(
            diagnostics.contains(replay.to_str().unwrap()),
            "{diagnostics}"
        );
        if let Some(line) = line {
            assert!(
                diagnostics.contains(&format!("line {line}")),
                "{diagnostics}"
            );
        }
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1);
    }

    let output = command("authored-session", &scratch.0).output().unwrap();
    assert_status(&output, 125);
    assert!(output.stdout.is_empty());
    let diagnostics = String::from_utf8(output.stderr).unwrap();
    assert!(
        diagnostics.contains("expected a regular file"),
        "{diagnostics}"
    );
}
