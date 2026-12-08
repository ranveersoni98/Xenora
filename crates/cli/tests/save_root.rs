// SPDX-License-Identifier: GPL-3.0-or-later

//! Exercise offline save persistence across two ordinary CLI workers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "xenora-cli-saves-{}-{}",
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

fn fixture(name: &str) -> PathBuf {
    static OUTPUT: OnceLock<PathBuf> = OnceLock::new();
    OUTPUT
        .get_or_init(|| {
            let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("cli-save-fixtures-{}", std::process::id()));
            let script = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/compat_fixtures/build-xgamesave-guest.sh");
            let build = Command::new("sh")
                .arg(script)
                .arg(&path)
                .arg("--ordinary")
                .output()
                .unwrap();
            assert_status(&build, 0);
            path
        })
        .join(name)
}

fn run(name: &str, cwd: &Path, root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xenora"))
        .current_dir(cwd)
        .env("XENORA_SAVE_ROOT", root)
        .args(["run", "--experimental", "--pe"])
        .arg(fixture(name))
        .args([
            "--gdk-runtime",
            "synthetic",
            "--env",
            "XENORA_SAVE_ROOT=guest-override",
        ])
        .output()
        .unwrap()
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

#[test]
fn offline_saves_persist_across_ordinary_cli_workers() {
    let scratch = Scratch::new();
    let root = scratch.0.join("saves");
    assert_status(&run("xgamesave-write.exe", &scratch.0, &root), 0);
    assert!(root.join("sessions").is_dir());
    assert_status(&run("xgamesave-read.exe", &scratch.0, &root), 0);
    assert!(!scratch.0.join("guest-override").exists());
}

#[test]
fn invalid_host_save_root_refuses_the_provider() {
    let scratch = Scratch::new();
    for invalid in ["", "relative-saves"] {
        // Exit 21 is the fixture's provider initialization failure.
        assert_status(
            &run("xgamesave-write.exe", &scratch.0, Path::new(invalid)),
            21,
        );
    }
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 0);
}
