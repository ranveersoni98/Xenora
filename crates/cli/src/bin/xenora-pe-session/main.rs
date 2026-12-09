// SPDX-License-Identifier: GPL-3.0-or-later

mod host_output;
mod input;
mod present;
mod recording;
mod startup_files;
mod supervisor;
mod wire;
mod worker;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use startup_files::StartupFiles;
use xenora::guest_file_export::{GuestExport, export_guest_path};
use xenora::hosted_graphics::Backend;
use xenora::startup_environment::EnvironmentOptions;
use xenora_loader::module_graph::MAX_PACKAGE_MODULES;
use xenora_loader::services::MAX_PROGRAM_ARGUMENT_BYTES;
use xenora_loader::services::gaming_runtime::RuntimeBackend;

const USAGE: &str = "usage: xenora-pe-session --pe <executable> --experimental [--sha256 <64 hex digits>] [--package <dll> [64 hex digits]]... [--env NAME=VALUE]... [--stdin-file <path>] [--startup-file <guest-path> <host-path>]... [--export-guest-file <guest-path> <host-path>] [--graphics-backend <reference|metal>] [--gdk-runtime <none|synthetic>] [--phase-seconds <1..=60>] [--max-steps <1..=10000000>] [--pixels | --present] [--deterministic-clock] [--frame-profile] [--replay <path> | --record-replay <host-path>] [-- <guest arguments>...]";
const DEFAULT_STEPS: usize = 2_000_000;
const MAX_STEPS: usize = 10_000_000;
const DEFAULT_SECONDS: u64 = 15;
const MAX_SECONDS: u64 = 60;

struct GuestImage {
    path: PathBuf,
    /// Optional caller-supplied integrity pin. It is never an authorization gate:
    /// PE structure, imports, bounds and explicit refusals are always checked.
    digest: Option<[u8; 32]>,
}

impl GuestImage {
    fn digest_hex(&self) -> Option<String> {
        self.digest
            .map(|digest| digest.iter().map(|byte| format!("{byte:02x}")).collect())
    }
}

struct Options {
    executable: GuestImage,
    companions: Vec<GuestImage>,
    environment: EnvironmentOptions,
    arguments: Vec<String>,
    standard_input: Option<PathBuf>,
    startup_files: StartupFiles,
    export: Option<GuestExport>,
    backend: Backend,
    gdk_runtime: RuntimeBackend,
    phase_limit: Duration,
    steps: usize,
    pixels: bool,
    /// Stream binary frames instead of the line protocol. Mutually exclusive
    /// with `--pixels`: the binary frame always carries its pixels.
    present: bool,
    deterministic_clock: bool,
    frame_profile: bool,
    replay: Option<PathBuf>,
    record_replay: Option<PathBuf>,
    worker: bool,
}

