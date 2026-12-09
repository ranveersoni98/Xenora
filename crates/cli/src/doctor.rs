// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[path = "doctor_devices.rs"]
mod devices;
#[path = "microsoft_game_config.rs"]
mod microsoft_game_config;

const USAGE: &str = "usage: xenora doctor [--pe PATH [--microsoft-game-config PATH]] [--content PATH] [--save-dir PATH]";

#[derive(Default)]
struct Inputs {
    pe: Option<PathBuf>,
    microsoft_game_config: Option<PathBuf>,
    content: Option<PathBuf>,
    save_dir: Option<PathBuf>,
}

pub(super) fn command(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let mut inputs = Inputs::default();
    while let Some(flag) = args.next() {
        let path = match flag.to_str() {
            Some("--pe") => &mut inputs.pe,
            Some("--microsoft-game-config") => &mut inputs.microsoft_game_config,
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
    if inputs.microsoft_game_config.is_some() && inputs.pe.is_none() {
        return usage_error();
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
    let devices = devices::query();
    if let Some(count) = devices.audio_count {
        println!("CoreAudio devices: {count}");
    } else {
        println!("CoreAudio devices: unavailable");
    }
    let default_output = match devices.default_output {
        Some(true) => "present",
        Some(false) => "none",
        None => "unavailable",
    };
    println!("CoreAudio default output: {default_output}");
    if let Some(count) = devices.controller_count {
        println!("GameController connected controllers: {count}");
    } else {
        println!("GameController connected controllers: unavailable");
    }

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
    let manifest_ok = match inputs.microsoft_game_config.as_deref() {
        Some(_) if !pe_ok => {
            println!("MicrosoftGame.config: requires readable AMD64 PE32+ input");
            false
        }
        Some(path) => check_manifest(path, inputs.pe.as_deref().expect("manifest requires PE")),
        None => {
            println!("MicrosoftGame.config: skipped (unconfigured)");
            true
        }
    };
    if pe_ok && content_ok && save_ok && manifest_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn check_manifest(path: &Path, pe: &Path) -> bool {
    let result = (|| {
        let basename = pe
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("selected PE basename must be UTF-8")?;
        let bytes = read_manifest(path)?;
        let microsoft_game_config::Manifest {
            executable: _selected_executable,
            target,
        } = microsoft_game_config::validate(&bytes, basename)?;
        Ok::<_, &'static str>(target)
    })();
    match result {
        Ok(target) => {
            println!(
                "MicrosoftGame.config: selected executable declaration matched (declared target: {})",
                target.as_deref().unwrap_or("unspecified")
            );
            true
        }
        Err(reason) => {
            println!("MicrosoftGame.config: {reason}");
            false
        }
    }
}

#[cfg(target_os = "macos")]
fn read_manifest(path: &Path) -> Result<Vec<u8>, &'static str> {
    use std::{fs, io::Read, os::unix::fs::OpenOptionsExt};

    const NO_FOLLOW: i32 = 0x0100; // Darwin O_NOFOLLOW
    const NONBLOCK: i32 = 0x0004; // Darwin O_NONBLOCK
    const REGULAR: &str = "expected a readable regular manifest file (no symlink)";
    const LIMIT: &str = "manifest exceeds the 256 KiB limit";

    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(REGULAR);
    }
    // A replacement symlink or FIFO cannot redirect or block this open.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(NO_FOLLOW | NONBLOCK)
        .open(path)
        .map_err(|_| REGULAR)?;
    let metadata = file.metadata().map_err(|_| REGULAR)?;
    if !metadata.is_file() {
        return Err(REGULAR);
    }
    let limit = microsoft_game_config::MAX_BYTES;
    if metadata.len() > limit as u64 {
        return Err(LIMIT);
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| REGULAR)?;
    if bytes.len() > limit {
        return Err(LIMIT);
    }
    Ok(bytes)
}

#[cfg(not(target_os = "macos"))]
fn read_manifest(_path: &Path) -> Result<Vec<u8>, &'static str> {
    Err("manifest preflight requires native macOS file admission")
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
