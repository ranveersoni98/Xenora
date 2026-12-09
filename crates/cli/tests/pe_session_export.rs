// SPDX-License-Identifier: GPL-3.0-or-later

//! The authored guest's binary journal is published only on clean completion.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const EXECUTABLE: &str = env!("CARGO_BIN_EXE_xenora-pe-session");
const JOURNAL: &str = r"C:\authored-session.bin";
const INPUTS: &[u8] = b"10\n2309737967\n10\n";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "authored-session-export-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }

    fn assert_no_staging(&self) {
        assert!(
            fs::read_dir(&self.0).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".xenora-export-")),
            "an export stage remained in {}",
            self.0.display()
        );
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixtures() -> &'static Path {
    static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("authored-export-fixtures-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/authored-session/build-authored-session.sh");
        let output = Command::new("sh")
            .arg(script)
            .arg(&directory)
            .output()
            .expect("build the original authored PE session fixtures");
        assert_status(&output, 0);
        directory
    })
}

fn command(image: &str, source: &str, destination: &Path) -> Command {
    let mut command = Command::new(EXECUTABLE);
    command
        .args(["--experimental", "--graphics-backend", "reference"])
        .args(["--deterministic-clock", "--phase-seconds", "5", "--pe"])
        .arg(fixtures().join(format!("{image}.exe")))
        .args(["--export-guest-file", source])
        .arg(destination);
    command
}

fn run(scratch: &Scratch, image: &str, inputs: &[u8], source: &str, destination: &Path) -> Output {
    let input_file = scratch.0.join("input.txt");
    fs::write(&input_file, inputs).unwrap();
    let stdin = File::open(input_file).unwrap();
    command(image, source, destination)
        .stdin(Stdio::from(stdin))
        .output()
        .expect("run xenora-pe-session through the supervisor")
}

fn assert_status(output: &Output, status: i32) {
    assert_eq!(
        output.status.code(),
        Some(status),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn authored_session_exports_the_exact_little_endian_journal_after_clean_stop() {
    let scratch = Scratch::new();
    let destination = scratch.0.join("exported journal.bin");
    let output = run(&scratch, "authored-session", INPUTS, JOURNAL, &destination);
    assert_status(&output, 0);
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), 5, "{stdout}");
    assert_eq!(lines[0], "ready");
    for (line, prefix) in lines[1..4].iter().zip([
        "frame 1 width=4 height=3 ",
        "frame 2 width=4 height=3 ",
        "frame 3 width=4 height=3 ",
    ]) {
        assert!(line.starts_with(prefix), "{line}");
    }
    assert_eq!(lines[4], "done frames=3");
    assert_eq!(
        fs::read(destination).unwrap(),
        [
            1, 0, 0, 0, 10, 0, 0, 0, // sequence 1, input 10
            2, 0, 0, 0, 0xef, 0xcd, 0xab, 0x89, // sequence 2, input 0x89abcdef
            3, 0, 0, 0, 10, 0, 0, 0, // sequence 3, input 10
        ]
    );
    scratch.assert_no_staging();
}

#[test]
fn stop_only_exports_an_existing_empty_journal() {
    let scratch = Scratch::new();
    let destination = scratch.0.join("empty.bin");
    let output = run(&scratch, "authored-session", b"", JOURNAL, &destination);
    assert_status(&output, 0);
    assert_eq!(output.stdout, b"ready\ndone frames=0\n");
    assert!(fs::read(destination).unwrap().is_empty());
    scratch.assert_no_staging();
}

#[test]
fn missing_guest_file_and_failed_guest_never_publish_the_export() {
    for (image, source, diagnostic) in [
        ("authored-session", r"C:\missing.bin", "does not exist"),
        ("authored-session-leak", JOURNAL, "open runtime handles"),
    ] {
        let scratch = Scratch::new();
        let destination = scratch.0.join("no export.bin");
        let output = run(&scratch, image, b"10\n", source, &destination);
        assert_status(&output, 125);
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(stdout.lines().any(|line| line.starts_with("frame 1 ")));
        assert!(!stdout.lines().any(|line| line.starts_with("done ")));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!destination.exists());
        scratch.assert_no_staging();
    }
}

