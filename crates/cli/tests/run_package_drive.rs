// SPDX-License-Identifier: GPL-3.0-or-later

//! `xenora run --package-mount` and `--overlay-dir` end to end: the options
//! reach the supervised worker, changes land only in the overlay, and the
//! worker writes them out when the guest exits and at its wall deadline. The
//! guest is `fixtures/pe/guest-package-overlay-vfs/entry.c`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

const RUNNER: &str = env!("CARGO_BIN_EXE_xenora");

/// A temporary directory removed when the test ends.
struct Tree(PathBuf);

impl Tree {
    fn empty(name: &str) -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "run-package-drive-{name}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn with_package(name: &str) -> Self {
        let tree = Self::empty(name);
        fs::create_dir_all(tree.path("package/assets")).unwrap();
        fs::write(tree.path("package/config.ini"), b"mode=package\n").unwrap();
        tree
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn assert_package_unchanged(&self) {
        let mut names: Vec<_> = fs::read_dir(self.path("package"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["assets", "config.ini"]);
        assert_eq!(
            fs::read(self.path("package/config.ini")).unwrap(),
            b"mode=package\n"
        );
        assert_eq!(
            fs::read_dir(self.path("package/assets")).unwrap().count(),
            0
        );
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The guest program, built once and left in Cargo's temporary directory.
fn guest() -> &'static Path {
    static GUEST: OnceLock<PathBuf> = OnceLock::new();
    GUEST.get_or_init(|| {
        let output = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run-package-drive-guest");
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/guest-package-overlay-vfs/build.sh");
        let build = Command::new("sh")
            .arg(script)
            .arg(&output)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}{}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        output.join("guest-package-overlay-vfs.exe")
    })
}

fn run(scenario: &str, options: &[(&str, &Path)], extra: &[&str]) -> Output {
    let mut command = Command::new(RUNNER);
    command
        .args(["run", "--experimental", "--pe"])
        .arg(guest())
        .arg("--env")
        .arg(format!("XENORA_SCENARIO={scenario}"));
    for (flag, directory) in options {
        command.arg(flag).arg(directory);
    }
    command.args(extra).output().unwrap()
}

fn assert_exit(output: &Output, code: i32, diagnostic: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(code), "{stderr}");
    assert!(
        stderr.contains(diagnostic),
        "{diagnostic:?} not in {stderr}"
    );
}

#[test]
fn the_options_mount_a_read_only_package_and_an_overlay_for_changes() {
    let tree = Tree::with_package("mount");
    let package = tree.path("package");
    let overlay = tree.path("overlay");

    let read_only = run("deny", &[("--package-mount", &package)], &["--trace"]);
    assert_exit(&read_only, 0, "trace package-drive=P: overlay=no");

    let changed = run(
        "leave-open",
        &[("--package-mount", &package), ("--overlay-dir", &overlay)],
        &["--trace"],
    );
    assert_exit(&changed, 0, "trace package-drive=P: overlay=yes");
    assert_eq!(
        fs::read(overlay.join("P/left-open.txt")).unwrap(),
        b"left open"
    );
    tree.assert_package_unchanged();
}

#[test]
fn a_run_stopped_at_its_deadline_still_writes_the_overlay() {
    let tree = Tree::with_package("deadline");
    let overlay = tree.path("overlay");
    let stopped = run(
        "interrupted",
        &[
            ("--package-mount", &tree.path("package")),
            ("--overlay-dir", &overlay),
        ],
        &["--wall-seconds", "2"],
    );
    assert_exit(&stopped, 124, "exceeded the 2 second wall deadline");
    assert_eq!(
        fs::read(overlay.join("P/left-open.txt")).unwrap(),
        b"left open"
    );
    tree.assert_package_unchanged();
}

#[test]
fn refused_directories_and_option_mistakes_never_start_the_guest() {
    let tree = Tree::with_package("refused");
    let package = tree.path("package");
    let overlay = tree.path("overlay");
    let link = tree.path("package-link");
    std::os::unix::fs::symlink(&package, &link).unwrap();

    let alone = run("leave-open", &[("--overlay-dir", &overlay)], &[]);
    assert_exit(&alone, 2, "--overlay-dir needs --package-mount");
    let repeated = run(
        "leave-open",
        &[("--package-mount", &package), ("--package-mount", &package)],
        &[],
    );
    assert_exit(&repeated, 2, "--package-mount may be given once");

    let linked = run(
        "leave-open",
        &[("--package-mount", &link), ("--overlay-dir", &overlay)],
        &[],
    );
    assert_exit(&linked, 125, "package drive refused");
    let inside = run(
        "leave-open",
        &[
            ("--package-mount", &package),
            ("--overlay-dir", &package.join("changes")),
        ],
        &[],
    );
    assert_exit(&inside, 125, "package drive refused");
    assert!(!overlay.exists());
    tree.assert_package_unchanged();
}
