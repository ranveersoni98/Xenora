// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_success(output: &Output, phase: &str) {
    assert!(
        output.status.success(),
        "{phase} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn build_fixture(name: &str) -> Scratch {
    let path =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    fs::create_dir_all(&path).unwrap();
    let scratch = Scratch(path);
    let builder =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/dstorage-events/build.sh");
    let build = Command::new("sh")
        .arg(builder)
        .arg(&scratch.0)
        .output()
        .unwrap();
    assert_success(&build, "authored PE build");

    scratch
}

fn fixture_command(scratch: &Scratch, name: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command
        .current_dir(&scratch.0)
        .env("XENORA_DSTORAGE_FACTORY_X", "1")
        .args(["run", "--experimental", "--pe"])
        .arg(scratch.0.join(name))
        .args(["--gdk-runtime", "synthetic", "--max-steps", "100000"]);
    command
}

#[test]
fn guest_dstorage_event_markers_complete_with_prior_requests() {
    let scratch = build_fixture("guest-dstorage-events");
    let run = fixture_command(&scratch, "dstorage-events.exe")
        .output()
        .unwrap();
    assert_success(&run, "ordinary PE invocation");
}

#[test]
fn guest_dstorage_file_events_follow_a_two_worker_batch() {
    let scratch = build_fixture("guest-dstorage-file-events");
    let run = fixture_command(&scratch, "dstorage-file-events.exe")
        .env("XENORA_DS_FILE_WORKERS", "2")
        .env("XENORA_DS_REQUEST_TRACE", "1")
        .output()
        .unwrap();
    assert_success(&run, "ordinary file-event PE invocation");

    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.lines().any(|line| {
            line.contains("[DS-DRAIN]")
                && ["completed=2", "failed=0", "worker_jobs=2", "worker_batch=2"]
                    .iter()
                    .all(|expected| line.split_whitespace().any(|field| field == *expected))
        }),
        "missing two-worker file drain in stderr:\n{stderr}",
    );
}

#[test]
fn guest_dstorage_queries_report_queue_state_and_exact_layouts() {
    let scratch = build_fixture("guest-dstorage-query");
    let run = fixture_command(&scratch, "dstorage-query.exe")
        .output()
        .unwrap();
    assert_success(&run, "ordinary queue query PE invocation");
}
