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

#[test]
fn guest_dstorage_reuses_positioned_read_buffers_in_queue_order() {
    let scratch = build_fixture("guest-dstorage-reuse");
    fs::write(
        scratch.0.join("ds-reuse.rpf"),
        [
            0x31, 0x00, 0xe7, 0x53, 0x4a, 0x55, 0x00, 0xd1, 0x8e, 0xf3, 0x2d, 0xff,
        ],
    )
    .unwrap();

    let run = fixture_command(&scratch, "dstorage-reuse.exe")
        .env_remove("XENORA_ASSET_SNAPSHOT")
        .env_remove("XENORA_ASSET_SNAPSHOT_EXTRA")
        .env("XENORA_ASSET_STREAM_ROOT", &scratch.0)
        .env("XENORA_DS_FILE_WORKERS", "2")
        .env("XENORA_DS_REQUEST_TRACE", "1")
        .output()
        .unwrap();
    assert_success(&run, "ordinary positioned-read PE invocation");

    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains(
            "[phoenix-cxiii] admitted name=\"ds-reuse.rpf\" bytes=12 total=12 mode=stream"
        ),
        "missing native file admission in stderr:\n{stderr}",
    );
    let expected_fields = [
        "completed=3",
        "failed=1",
        "worker_jobs=4",
        "worker_batch=2",
        "worker_read_bytes=12",
        "worker_input_growths=2",
    ];
    assert!(
        stderr.lines().any(|line| {
            line.contains("[DS-DRAIN]")
                && expected_fields
                    .iter()
                    .all(|expected| line.split_whitespace().any(|field| field == *expected))
        }),
        "missing two-worker positioned-read reuse in stderr:\n{stderr}",
    );
}