impl Options {
    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut args = args.into_iter().peekable();
        let (mut path, mut digest, mut seconds, mut steps) = (None, None, None, None);
        let (mut experimental, mut pixels, mut present, mut worker) = (false, false, false, false);
        let mut deterministic_clock = false;
        let mut frame_profile = false;
        let mut companions = Vec::new();
        let mut environment = EnvironmentOptions::default();
        let mut arguments = Vec::new();
        let mut standard_input = None;
        let mut startup_files = StartupFiles::default();
        let mut export = None;
        let mut backend = None;
        let mut gdk_runtime = None;
        let mut replay = None;
        let mut record_replay = None;
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--pe") if path.is_none() => {
                    path = Some(parse_path(args.next()).ok_or("--pe needs a path")?);
                }
                Some("--sha256") if digest.is_none() => {
                    digest = Some(
                        args.next()
                            .and_then(|value| parse_digest(value.to_str()?))
                            .ok_or("--sha256 needs 64 hexadecimal digits")?,
                    );
                }
                Some("--package") => {
                    if companions.len() == MAX_PACKAGE_MODULES - 1 {
                        return Err(format!(
                            "a PE session accepts at most {} companion DLLs",
                            MAX_PACKAGE_MODULES - 1
                        ));
                    }
                    let path = parse_path(args.next()).ok_or("--package needs a DLL path")?;
                    let digest = match args.peek().and_then(|value| value.to_str()) {
                        Some(text) if !text.starts_with("--") => Some(
                            args.next()
                                .and_then(|value| parse_digest(value.to_str()?))
                                .ok_or("--package pin needs 64 hexadecimal digits")?,
                        ),
                        _ => None,
                    };
                    companions.push(GuestImage { path, digest });
                }
                Some("--graphics-backend") if backend.is_none() => {
                    backend = Some(
                        args.next()
                            .and_then(|value| Backend::parse(value.to_str()?))
                            .ok_or("--graphics-backend needs reference or metal")?,
                    );
                }
                Some("--gdk-runtime") if gdk_runtime.is_none() => {
                    gdk_runtime = Some(
                        args.next()
                            .and_then(|value| RuntimeBackend::parse(value.to_str()?))
                            .filter(|value| *value != RuntimeBackend::ProvisionedImage)
                            .ok_or("--gdk-runtime needs none or synthetic for a PE session")?,
                    );
                }
                Some("--env") => environment.push(args.next())?,
                Some("--stdin-file") if standard_input.is_none() => {
                    standard_input =
                        Some(parse_path(args.next()).ok_or("--stdin-file needs a path")?);
                }
                Some("--startup-file") => {
                    let guest_path = export_guest_path(args.next())?;
                    let host_path =
                        parse_path(args.next()).ok_or("--startup-file needs a host path")?;
                    startup_files.push(guest_path, host_path)?;
                }
                Some("--replay") if replay.is_none() => {
                    replay = Some(parse_path(args.next()).ok_or("--replay needs a path")?);
                }
                Some("--record-replay") if record_replay.is_none() => {
                    record_replay =
                        Some(parse_path(args.next()).ok_or("--record-replay needs a host path")?);
                }
                Some("--export-guest-file") if export.is_none() => {
                    export = Some(GuestExport::Host {
                        guest_path: export_guest_path(args.next())?,
                        destination: parse_path(args.next()).ok_or("missing host export path")?,
                    });
                }
                Some("--guest-file-export-worker") if export.is_none() => {
                    export = Some(GuestExport::Worker {
                        guest_path: export_guest_path(args.next())?,
                        descriptor: args
                            .next()
                            .and_then(|value| value.to_str()?.parse().ok())
                            .filter(|&fd| fd > 2)
                            .ok_or("invalid guest file export descriptor")?,
                    });
                }
                Some("--phase-seconds") if seconds.is_none() => {
                    seconds = Some(
                        args.next()
                            .and_then(|value| value.to_str()?.parse().ok())
                            .filter(|value| (1..=MAX_SECONDS).contains(value))
                            .ok_or("--phase-seconds must be in 1..=60")?,
                    );
                }
                Some("--max-steps") if steps.is_none() => {
                    steps = Some(
                        args.next()
                            .and_then(|value| value.to_str()?.parse().ok())
                            .filter(|value| (1..=MAX_STEPS).contains(value))
                            .ok_or("--max-steps must be in 1..=10000000")?,
                    );
                }
                Some("--experimental") if !experimental => experimental = true,
                Some("--pixels") if !pixels => pixels = true,
                Some("--present") if !present => present = true,
                Some("--deterministic-clock") if !deterministic_clock => deterministic_clock = true,
                Some("--frame-profile") if !frame_profile => frame_profile = true,
                Some("--worker") if !worker => worker = true,
                Some("--") => {
                    // Reserve at least the terminator of the executable name
                    // before collecting the caller's arguments for the worker.
                    let mut remaining = MAX_PROGRAM_ARGUMENT_BYTES - 1;
                    for value in args {
                        let value = value.into_string().map_err(|_| {
                            "guest program arguments must be valid UTF-8".to_owned()
                        })?;
                        remaining = remaining.checked_sub(value.len() + 1).ok_or_else(|| {
                            format!(
                                "guest program arguments exceed {MAX_PROGRAM_ARGUMENT_BYTES} bytes"
                            )
                        })?;
                        arguments.push(value);
                    }
                    break;
                }
                _ => return Err(format!("unknown or repeated session argument {arg:?}")),
            }
        }
        if !experimental {
            return Err("a PE session requires --experimental".into());
        }
        if worker && replay.is_some() {
            return Err("--replay applies to the session supervisor".into());
        }
        if record_replay.is_some() && (worker || replay.is_some()) {
            return Err("--record-replay requires an interactive supervisor session".into());
        }
        if worker && present {
            return Err("--present applies to the session supervisor".into());
        }
        if present && pixels {
            return Err("--present already carries pixels; do not add --pixels".into());
        }
        environment.validate()?;
        match &export {
            Some(GuestExport::Host { .. }) if worker => {
                return Err("--export-guest-file applies to the session supervisor".into());
            }
            Some(GuestExport::Worker { .. }) if !worker => {
                return Err("guest file export descriptors apply to the session worker".into());
            }
            _ => {}
        }
        Ok(Self {
            executable: GuestImage {
                path: path.ok_or("missing --pe path")?,
                digest,
            },
            companions,
            environment,
            arguments,
            standard_input,
            startup_files,
            export,
            backend: backend.unwrap_or(Backend::Reference),
            gdk_runtime: gdk_runtime.unwrap_or_default(),
            phase_limit: Duration::from_secs(seconds.unwrap_or(DEFAULT_SECONDS)),
            steps: steps.unwrap_or(DEFAULT_STEPS),
            pixels,
            present,
            deterministic_clock: deterministic_clock || replay.is_some() || record_replay.is_some(),
            frame_profile,
            replay,
            record_replay,
            worker,
        })
    }
}

fn parse_path(value: Option<OsString>) -> Option<PathBuf> {
    value
        .filter(|path| !path.is_empty() && !path.as_encoded_bytes().starts_with(b"--"))
        .map(PathBuf::from)
}

fn parse_digest(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut digest = [0; 32];
    let (pairs, _) = text.as_bytes().as_chunks::<2>();
    for (byte, pair) in digest.iter_mut().zip(pairs) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(digest)
}

fn main() -> ExitCode {
    let options = match Options::parse(std::env::args_os().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = if options.worker {
        worker::run(&options).map_err(supervisor::Failure::Session)
    } else {
        supervisor::run(&options)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(supervisor::Failure::Deadline(phase)) => {
            eprintln!("xenora-pe-session: {phase} exceeded the phase deadline");
            ExitCode::from(124)
        }
        Err(supervisor::Failure::Session(message)) => {
            eprintln!("xenora-pe-session: {message}");
            ExitCode::from(125)
        }
    }
}