#[test]
fn an_existing_destination_is_unchanged_and_no_guest_is_started() {
    let scratch = Scratch::new();
    let destination = scratch.0.join("occupied.bin");
    fs::write(&destination, b"old bytes").unwrap();
    let output = run(&scratch, "authored-session", INPUTS, JOURNAL, &destination);
    assert_status(&output, 125);
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already exists"), "{stderr}");
    assert_eq!(fs::read(destination).unwrap(), b"old bytes");
    scratch.assert_no_staging();
}

#[test]
fn a_destination_created_after_ready_is_never_replaced() {
    const WAIT: Duration = Duration::from_secs(10);
    let scratch = Scratch::new();
    let destination = scratch.0.join("late destination.bin");
    let mut child = command("authored-session", JOURNAL, &destination)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start a live authored session");
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let (send, records) = mpsc::channel();
    thread::spawn(move || {
        let mut ready = String::new();
        let first = output.read_line(&mut ready).map(|_| ready);
        if send.send(first).is_ok() {
            let mut rest = String::new();
            let terminal = output.read_to_string(&mut rest).map(|_| rest);
            let _ = send.send(terminal);
        }
    });

    let terminal = (|| -> Result<String, Box<dyn std::error::Error>> {
        if records.recv_timeout(WAIT)?? != "ready\n" {
            return Err("the live session did not reach its input boundary".into());
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)?
            .write_all(b"later bytes")?;
        drop(child.stdin.take());

        let deadline = Instant::now() + WAIT;
        while child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                return Err("the live session did not exit after Stop".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(records.recv_timeout(WAIT)??)
    })();
    if terminal.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let terminal = terminal.expect("collect the bounded live session");
    let output = child
        .wait_with_output()
        .expect("collect the session diagnostics");
    assert_status(&output, 125);
    assert!(terminal.is_empty(), "{terminal}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot publish guest file"), "{stderr}");
    assert_eq!(fs::read(destination).unwrap(), b"later bytes");
    scratch.assert_no_staging();
}

#[test]
fn explicit_stop_finishes_while_host_stdin_remains_open() {
    const WAIT: Duration = Duration::from_secs(10);
    for (image, stop, exit_code) in [
        ("authored-session", &b"stop\n"[..], 0),
        ("authored-session", &b"stop\r\n"[..], 0),
        ("authored-session-leak", &b"stop\n"[..], 125),
    ] {
        let scratch = Scratch::new();
        let destination = scratch.0.join("explicit-stop.bin");
        let mut child = command(image, JOURNAL, &destination)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start a live authored session");
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                if send.send(line).is_err() {
                    break;
                }
            }
        });

        let result = (|| -> Result<Vec<String>, Box<dyn std::error::Error>> {
            if lines.recv_timeout(WAIT)?? != "ready" {
                return Err("the live session did not reach its input boundary".into());
            }
            let input = child.stdin.as_mut().unwrap();
            input.write_all(b"10\n")?;
            input.flush()?;
            let frame = lines.recv_timeout(WAIT)??;
            if !frame.starts_with("frame 1 width=4 height=3 ") {
                return Err(format!("unexpected frame line: {frame}").into());
            }
            input.write_all(stop)?;
            input.flush()?;

            // Keep the host's pipe open until the supervisor has reaped the worker and exited.
            let deadline = Instant::now() + WAIT;
            while child.try_wait()?.is_none() {
                if Instant::now() >= deadline {
                    return Err("the session did not exit after explicit Stop".into());
                }
                thread::sleep(Duration::from_millis(10));
            }
            let mut terminal = Vec::new();
            loop {
                match lines.recv_timeout(WAIT) {
                    Ok(line) => terminal.push(line?),
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(terminal),
                    Err(error) => return Err(error.into()),
                }
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let output = child
            .wait_with_output()
            .expect("collect session diagnostics");
        let terminal = result.unwrap_or_else(|error| {
            panic!(
                "{image}: {error}\nstderr: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert_status(&output, exit_code);
        if exit_code == 0 {
            assert_eq!(terminal, ["done frames=1"]);
            assert_eq!(fs::read(destination).unwrap(), [1, 0, 0, 0, 10, 0, 0, 0]);
        } else {
            assert!(terminal.is_empty(), "{terminal:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("open runtime handles"), "{stderr}");
            assert!(!destination.exists());
        }
        scratch.assert_no_staging();
    }
}
