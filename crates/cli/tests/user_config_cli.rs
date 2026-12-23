// SPDX-License-Identifier: GPL-3.0-or-later

//! Exercise the host user-data wiring: game identity, per-game configuration
//! and the environment precedence of `xenora run`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "xenora-userdata-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("root")).unwrap();
        Self(path)
    }

    fn root(&self) -> PathBuf {
        self.0.join("root")
    }

    fn global(&self) -> PathBuf {
        self.0.join("global.json")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/trusted-runner.exe")
}

fn command(scratch: &Scratch) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command
        .env("XENORA_USERDATA_ROOT", scratch.root())
        .env("XENORA_GLOBAL_CONFIG", scratch.global());
    for name in [
        "XENORA_GAME_NAME",
        "XENORA_GAME_DIR",
        "XENORA_NO_CONFIG",
        "XENORA_CONTROLLER",
        "XENORA_METALFX",
        "XENORA_AUDIO_OUTPUT",
        "XENORA_AUDIO_INTERPOLATION",
        "XENORA_KEYS",
        "XENORA_KEYS_FILE",
        "XENORA_KEYMAP",
        "XENORA_SAVE_ROOT",
        "XENORA_PROFILE_ROOT",
    ] {
        command.env_remove(name);
    }
    command
}

fn run(scratch: &Scratch, args: &[&str]) -> Output {
    command(scratch).args(args).output().unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_status(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{}", text(output));
}

fn game_directory(root: &Path) -> PathBuf {
    let mut directories: Vec<_> = fs::read_dir(root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    directories.sort();
    assert_eq!(directories.len(), 1, "{directories:?}");
    directories.pop().unwrap()
}

#[test]
fn game_where_and_list_report_the_resolved_directory() {
    let scratch = Scratch::new();
    let executable = fixture();
    let where_output = run(
        &scratch,
        &["game", "where", "--exe", executable.to_str().unwrap()],
    );
    assert_status(&where_output, 0);
    let where_text = String::from_utf8(where_output.stdout).unwrap();
    assert!(where_text.contains("Directory: "), "{where_text}");
    let directory = game_directory(&scratch.root());
    assert!(
        where_text.contains(directory.to_str().unwrap()),
        "{where_text}"
    );

    let list_output = run(&scratch, &["game", "list"]);
    assert_status(&list_output, 0);
    let list_text = String::from_utf8(list_output.stdout).unwrap();
    assert!(
        list_text.contains(directory.file_name().unwrap().to_str().unwrap()),
        "{list_text}"
    );
}

#[test]
fn config_set_get_and_list_round_trip() {
    let scratch = Scratch::new();
    let executable = fixture();
    let exe = executable.to_str().unwrap();

    assert_status(
        &run(
            &scratch,
            &["config", "set", "graphics.frame_cap", "60", "--exe", exe],
        ),
        0,
    );
    let get = run(
        &scratch,
        &["config", "get", "graphics.frame_cap", "--exe", exe],
    );
    assert_status(&get, 0);
    assert_eq!(get.stdout, b"60\n");

    assert_status(
        &run(
            &scratch,
            &["config", "set", "audio.output", "offline", "--exe", exe],
        ),
        0,
    );
    let get = run(&scratch, &["config", "get", "audio.output", "--exe", exe]);
    assert_status(&get, 0);
    assert_eq!(get.stdout, b"\"offline\"\n");

    let list = run(&scratch, &["config", "list", "--exe", exe]);
    assert_status(&list, 0);
    let list_text = String::from_utf8(list.stdout).unwrap();
    assert!(list_text.contains("graphics.frame_cap = 60"), "{list_text}");
    assert!(
        list_text.contains("audio.output = \"offline\""),
        "{list_text}"
    );
}

#[test]
fn environment_wins_over_per_game_configuration() {
    let scratch = Scratch::new();
    let executable = fixture();
    let exe = executable.to_str().unwrap();
    for (key, value) in [
        ("graphics.backend", "metal"),
        ("graphics.present_window", "true"),
        ("input.controller", "gamepad"),
    ] {
        assert_status(
            &run(&scratch, &["config", "set", key, value, "--exe", exe]),
            0,
        );
    }

    // The file supplies XENORA_CONTROLLER=gamepad, so the run asks for the
    // controller without a present window and is refused before execution.
    let from_config = run(
        &scratch,
        &["run", "--experimental", "--pe", exe, "--max-steps", "1"],
    );
    assert_status(&from_config, 2);
    let config_text = String::from_utf8(from_config.stderr).unwrap();
    let config_first = config_text.lines().next().unwrap_or_default();
    assert!(
        config_first.contains("--controller") && config_first.contains("present-window"),
        "{config_text}"
    );

    // A set environment variable keeps its value: the controller stays off,
    // so the same run reaches the worker instead of the option check.
    let with_env = command(&scratch)
        .env("XENORA_CONTROLLER", "off")
        .args([
            "run",
            "--experimental",
            "--pe",
            exe,
            "--max-steps",
            "1",
            "--package",
            "/nonexistent/xenora-extra.dll",
        ])
        .output()
        .unwrap();
    assert_ne!(with_env.status.code(), Some(2), "{}", text(&with_env));
    let env_text = String::from_utf8(with_env.stderr).unwrap();
    let env_first = env_text.lines().next().unwrap_or_default();
    assert!(!env_first.contains("--controller"), "{env_text}");
}

#[test]
fn corrupt_game_record_reports_an_actionable_error() {
    let scratch = Scratch::new();
    let executable = fixture();
    let exe = executable.to_str().unwrap();
    assert_status(&run(&scratch, &["game", "where", "--exe", exe]), 0);
    let directory = game_directory(&scratch.root());
    fs::write(directory.join("game.json"), b"{ this is not json").unwrap();

    let output = run(&scratch, &["game", "where", "--exe", exe]);
    assert_status(&output, 1);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("cannot resolve"), "{stderr}");
    assert!(stderr.contains("Repair or remove it"), "{stderr}");
    assert!(
        stderr.contains(directory.join("game.json").to_str().unwrap()),
        "{stderr}"
    );
}
