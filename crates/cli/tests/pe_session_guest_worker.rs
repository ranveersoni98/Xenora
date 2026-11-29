// SPDX-License-Identifier: GPL-3.0-or-later

//! Keep a guest worker and its journal live across authored PE input boundaries.

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const INPUTS: [u32; 3] = [10, 0x8123_4715, 10];
const MAX_INPUTS: usize = 64;
const REPORT_DEADLINE: Duration = Duration::from_secs(20);

fn guest() -> &'static Path {
    static GUEST: OnceLock<PathBuf> = OnceLock::new();
    GUEST.get_or_init(|| {
        let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("authored-session-worker-{}", std::process::id()));
        let builder = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/authored-session-worker/build.sh");
        let build = Command::new("sh")
            .arg(builder)
            .arg(&output)
            .output()
            .unwrap();
        assert!(build.status.success(), "{build:?}");
        output.join("authored-session-worker.exe")
    })
}

fn expected_frame(sequence: u8, input: u32) -> String {
    let [red, second, third, fourth] = input.to_le_bytes();
    let blue = (0x40 + sequence) ^ second ^ third ^ fourth;
    let clear = [red, sequence, blue, 255];
    let mut row = [clear; 4];
    row[if input & 1 == 0 { 0 } else { 3 }] = [255, 0, 0, 255];
    let rgba = [row; 3];
    let bytes = rgba.as_flattened().as_flattened();
    let digest = Sha256::digest(bytes);
    let mut line = format!("frame {sequence} width=4 height=3 sha256={digest:x} rgba=");
    for byte in bytes {
        write!(line, "{byte:02x}").unwrap();
    }
    line
}

fn expect_report(reports: &Receiver<String>, expected: &str) -> Result<(), String> {
    let report = reports
        .recv_timeout(REPORT_DEADLINE)
        .map_err(|error| format!("waiting for {expected}: {error}"))?;
    if report != expected {
        return Err(format!("expected {expected:?}, got {report:?}"));
    }
    Ok(())
}

fn wait_for_exit(child: &mut Child) -> io::Result<ExitStatus> {
    let deadline = Instant::now() + REPORT_DEADLINE;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "session did not exit after input closed",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn exercise_session(backend: &str, inputs: &[u32], overflow: Option<u32>) {
    let image = guest();
    let digest = format!("{:x}", Sha256::digest(std::fs::read(image).unwrap()));
    let mut session = Command::new(env!("CARGO_BIN_EXE_xenora-pe-session"))
        .args([
            "--experimental",
            "--deterministic-clock",
            "--pixels",
            "--pe",
        ])
        .arg(image)
        .args(["--sha256", &digest, "--graphics-backend", backend])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = session.stdin.take().unwrap();
    let stdout = session.stdout.take().unwrap();
    let mut stderr = session.stderr.take().unwrap();
    let (report_tx, reports) = mpsc::channel();
    let (diagnostics_tx, diagnostics) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if report_tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stderr
            .read_to_end(&mut bytes)
            .map(|_| String::from_utf8_lossy(&bytes).into_owned());
        let _ = diagnostics_tx.send(result);
    });

    let result = (move || {
        expect_report(&reports, "ready")?;
        for (index, &value) in inputs.iter().enumerate() {
            writeln!(&mut input, "{value}").map_err(|error| error.to_string())?;
            expect_report(&reports, &expected_frame((index + 1) as u8, value))?;
        }
        if let Some(value) = overflow {
            writeln!(&mut input, "{value}").map_err(|error| error.to_string())?;
        }
        drop(input);
        if overflow.is_none() {
            expect_report(&reports, &format!("done frames={}", inputs.len()))?;
        }
        match reports.recv_timeout(REPORT_DEADLINE) {
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
            Err(error) => return Err(format!("waiting for session output to close: {error}")),
            Ok(report) => return Err(format!("unexpected terminal report: {report}")),
        }
        Ok::<_, String>(())
    })();

    let status = wait_for_exit(&mut session);
    if status.is_err() {
        let _ = session.kill();
        let _ = session.wait();
    }
    let diagnostics = diagnostics
        .recv_timeout(REPORT_DEADLINE)
        .map_err(|error| error.to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
    let stderr = diagnostics.as_deref().unwrap_or_else(|error| error);
    result.unwrap_or_else(|error| panic!("{backend}: {error}\n{stderr}"));
    reader.join().unwrap();
    let status = status.unwrap_or_else(|error| panic!("{backend}: {error}\n{stderr}"));
    let stderr =
        diagnostics.unwrap_or_else(|error| panic!("{backend}: reading diagnostics: {error}"));
    if overflow.is_some() {
        assert_eq!(status.code(), Some(125), "{backend}: {status}\n{stderr}");
        assert!(
            stderr.contains("session accepts at most 64 inputs"),
            "{backend}: {stderr}"
        );
    } else {
        assert!(status.success(), "{backend}: {status}\n{stderr}");
    }
}

fn capacity_inputs() -> [u32; MAX_INPUTS] {
    std::array::from_fn(|index| 0x8123_4700 | index as u32)
}

#[test]
fn guest_worker_journals_and_supplies_pixels_across_inputs() {
    exercise_session("reference", &INPUTS, None);
    exercise_session("reference", &INPUTS, None);
    exercise_session("reference", &[], None);
}

#[test]
fn guest_worker_completes_at_the_input_limit_and_rejects_an_extra_input() {
    let inputs = capacity_inputs();
    exercise_session("reference", &inputs, None);
    exercise_session("reference", &inputs, Some(u32::MAX));
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn guest_worker_pixels_match_on_native_metal() {
    exercise_session("metal", &INPUTS, None);
    exercise_session("metal", &capacity_inputs(), None);
}
