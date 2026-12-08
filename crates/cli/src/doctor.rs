// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage: xenora doctor [--pe PATH] [--content PATH] [--save-dir PATH]";

#[derive(Default)]
struct Inputs {
    pe: Option<PathBuf>,
    content: Option<PathBuf>,
    save_dir: Option<PathBuf>,
}

pub(super) fn command(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let mut inputs = Inputs::default();
    while let Some(flag) = args.next() {
        let path = match flag.to_str() {
            Some("--pe") => &mut inputs.pe,
            Some("--content") => &mut inputs.content,
            Some("--save-dir") => &mut inputs.save_dir,
            _ => return usage_error(),
        };
        let Some(value) = args.next() else {
            return usage_error();
        };
        if path.is_some() || value.is_empty() || value.as_encoded_bytes().starts_with(b"--") {
            return usage_error();
        }
        *path = Some(PathBuf::from(value));
    }

    println!("Build architecture: {}", std::env::consts::ARCH);
    #[cfg(target_os = "macos")]
    println!(
        "macOS release: {}",
        macos_release().as_deref().unwrap_or("unavailable")
    );
    #[cfg(not(target_os = "macos"))]
    println!("macOS release: unavailable for this build target");
    let metal = if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        "included in build"
    } else {
        "unavailable for this build target"
    };
    println!("Native Metal backend: {metal}");

    let pe_ok = check_requested(
        "PE headers",
        inputs.pe.as_deref(),
        |path| xenora_loader::triage_file(path).is_ok_and(|report| report.is_amd64),
        "valid AMD64 PE32+",
        "expected a readable AMD64 PE32+ file",
    );
    let content_ok = check_requested(
        "Content directory",
        inputs.content.as_deref(),
        readable_directory,
        "readable",
        "expected a readable directory",
    );
    let save_ok = check_requested(
        "Save directory",
        inputs.save_dir.as_deref(),
        readable_directory,
        "readable (write access unchecked)",
        "expected a readable directory",
    );
    if pe_ok && content_ok && save_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn usage_error() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

fn check_requested(
    label: &str,
    path: Option<&Path>,
    check: impl FnOnce(&Path) -> bool,
    success: &str,
    failure: &str,
) -> bool {
    let Some(path) = path else {
        println!("{label}: skipped (unconfigured)");
        return true;
    };
    let passed = check(path);
    let status = if passed { success } else { failure };
    println!("{label}: {status}");
    passed
}

fn readable_directory(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok()
}

#[cfg(target_os = "macos")]
fn macos_release() -> Option<String> {
    let output = std::process::Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .output()
        .ok()?;
    let release = std::str::from_utf8(&output.stdout).ok()?.trim();
    // Only print the dotted numeric release, even if the command fails or
    // returns unexpected output.
    (output.status.success()
        && !release.is_empty()
        && release.len() <= 32
        && release
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())))
    .then(|| release.to_owned())
}
