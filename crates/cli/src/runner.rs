// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use xenora::guest_file_export::{self as export, GuestExport, SupervisorExport, export_guest_path};
use xenora::hosted_graphics as graphics;
use xenora::startup_environment::EnvironmentOptions;
use xenora::worker_endpoint::validate_endpoint;
use xenora_loader::module_graph::{MAX_PACKAGE_MODULES, ModuleGraphError, PackageModule};
use xenora_loader::module_store::{MAX_PROVISIONED_MODULES, MAX_PROVISIONED_TOTAL_BYTES};
use xenora_loader::scheduler::DEFAULT_QUANTUM;
use xenora_loader::startup::{
    StartupEvent, StartupLayout, run_synthetic_startup_scheduled_with_budget,
    run_synthetic_startup_with_observer,
};
use xenora_loader::{
    ExitReason, ImportRegistry, InitializationOutcome, PackageStartupError, ParsedPe,
    ProvisionedModuleStore, Register, ScaledClock, ServicesState, SystemClock, log_phase_footprint,
    register_standard_services,
};
use xenora_metal::{MetalFxMode, NativeCompute};
use xenora_shader::{PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT};

#[path = "runner_diagnostics.rs"]
mod diagnostics;
use diagnostics::{Collector, FailurePhase, Reporter, Stage, Termination};

#[path = "controller_input.rs"]
pub(crate) mod controller_input;

const FIXTURE: &[u8] = include_bytes!("../../../fixtures/pe/trusted-runner.exe");
const SERVICES_FIXTURE: &[u8] = include_bytes!("../../../fixtures/pe/runtime-services.exe");
const WALL_LIMIT: Duration = Duration::from_secs(15);
const DEFAULT_STEPS: usize = 100;
const MAX_STEPS: usize = 10_000;
const IMAGE_BASE: u64 = 0x150000000;
const TICKET_ADDRESS: u64 = IMAGE_BASE + 0x3000;
const TICKET: u64 = 17;
const DRAW_RESULT: u64 = 0x42;
const EXTENT: [usize; 2] = [4, 3];
const EXPECTED_PIXEL: [u8; 4] = [255, 0, 0, 255];
/// The longest wall deadline a program may be given with `--wall-seconds`.
/// Its default is `WALL_LIMIT`, and it has no step limit unless one is given.
const MAX_WALL_SECONDS: u64 = 3600;
/// Default host memory budget for the executable snapshot.
const DEFAULT_EXECUTABLE_BUDGET: u64 = 1024 * 1024 * 1024;
/// How long the supervisor waits past a program's deadline for the worker to
/// show the program's output and stop on its own.
const DEADLINE_GRACE: Duration = Duration::from_secs(2);
/// Exit codes of a program run that are not the guest's own, after
/// `timeout(1)`: the wall deadline, and any other failure of the runner or
/// the guest.
const DEADLINE_CODE: u8 = 124;
const FAILURE_CODE: u8 = 125;
const USAGE: &str = "usage: xenora run --pe <executable> --experimental [--microsoft-game-config <path>] [--package <module>]... [--module <name>=<path>]... [--system-fixture <name>=<path>]... [--runtime-image <name>=<path>]... [--com-inproc <CLSID>=<module.dll>]... [--fixture-data <name>=<path>]... [--gdk-runtime <none|synthetic|image>] [--runtime-fixture <none|diagnostics>] [--private-runtime-exports] [--env <name>=<value>]... [--trace] [--startup-report] [--max-steps <n>] [--wall-seconds <1..=3600> | --no-wall-limit] [--sha256 <64 hex digits>] [--max-executable-bytes <n>] [--max-mapped-image-bytes <n>] [--graphics-backend <reference|metal>] [--present-window] [--pixels] [--resolution <720p|1080p|1440p>] [--width <n>] [--height <n>] [--fullscreen] [--controller [auto|off|gamepad|keyboard]] [--metalfx [spatial|temporal|interpolation|off]] [--export-guest-file <guest-path> <host-path>] [-- <program argument>...]
       --runtime-fixture diagnostics installs Xenora's own authored runtime interface provider for a validated fixture; it is not a Microsoft interface
       --refuse-private-runtime-exports exposes the seven observed DLL names and ordinals but returns unsupported for private calls
       --private-runtime-exports serves the six private names with the measured compatible ABI; it is not a Microsoft interface
       --package names another explicit image to load beside the entry executable; it may be repeated and is never searched for on the host
       --module admits a bounded logical name for a regular-file image held in the closed-world provisioned store; it is not loaded until a later runtime-load step
       --system-fixture admits an independently authored snapshot in the synthetic system location
       --runtime-image admits an identity-checked DLL in that location; its dynamic exports may share a name with synthetic services while already-bound static service imports stay intact
       --gdk-runtime selects no Gaming Runtime, opt-in synthetic fixture services, or an explicitly provisioned xgameruntime.dll image; the default is none
       --fixture-data admits explicit authored root data snapshots (not image runtime mode)
       --env supplies one variable to the isolated guest environment and may be repeated
       companion snapshots and provisioned module snapshots each have a 256 MiB aggregate limit, in addition to the per-image limit
       --graphics-backend selects hosted graphics; reference is the default, and metal enables flat draws and native fences
       --metalfx selects present-window scaling (bare means spatial; off disables it). Color-only guest frames cannot supply temporal or interpolation inputs; both modes and --metalfx-temporal are rejected. Default: $XENORA_METALFX or off; reduced render scale can enable spatial automatically.
       --controller maps a physical Mac game controller to the guest ([auto|off|gamepad|keyboard]; a bare --controller means auto, and gamepad is an alias of auto); auto feeds guest XInput/GameInput slots 0-3 from connected GameController pads, keyboard instead posts synthetic Mac key events to this window (no guest keyboard service exists, so XInput/GameInput games will not see them); default is off or $XENORA_CONTROLLER; requires --present-window
       a hosted export copies up to 16 MiB from the synthetic C: drive to a new UTF-8 filename in an existing directory
       an embedded fixture takes --metal-hud instead of --wall-seconds, and its --max-steps is in 1..=10000";

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProvisionedModuleArg {
    name: String,
    path: PathBuf,
    system_fixture: bool,
    runtime_image: bool,
}

impl ProvisionedModuleArg {
    fn flag(&self) -> &'static str {
        if self.runtime_image {
            "--runtime-image"
        } else if self.system_fixture {
            "--system-fixture"
        } else {
            "--module"
        }
    }
}

fn parse_provisioned_module(argument: &OsString) -> Result<ProvisionedModuleArg, String> {
    let text = argument
        .to_str()
        .ok_or("--module needs a UTF-8 name=path argument")?;
    let (name, path) = text
        .split_once('=')
        .ok_or("--module needs a name=path argument")?;
    if name.is_empty() || path.is_empty() {
        return Err("--module needs nonempty name and path".into());
    }
    Ok(ProvisionedModuleArg {
        name: name.to_owned(),
        path: PathBuf::from(path),
        system_fixture: false,
        runtime_image: false,
    })
}

// Explicit logical-module mapping, not a host path or registry discovery.
fn parse_com_inproc(
    argument: &OsString,
) -> Result<xenora_loader::services::com_provider::GuestInprocModule, String> {
    let text = argument
        .to_str()
        .ok_or("--com-inproc needs UTF-8 CLSID=module.dll")?;
    let (guid, module) = text
        .split_once('=')
        .ok_or("--com-inproc needs CLSID=module.dll")?;
    let guid = if guid.starts_with('{') && guid.ends_with('}') {
        &guid[1..guid.len() - 1]
    } else {
        guid
    };
    let b = guid.as_bytes();
    if b.len() != 36
        || [8, 13, 18, 23].iter().any(|&i| b[i] != b'-')
        || b.iter()
            .enumerate()
            .any(|(i, c)| ![8, 13, 18, 23].contains(&i) && !c.is_ascii_hexdigit())
    {
        return Err("--com-inproc requires a canonical GUID".into());
    }
    let mut clsid = [0u8; 16];
    let hex: Vec<u8> = b.iter().copied().filter(|&c| c != b'-').collect();
    for (slot, pair) in clsid.iter_mut().zip(hex.chunks_exact(2)) {
        let hi = (pair[0] as char).to_digit(16).ok_or("invalid GUID")?;
        let lo = (pair[1] as char).to_digit(16).ok_or("invalid GUID")?;
        *slot = (hi * 16 + lo) as u8;
    }
    // Windows GUID in-memory representation, not network byte order.
    clsid[0..4].reverse();
    clsid[4..6].reverse();
    clsid[6..8].reverse();
    let module = module.to_ascii_lowercase();
    if clsid == [0; 16]
        || module.len() < 5
        || module.len() > 128
        || !module.ends_with(".dll")
        || !module
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    {
        return Err("--com-inproc requires a nonzero CLSID and logical DLL basename".into());
    }
    Ok(xenora_loader::services::com_provider::GuestInprocModule { clsid, module })
}

fn com_inproc_arg(server: &xenora_loader::services::com_provider::GuestInprocModule) -> String {
    let b = &server.clsid;
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}={}",
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15],
        server.module
    )
}

// Phoenix XXXI: a bounded, explicit config launch path. The XML is supplied
// by the caller; its declarative metadata confers no package authenticity.
#[path = "microsoft_game_config.rs"]
mod microsoft_game_config;

const MAX_FIXTURE_DATA_FILES: usize = 16;
const MAX_FIXTURE_DATA_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
struct FixtureDataArg {
    name: String,
    path: PathBuf,
}

fn parse_fixture_data(argument: &OsString) -> Result<FixtureDataArg, String> {
    let (name, path) = argument
        .to_str()
        .and_then(|text| text.split_once('='))
        .ok_or("--fixture-data needs UTF-8 name=path")?;
    let lower = name.to_ascii_lowercase();
    if name.is_empty()
        || name.len() > 128
        || name.starts_with('.')
        || path.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || ![".txt", ".xml", ".json", ".config"]
            .iter()
            .any(|suffix| lower.ends_with(*suffix))
    {
        return Err(
            "--fixture-data requires an ordinary root data basename and a host path".into(),
        );
    }
    Ok(FixtureDataArg {
        name: lower,
        path: PathBuf::from(path),
    })
}

fn install_fixture_data(options: &Options, state: &ServicesState) -> Result<(), Box<dyn Error>> {
    let mut remaining = MAX_FIXTURE_DATA_BYTES;
    for data in &options.fixture_data {
        let mut file = open_regular(&data.path, None, "fixture data must be a regular file")?;
        let bytes = read_program_snapshot(&mut file, remaining.min(1024 * 1024))?;
        remaining -= bytes.len() as u64;
        state.provision_fixture_data(&data.name, &bytes)?;
        if options.trace {
            eprintln!(
                "trace fixture-data name={} bytes={}",
                data.name,
                bytes.len()
            );
        }
    }
    Ok(())
}

// PHOENIX CXII: bounded multi-asset snapshots.
// The original environment variable remains one literal path. EXTRA accepts
// native OS path-list syntax. Only explicitly selected regular files are read.
fn install_asset_snapshot(state: &ServicesState) -> Result<(), Box<dyn Error>> {
    const PER_FILE: usize = 8 * 1024 * 1024;
    const TOTAL: usize = 12 * 1024 * 1024;
    let mut paths = Vec::<PathBuf>::new();
    if let Some(source) = std::env::var_os("XENORA_ASSET_SNAPSHOT") {
        paths.push(PathBuf::from(source));
    }
    if let Some(extra) = std::env::var_os("XENORA_ASSET_SNAPSHOT_EXTRA") {
        for path in std::env::split_paths(&extra) {
            if paths.len() >= 4 {
                return Err("asset snapshot count exceeds four".into());
            }
            paths.push(path);
        }
    }
    let mut names = std::collections::BTreeSet::new();
    let mut total = 0usize;
    for path in paths {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("asset snapshot requires a UTF-8 basename")?;
        if name.is_empty()
            || name.len() > 128
            || name.starts_with('.')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !name.to_ascii_lowercase().ends_with(".rpf")
        {
            return Err("asset snapshot requires an ordinary .rpf basename".into());
        }
        if !names.insert(name.to_ascii_lowercase()) {
            return Err("duplicate asset snapshot basename".into());
        }
        let mut file = open_regular(&path, None, "asset snapshot must be a regular file")?;
        let remaining = TOTAL.saturating_sub(total);
        let bytes = read_program_snapshot(&mut file, PER_FILE.min(remaining) as _)?;
        total = total
            .checked_add(bytes.len())
            .filter(|n| *n <= TOTAL)
            .ok_or("asset snapshots exceed aggregate admission limit")?;
        state.provision_asset_snapshot(name, &bytes)?;
        eprintln!(
            "[phoenix-cvi-asset] admitted name={name:?} bytes={} mode=snapshot",
            bytes.len()
        );
        eprintln!(
            "[phoenix-cxii] admitted name={name:?} bytes={} total={total}",
            bytes.len()
        );
    }
    Ok(())
}

// PHOENIX_CXIII_STREAM: host-selected directory, walked recursively like
// the reference runtime mounting the whole title tree at `G:` (its
// `run.rs` mounts the title directory and resolves guest paths beneath
// it). Xenora instead admits explicit host descriptors up front: every
// regular `.rpf`/`.bik`/`.bk2` beneath the selected root is keyed by its
// root-relative guest path (`data\levels.rpf`, `movies\intro.bik`; a root
// file keeps its bare name). The `.bk2` extension joins the Bink 1
// `.bik` because the reference runtime's movie check recognises both
// (`is_bink_video_wide` in its files module): Bink2 titles name their
// movies `.bk2`, and skipping the extension would leave such a tree
// with no admitted movie at all. Loose `.png` images are admitted too:
// the boot flow opens the introductory splash by name through the Xbox
// package scheme (`xg:/xbs_splash.png`), the file lies at the package
// root as `xbs_splash.png`, and without it the splash lookup answers
// "absent" and the title skips its own splash. Symlinks and non-regular
// files are not followed, and no guest path is ever concatenated with a
// host path. Descriptors are opened once, read-only; data is fetched by
// the existing bounded ReadFile. The count mirrors the loader drive's
// file limit; the loader bounds each file's length and the
// parent-directory count it materialises, and the aggregate below is
// overflow-checked (streamed descriptors copy no bytes, so the snapshot
// byte budgets do not apply).
const MAX_ASSET_STREAMS: usize = 256;

fn asset_stream_guest_key(relative: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_str()?),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("\\"))
}

/// The first key whose Unicode case fold was already seen, if any. Host
/// keys keep their case (the loader folds them when admitting), so two
/// host entries differing only by case — possible on a case-sensitive
/// host filesystem — name one guest file. Detecting the collision at
/// collection time fails the run before any descriptor is admitted,
/// instead of aborting part-way through installation.
fn case_folded_duplicate<'a>(mut keys: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut seen = std::collections::BTreeSet::new();
    keys.find(|key| !seen.insert(key.to_lowercase()))
}

#[path = "asset_metadata.rs"]
mod asset_metadata;

fn collect_asset_streams(root: &Path) -> Result<Vec<(String, PathBuf)>, Box<dyn Error>> {
    collect_asset_streams_with_cache(root, None)
}

fn collect_asset_streams_with_cache(
    root: &Path,
    mut cache: Option<&mut asset_metadata::DirectoryOrder>,
) -> Result<Vec<(String, PathBuf)>, Box<dyn Error>> {
    let mut archives = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let mut entries = fs::read_dir(&dir)?.collect::<Result<Vec<_>, _>>()?;
        if let Some(order) = cache.as_deref_mut() {
            order.sort(&dir, &mut entries);
        } else {
            entries.sort_by_cached_key(|entry| entry.file_name());
        }
        for entry in entries {
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                if entry.file_name().to_str().is_some() {
                    pending.push(path);
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            // Archives by extension; shader payloads (post-latch init
            // opens `platform:/shaders/v2/...`) by location: any file
            // under a top-level `shaders` directory, plus .pso/.hlsl
            // anywhere. Bounded by MAX_ASSET_STREAMS below.
            let under_shaders = relative
                .components()
                .next()
                .is_some_and(|c| c.as_os_str().eq_ignore_ascii_case("shaders"));
            if !lower.ends_with(".rpf")
                && !lower.ends_with(".bik")
                && !lower.ends_with(".bk2")
                && !lower.ends_with(".pso")
                && !lower.ends_with(".hlsl")
                && !lower.ends_with(".png")
                && !under_shaders
            {
                continue;
            }
            if archives.len() >= MAX_ASSET_STREAMS {
                return Err("too many recursive RPF/BIK/BK2 archives".into());
            }
            let Some(key) = asset_stream_guest_key(relative) else {
                continue;
            };
            archives.push((key, path));
        }
    }
    archives.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some(duplicate) = case_folded_duplicate(archives.iter().map(|(key, _)| key.as_str())) {
        return Err(
            format!("duplicate asset stream guest key after case folding: {duplicate:?}").into(),
        );
    }
    Ok(archives)
}

fn install_asset_streams(state: &ServicesState) -> Result<(), Box<dyn Error>> {
    let Some(root) = std::env::var_os("XENORA_ASSET_STREAM_ROOT") else {
        return Ok(());
    };
    if std::env::var_os("XENORA_ASSET_SNAPSHOT").is_some()
        || std::env::var_os("XENORA_ASSET_SNAPSHOT_EXTRA").is_some()
    {
        return Err("choose archive streams OR snapshots, not both".into());
    }
    let root = fs::canonicalize(PathBuf::from(root))?;
    if !root.is_dir() {
        return Err("asset stream root must be a directory".into());
    }
    let mut cache = asset_metadata::DirectoryOrder::open(&root);
    let archives = match cache.as_mut() {
        Some(order) => collect_asset_streams_with_cache(&root, Some(order))?,
        None => collect_asset_streams(&root)?,
    };
    if archives.is_empty() {
        return Err("no regular RPF/BIK/BK2 archives found at stream root".into());
    }
    let mut total = 0u64;
    for (name, path) in archives {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Darwin O_NOFOLLOW | O_NONBLOCK; reject replacement symlinks/FIFOs.
            options.custom_flags(0x0100 | 0x0004);
        }
        let file = options.open(&path)?;
        let bytes = file.metadata()?.len();
        state.provision_asset_stream(&name, file)?;
        total = total.checked_add(bytes).ok_or("archive total overflow")?;
        eprintln!("[phoenix-cxiii] admitted name={name:?} bytes={bytes} total={total} mode=stream");
    }
    if let Some(order) = cache {
        order.publish();
    }
    Ok(())
}

struct Options {
    path: PathBuf,
    /// Explicit package modules loaded beside the entry executable.
    package: Vec<PathBuf>,
    /// Authorized module snapshots admitted to the closed-world store.
    modules: Vec<ProvisionedModuleArg>,
    com_inproc: Vec<xenora_loader::services::com_provider::GuestInprocModule>,
    fixture_data: Vec<FixtureDataArg>,
    microsoft_game_config: Option<PathBuf>,
    environment: EnvironmentOptions,
    max_steps: Option<usize>,
    wall_seconds: Option<u64>,
    no_wall_limit: bool,
    executable_budget: u64,
    mapped_image_budget: u64,
    worker: bool,
    /// Set by the supervisor for its worker: run the file as a program, not
    /// as an embedded fixture.
    program: bool,
    trace: bool,
    startup_report: bool,
    report_fd: Option<RawFd>,
    export: Option<GuestExport>,
    graphics_backend: Option<graphics::Backend>,
    present_window: bool,
    pixels: bool,
    resolution: Option<xenora_metal::PresentationPreset>,
    width: Option<usize>,
    height: Option<usize>,
    fullscreen: bool,
    controller: controller_input::ControllerMode,
    controller_from_cli: bool,
    metalfx: MetalFxMode,
    metalfx_from_cli: bool,
    gdk_runtime: xenora_loader::services::gaming_runtime::RuntimeBackend,
    runtime_fixture: xenora_loader::services::gaming_runtime::RuntimeFixture,
    refuse_private_runtime_exports: bool,
    private_runtime_exports: bool,
    hud: bool,
    /// If given, the file runs only when its SHA-256 is this.
    digest: Option<[u8; 32]>,
    /// What the program receives after its own name.
    arguments: Vec<String>,
}

fn parse_sha256(text: &str) -> Option<[u8; 32]> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if pairs.len() != 32 || !rest.is_empty() {
        return None;
    }
    // Digits only: no sign, no space, and no byte of a longer character.
    let digit = |byte: u8| {
        char::from(byte)
            .to_digit(16)
            .and_then(|value| u8::try_from(value).ok())
    };
    let mut digest = [0; 32];
    for (byte, [high, low]) in digest.iter_mut().zip(pairs) {
        *byte = digit(*high)? << 4 | digit(*low)?;
    }
    Some(digest)
}

impl Options {
    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut args = args.into_iter().peekable();
        let mut path = None;
        let mut package = Vec::new();
        let mut modules = Vec::new();
        let mut com_inproc = Vec::<xenora_loader::services::com_provider::GuestInprocModule>::new();
        let mut fixture_data = Vec::<FixtureDataArg>::new();
        let mut microsoft_game_config = None;
        let mut environment = EnvironmentOptions::default();
        let mut max_steps = None;
        let mut digest = None;
        let mut arguments = Vec::new();
        let (mut experimental, mut trace, mut hud, mut worker) = (false, false, false, false);
        let mut program = false;
        let mut startup_report = false;
        let mut report_fd = None;
        let mut export = None;
        let mut graphics_backend = None;
        let mut present_window = false;
        let mut pixels = false;
        let mut resolution = None;
        let mut width = None;
        let mut height = None;
        let mut fullscreen = false;
        let env_metalfx = MetalFxMode::from_env()?;
        let env_controller = controller_input::ControllerMode::from_env()?;
        let mut controller_value: Option<controller_input::ControllerMode> = None;
        let mut metalfx_value: Option<MetalFxMode> = None;
        let mut metalfx_temporal_flag = false;
        let mut gdk_runtime = None;
        let mut runtime_fixture = None;
        let mut refuse_private_runtime_exports = false;
        let mut private_runtime_exports = false;
        let mut wall_seconds = None;
        let mut no_wall_limit = false;
        let mut executable_budget = None;
        let mut mapped_image_budget = None;
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--pe") if path.is_none() => {
                    path = Some(PathBuf::from(args.next().ok_or("missing --pe path")?));
                }
                Some("--env") => environment.push(args.next())?,
                Some("--package") => {
                    let module = args.next().ok_or("missing --package path")?;
                    if module.is_empty() {
                        return Err("--package needs a nonempty path".into());
                    }
                    package.push(PathBuf::from(module));
                }
                Some("--module") | Some("--system-fixture") | Some("--runtime-image") => {
                    let mut module =
                        parse_provisioned_module(&args.next().ok_or("missing module name=path")?)?;
                    module.system_fixture = arg.to_str() == Some("--system-fixture");
                    module.runtime_image = arg.to_str() == Some("--runtime-image");
                    modules.push(module);
                }
                Some("--microsoft-game-config") if microsoft_game_config.is_none() => {
                    microsoft_game_config = Some(PathBuf::from(
                        args.next().ok_or("missing --microsoft-game-config path")?,
                    ));
                }
                Some("--fixture-data") => {
                    let data = parse_fixture_data(
                        &args.next().ok_or("missing --fixture-data name=path")?,
                    )?;
                    if fixture_data.len() >= MAX_FIXTURE_DATA_FILES
                        || fixture_data.iter().any(|prior| prior.name == data.name)
                    {
                        return Err("--fixture-data allows at most 16 distinct root files".into());
                    }
                    fixture_data.push(data);
                }
                Some("--com-inproc") => {
                    let server = parse_com_inproc(
                        &args.next().ok_or("missing --com-inproc CLSID=module.dll")?,
                    )?;
                    if com_inproc.len() >= 64 || com_inproc.iter().any(|v| v.clsid == server.clsid)
                    {
                        return Err("--com-inproc allows at most 64 distinct CLSIDs".into());
                    }
                    com_inproc.push(server);
                }
                Some("--max-steps") if max_steps.is_none() => {
                    max_steps = Some(
                        args.next()
                            .and_then(|arg| arg.to_str()?.parse::<usize>().ok())
                            .ok_or("--max-steps needs a number")?,
                    );
                }
                Some("--no-wall-limit") if !no_wall_limit && wall_seconds.is_none() => {
                    no_wall_limit = true;
                }
                Some("--wall-seconds") if wall_seconds.is_none() && !no_wall_limit => {
                    wall_seconds = Some(
                        args.next()
                            .and_then(|arg| arg.to_str()?.parse::<u64>().ok())
                            .ok_or("--wall-seconds needs a number")?,
                    );
                }
                Some("--max-executable-bytes") if executable_budget.is_none() => {
                    executable_budget = Some(
                        args.next()
                            .and_then(|arg| arg.to_str()?.parse::<u64>().ok())
                            .filter(|&value| value > 0 && value < u64::MAX)
                            .ok_or("--max-executable-bytes needs a positive byte count")?,
                    );
                }
                Some("--max-mapped-image-bytes") if mapped_image_budget.is_none() => {
                    mapped_image_budget = Some(
                        args.next()
                            .and_then(|arg| arg.to_str()?.parse::<u64>().ok())
                            .filter(|&value| value > 0)
                            .ok_or("--max-mapped-image-bytes needs a positive byte count")?,
                    );
                }
                Some("--sha256") if digest.is_none() => {
                    digest = Some(
                        args.next()
                            .and_then(|arg| parse_sha256(arg.to_str()?))
                            .ok_or("--sha256 needs 64 hexadecimal digits")?,
                    );
                }
                Some("--export-guest-file") if export.is_none() => {
                    export = Some(GuestExport::Host {
                        guest_path: export_guest_path(args.next())?,
                        destination: PathBuf::from(args.next().ok_or("missing host export path")?),
                    });
                }
                Some("--graphics-backend") if graphics_backend.is_none() => {
                    graphics_backend = Some(
                        args.next()
                            .and_then(|arg| graphics::Backend::parse(arg.to_str()?))
                            .ok_or("--graphics-backend needs reference or metal")?,
                    );
                }
                Some("--resolution") if resolution.is_none() => {
                    resolution = Some(
                        args.next()
                            .and_then(|arg| xenora_metal::PresentationPreset::parse(arg.to_str()?))
                            .ok_or("--resolution needs 720p, 1080p or 1440p")?,
                    );
                }
                Some("--width") if width.is_none() => {
                    let parsed = args
                        .next()
                        .and_then(|arg| arg.to_str()?.parse::<usize>().ok())
                        .filter(|&w| (1..=xenora_metal::MAX_PRESENT_DIMENSION).contains(&w))
                        .ok_or("--width needs an integer in 1..=4096")?;
                    width = Some(parsed);
                }
                Some("--height") if height.is_none() => {
                    let parsed = args
                        .next()
                        .and_then(|arg| arg.to_str()?.parse::<usize>().ok())
                        .filter(|&h| (1..=xenora_metal::MAX_PRESENT_DIMENSION).contains(&h))
                        .ok_or("--height needs an integer in 1..=4096")?;
                    height = Some(parsed);
                }
                Some("--controller") if controller_value.is_none() => {
                    // Optional value, mirroring --metalfx: a bare
                    // --controller (next token absent or another flag)
                    // means auto.
                    let value = match args.peek() {
                        Some(next) if next.to_str().is_some_and(|text| !text.starts_with('-')) => {
                            let raw = args
                                .next()
                                .and_then(|arg| arg.to_str().map(str::to_owned))
                                .ok_or("--controller needs auto, off, gamepad or keyboard")?;
                            controller_input::ControllerMode::parse(&raw)?
                        }
                        _ => controller_input::ControllerMode::Auto,
                    };
                    controller_value = Some(value);
                }
                Some("--metalfx") if metalfx_value.is_none() && !metalfx_temporal_flag => {
                    // Optional value: a bare --metalfx (next token absent
                    // or another flag) means spatial.
                    let value = match args.peek() {
                        Some(next) if next.to_str().is_some_and(|text| !text.starts_with('-')) => {
                            let raw = args
                                .next()
                                .and_then(|arg| arg.to_str().map(str::to_owned))
                                .ok_or("--metalfx needs spatial, temporal, interpolation or off")?;
                            MetalFxMode::parse(&raw)?
                        }
                        _ => MetalFxMode::Spatial,
                    };
                    metalfx_value = Some(value);
                }
                Some("--metalfx-temporal") if !metalfx_temporal_flag && metalfx_value.is_none() => {
                    metalfx_temporal_flag = true;
                }
                Some("--gdk-runtime") if gdk_runtime.is_none() => {
                    gdk_runtime = Some(
                        args.next()
                            .and_then(|arg| {
                                xenora_loader::services::gaming_runtime::RuntimeBackend::parse(
                                    arg.to_str()?,
                                )
                            })
                            .ok_or("--gdk-runtime needs none, synthetic or image")?,
                    );
                }
                Some("--runtime-fixture") if runtime_fixture.is_none() => {
                    runtime_fixture = Some(
                        args.next()
                            .and_then(|arg| {
                                xenora_loader::services::gaming_runtime::RuntimeFixture::parse(
                                    arg.to_str()?,
                                )
                            })
                            .ok_or("--runtime-fixture needs none or diagnostics")?,
                    );
                }
                Some("--refuse-private-runtime-exports") if !refuse_private_runtime_exports => {
                    refuse_private_runtime_exports = true;
                }
                Some("--private-runtime-exports") if !private_runtime_exports => {
                    private_runtime_exports = true;
                }
                Some("--guest-file-export-worker") if export.is_none() => {
                    export = Some(GuestExport::Worker {
                        guest_path: export_guest_path(args.next())?,
                        descriptor: args
                            .next()
                            .and_then(|arg| arg.to_str()?.parse().ok())
                            .filter(|&fd| fd > 2)
                            .ok_or("invalid guest file export descriptor")?,
                    });
                }
                Some("--") => {
                    for argument in args.by_ref() {
                        arguments.push(
                            argument
                                .into_string()
                                .map_err(|_| "program arguments must be UTF-8")?,
                        );
                    }
                }
                Some("--experimental") if !experimental => experimental = true,
                Some("--trace") if !trace => trace = true,
                Some("--startup-report") if !startup_report => startup_report = true,
                Some("--startup-report-worker") if report_fd.is_none() => {
                    report_fd = Some(
                        args.next()
                            .and_then(|arg| arg.to_str()?.parse().ok())
                            .ok_or("invalid startup diagnostic descriptor")?,
                    );
                }
                Some("--metal-hud") if !hud => hud = true,
                Some("--present-window") if !present_window => present_window = true,
                Some("--pixels") if !pixels => pixels = true,
                Some("--fullscreen") if !fullscreen => fullscreen = true,
                Some("--worker") if !worker => worker = true,
                Some("--program") if !program => program = true,
                _ => return Err(format!("unknown or repeated run argument {arg:?}")),
            }
        }
        if !experimental {
            return Err("run requires --experimental".into());
        }
        let runtime_fixture = runtime_fixture.unwrap_or_default();
        if refuse_private_runtime_exports
            && gdk_runtime
                != Some(xenora_loader::services::gaming_runtime::RuntimeBackend::Synthetic)
        {
            return Err("--refuse-private-runtime-exports requires --gdk-runtime synthetic".into());
        }
        if runtime_fixture != xenora_loader::services::gaming_runtime::RuntimeFixture::None
            && gdk_runtime
                != Some(xenora_loader::services::gaming_runtime::RuntimeBackend::Synthetic)
        {
            return Err("--runtime-fixture requires --gdk-runtime synthetic".into());
        }
        if runtime_fixture != xenora_loader::services::gaming_runtime::RuntimeFixture::None
            && refuse_private_runtime_exports
        {
            return Err(
                "--runtime-fixture and --refuse-private-runtime-exports are exclusive".into(),
            );
        }
        if private_runtime_exports
            && gdk_runtime
                != Some(xenora_loader::services::gaming_runtime::RuntimeBackend::Synthetic)
        {
            return Err("--private-runtime-exports requires --gdk-runtime synthetic".into());
        }
        if private_runtime_exports && refuse_private_runtime_exports {
            return Err(
                "--private-runtime-exports and --refuse-private-runtime-exports are exclusive"
                    .into(),
            );
        }
        if private_runtime_exports
            && runtime_fixture != xenora_loader::services::gaming_runtime::RuntimeFixture::None
        {
            return Err("--private-runtime-exports and --runtime-fixture are exclusive".into());
        }
        if program && !worker {
            return Err("unknown or repeated run argument \"--program\"".into());
        }
        if !package.is_empty() && worker && !program {
            return Err("--package applies to a program".into());
        }
        if worker && !program && !environment.is_empty() {
            return Err("--env applies to a hosted program".into());
        }
        if worker && !program && !com_inproc.is_empty() {
            return Err("--com-inproc applies to a hosted program".into());
        }
        if microsoft_game_config.is_some() && worker && !program {
            return Err("--microsoft-game-config applies to a hosted authored program".into());
        }
        if !fixture_data.is_empty() {
            if worker && !program {
                return Err("--fixture-data applies to a hosted authored program".into());
            }
            if gdk_runtime
                == Some(xenora_loader::services::gaming_runtime::RuntimeBackend::ProvisionedImage)
            {
                return Err("--fixture-data is limited to authored fixture runtime modes".into());
            }
        }
        environment.validate()?;
        if (worker && startup_report) || (!worker && report_fd.is_some()) {
            return Err("invalid startup report option for this runner".into());
        }
        match &export {
            Some(GuestExport::Host { .. }) if worker => {
                return Err("--export-guest-file applies to the run supervisor".into());
            }
            Some(GuestExport::Worker { descriptor, .. })
                if !program || report_fd == Some(*descriptor) =>
            {
                return Err("invalid guest file export option for this runner".into());
            }
            _ => {}
        }
        if resolution.is_some() && (width.is_some() || height.is_some()) {
            return Err("--resolution cannot be combined with --width or --height".into());
        }
        if width.is_some() != height.is_some() {
            return Err("--width and --height must be specified together".into());
        }
        let (controller, controller_from_cli) = match controller_value {
            Some(value) => (value, true),
            None => (env_controller, false),
        };
        let (metalfx, metalfx_from_cli) = if metalfx_temporal_flag {
            (MetalFxMode::Temporal, true)
        } else if let Some(value) = metalfx_value {
            (value, true)
        } else {
            (env_metalfx, false)
        };
        Ok(Self {
            path: path.ok_or("missing --pe path")?,
            package,
            modules,
            com_inproc,
            fixture_data,
            microsoft_game_config,
            environment,
            max_steps,
            wall_seconds,
            no_wall_limit,
            executable_budget: executable_budget.unwrap_or(DEFAULT_EXECUTABLE_BUDGET),
            mapped_image_budget: mapped_image_budget
                .unwrap_or(xenora_loader::pe::DEFAULT_MAPPED_IMAGE_BUDGET),
            worker,
            program,
            trace,
            startup_report,
            report_fd,
            export,
            graphics_backend,
            present_window,
            pixels,
            resolution,
            width,
            height,
            fullscreen,
            controller,
            controller_from_cli,
            metalfx,
            metalfx_from_cli,
            gdk_runtime: gdk_runtime.unwrap_or_default(),
            runtime_fixture,
            refuse_private_runtime_exports,
            private_runtime_exports,
            hud,
            digest,
            arguments,
        })
    }

    /// The entry step limit and the wall deadline for the kind of run, or why
    /// the options do not suit it. A program has no step limit unless one is
    /// given. Only an explicit --no-wall-limit disables the program deadline.
    fn limits(&self, program: bool) -> Result<(usize, Option<Duration>), String> {
        if !program {
            if !self.fixture_data.is_empty() {
                return Err("--fixture-data applies to a hosted authored program".into());
            }
            if self.microsoft_game_config.is_some() {
                return Err("--microsoft-game-config applies to a hosted authored program".into());
            }
            if !self.com_inproc.is_empty() {
                return Err("--com-inproc applies to a hosted program".into());
            }
            let steps = self.max_steps.unwrap_or(DEFAULT_STEPS);
            if !(1..=MAX_STEPS).contains(&steps) {
                return Err(format!("--max-steps must be in 1..={MAX_STEPS}"));
            }
            if self.no_wall_limit {
                return Err("--no-wall-limit applies to programs only".into());
            }
            if self.wall_seconds.is_some() {
                return Err("--wall-seconds applies to a program, not an embedded fixture".into());
            }
            if self.export.is_some() {
                return Err("--export-guest-file applies to a hosted program".into());
            }
            if self.graphics_backend.is_some() {
                return Err("--graphics-backend applies to a hosted program".into());
            }
            if self.present_window {
                return Err("--present-window applies to a hosted program".into());
            }
            if self.controller.requested() {
                return Err(
                    "--controller applies to a hosted program with --present-window".into(),
                );
            }
            if self.metalfx.requested() {
                return Err("--metalfx applies to a hosted program with --present-window".into());
            }
            if self.pixels {
                return Err("--pixels applies to a hosted program".into());
            }
            if self.resolution.is_some() || self.width.is_some() || self.fullscreen {
                return Err(
                    "--resolution, --width, --height and --fullscreen apply to a hosted program"
                        .into(),
                );
            }
            return Ok((steps, Some(WALL_LIMIT)));
        }
        if self.present_window && !matches!(self.graphics_backend, Some(graphics::Backend::Metal)) {
            return Err("--present-window requires --graphics-backend metal".into());
        }
        if self.pixels && !matches!(self.graphics_backend, Some(graphics::Backend::Metal)) {
            return Err("--pixels requires --graphics-backend metal".into());
        }
        if self.pixels && self.present_window {
            return Err("--pixels cannot be combined with --present-window".into());
        }
        if self.metalfx.requested() && self.pixels {
            return Err("--metalfx cannot be combined with --pixels".into());
        }
        if self.controller.requested() && !self.present_window {
            return Err("--controller requires --present-window".into());
        }
        if self.metalfx.requested() && !self.present_window {
            return Err("--metalfx requires --present-window".into());
        }
        // Both window observers transport color only. Reject before starting
        // the worker, including when the mode came from XENORA_METALFX.
        match self.metalfx {
            MetalFxMode::Temporal => {
                return Err("MetalFX temporal unavailable: guest presentation lacks depth, motion vectors and projection jitter".into());
            }
            MetalFxMode::Interpolation => {
                return Err("MetalFX interpolation unavailable: guest presentation lacks depth, motion vectors, projection jitter, camera parameters and real-frame timing".into());
            }
            MetalFxMode::Off | MetalFxMode::Spatial => {}
        }
        if self.pixels
            && (self.resolution.is_some() || self.width.is_some() || self.height.is_some())
        {
            return Err(
                "--pixels cannot be combined with --resolution, --width or --height".into(),
            );
        }
        if (self.resolution.is_some() || self.width.is_some() || self.fullscreen)
            && !matches!(self.graphics_backend, Some(graphics::Backend::Metal))
        {
            return Err(
                "--resolution, --width, --height and --fullscreen require --graphics-backend metal"
                    .into(),
            );
        }
        if self.fullscreen && !self.present_window {
            return Err("--fullscreen requires --present-window".into());
        }
        if self.max_steps == Some(0) {
            return Err("--max-steps must be at least 1".into());
        }
        let wall = self.wall_seconds.unwrap_or(WALL_LIMIT.as_secs());
        if !(1..=MAX_WALL_SECONDS).contains(&wall) {
            return Err(format!("--wall-seconds must be in 1..={MAX_WALL_SECONDS}"));
        }
        if self.hud {
            return Err("--metal-hud applies to the embedded fixtures only".into());
        }
        Ok((
            self.max_steps.unwrap_or(usize::MAX),
            (!self.no_wall_limit).then_some(Duration::from_secs(wall)),
        ))
    }
}

/// Feed per-game file configuration into unset environment switches before
/// option parsing. The worker inherits what the supervisor set, so it is
/// skipped here to avoid resolving the game directory twice.
fn apply_userdata_configuration(args: &[OsString]) {
    if args.iter().any(|arg| arg == "--worker") {
        return;
    }
    let (mut executable, mut microsoft_game_config) = (None, None);
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--") => break,
            Some("--pe") if executable.is_none() => {
                executable = iter.next().map(PathBuf::from);
            }
            Some("--microsoft-game-config") if microsoft_game_config.is_none() => {
                microsoft_game_config = iter.next().map(PathBuf::from);
            }
            _ => {}
        }
    }
    let Some(executable) = executable else {
        return;
    };
    if let Err(error) =
        xenora::user_config::apply_run_configuration(&executable, microsoft_game_config.as_deref())
    {
        eprintln!("[userdata] configuration not applied: {error}");
    }
}

pub fn command(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    match (
        std::env::var_os("XENORA_XBCH_CACHE_DIR"),
        std::env::var_os("XENORA_XBCH_KEY_FILE"),
    ) {
        (None, None) => {}
        (Some(directory), Some(key)) => {
            if let Err(error) = xenora_loader::cci::inflate_cache::enable_from_key_file(
                std::path::Path::new(&directory),
                std::path::Path::new(&key),
            ) {
                eprintln!("shader cache configuration: {error}");
                return ExitCode::from(2);
            }
        }
        _ => {
            eprintln!("set XENORA_XBCH_CACHE_DIR and XENORA_XBCH_KEY_FILE together");
            return ExitCode::from(2);
        }
    }
    let args: Vec<OsString> = args.into_iter().collect();
    apply_userdata_configuration(&args);
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // An embedded fixture, given as it is, keeps its own path: its draw is
    // verified and its result is checked. Every other file, and any file
    // given explicit program options, runs as a program.
    let program = if options.worker {
        options.program
    } else {
        options.digest.is_some()
            || !options.arguments.is_empty()
            || !options.package.is_empty()
            || !options.modules.is_empty()
            || !options.com_inproc.is_empty()
            || !options.fixture_data.is_empty()
            || options.microsoft_game_config.is_some()
            || !options.environment.is_empty()
            || verify_fixture(&options.path).is_err()
    };
    let (steps, wall) = match options.limits(program) {
        Ok(limits) => limits,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Some(GuestExport::Worker { descriptor, .. }) = &options.export
        && let Err(error) =
            validate_endpoint(*descriptor, "guest export descriptor must be outside stdio")
    {
        eprintln!("run failed: cannot open guest file export channel: {error}");
        return ExitCode::from(FAILURE_CODE);
    }
    let reporter = if let Some(fd) = options.report_fd {
        // SAFETY: only the fresh worker process accepts this internal option.
        // It has not adopted any inherited non-stdio descriptors or started
        // threads, and from_inherited checks that the descriptor is open.
        match unsafe { Reporter::from_inherited(fd) } {
            Ok(reporter) => reporter,
            Err(error) => {
                eprintln!("run failed: cannot open startup diagnostic channel: {error}");
                return if program {
                    ExitCode::from(FAILURE_CODE)
                } else {
                    ExitCode::FAILURE
                };
            }
        }
    } else {
        Reporter::default()
    };
    let result = match (options.worker, program) {
        (true, true) => run_program(options, steps, wall, &reporter),
        (true, false) => run_worker(&options, steps, &reporter).map(|()| ExitCode::SUCCESS),
        (false, _) => launch_worker(&options, program, steps, wall),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            reporter.failed(FailurePhase::Worker, &error);
            eprintln!("run failed: {error}");
            if program {
                ExitCode::from(FAILURE_CODE)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn launch_worker(
    options: &Options,
    program: bool,
    steps: usize,
    wall: Option<Duration>,
) -> Result<ExitCode, Box<dyn Error>> {
    let started = Instant::now();
    // A program's worker stops itself at the deadline, after showing what the
    // program wrote. The supervisor steps in only if it does not.
    let limit = wall.map(|duration| {
        if program {
            duration + DEADLINE_GRACE
        } else {
            duration
        }
    });
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["run", "--experimental", "--worker"]);
    if program {
        // A program's own output is the run's output: no read-outs unless
        // they were asked for.
        command.arg("--program");
        command
            .arg("--max-mapped-image-bytes")
            .arg(options.mapped_image_budget.to_string());
        command
            .arg("--max-executable-bytes")
            .arg(options.executable_budget.to_string());
        if options.trace {
            command.arg("--trace");
        }
        if let Some(digest) = options.digest {
            command.arg("--sha256").arg(hex(digest));
        }
        if let Some(backend) = options.graphics_backend {
            command.arg("--graphics-backend").arg(backend.name());
        }
        if options.present_window {
            command.arg("--present-window");
        }
        if options.pixels {
            command.arg("--pixels");
        }
        if let Some(resolution) = options.resolution {
            command.arg("--resolution").arg(resolution.name());
        }
        if let Some(width) = options.width {
            command.arg("--width").arg(width.to_string());
        }
        if let Some(height) = options.height {
            command.arg("--height").arg(height.to_string());
        }
        if options.fullscreen {
            command.arg("--fullscreen");
        }
        if options.controller_from_cli {
            command.arg("--controller").arg(options.controller.name());
        }
        if options.metalfx_from_cli {
            command.arg("--metalfx").arg(options.metalfx.name());
        }
        command.arg("--gdk-runtime").arg(options.gdk_runtime.name());
        command
            .arg("--runtime-fixture")
            .arg(options.runtime_fixture.name());
        if options.refuse_private_runtime_exports {
            command.arg("--refuse-private-runtime-exports");
        }
        if options.private_runtime_exports {
            command.arg("--private-runtime-exports");
        }
    } else {
        command.args(["--trace", "--metal-hud"]);
    }
    if program {
        if let Some(duration) = wall {
            command
                .arg("--wall-seconds")
                .arg(duration.as_secs().to_string());
        } else {
            command.arg("--no-wall-limit");
        }
        if let Some(steps) = options.max_steps {
            command.arg("--max-steps").arg(steps.to_string());
        }
    } else {
        command.arg("--max-steps").arg(steps.to_string());
    }
    let collector = if options.startup_report {
        let (collector, fd) = Collector::attach(&mut command)?;
        command.arg("--startup-report-worker").arg(fd.to_string());
        Some(collector)
    } else {
        None
    };
    let staged_export = if let Some(GuestExport::Host {
        guest_path,
        destination,
    }) = &options.export
    {
        SupervisorExport::attach(&mut command, destination).map(|(export, fd)| {
            command
                .arg("--guest-file-export-worker")
                .arg(guest_path)
                .arg(fd.to_string());
            Some(export)
        })
    } else {
        Ok(None)
    };
    command.arg("--pe").arg(&options.path);
    if program {
        for module in &options.package {
            command.arg("--package").arg(module);
        }
        for module in &options.modules {
            let mut argument = OsString::from(&module.name);
            argument.push("=");
            argument.push(&module.path);
            command.arg(module.flag()).arg(argument);
        }
        for server in &options.com_inproc {
            command.arg("--com-inproc").arg(com_inproc_arg(server));
        }
        if let Some(config) = &options.microsoft_game_config {
            command.arg("--microsoft-game-config").arg(config);
        }
        for data in &options.fixture_data {
            let mut argument = OsString::from(&data.name);
            argument.push("=");
            argument.push(&data.path);
            command.arg("--fixture-data").arg(argument);
        }
        options.environment.forward(&mut command);
        command.arg("--").args(&options.arguments);
    }

    let launched = staged_export.and_then(|export| command.spawn().map(|child| (child, export)));
    // Release the supervisor's copies of the worker endpoints even if launch failed.
    drop(command);
    let (stopped, staged_export) = match launched {
        Ok((mut child, export)) => {
            let result = match limit {
                Some(duration) => wait_for_worker(child, started, duration),
                None => child.wait().map(Some),
            };
            (result, export)
        }
        Err(error) => (Err(error), None),
    };
    // Preserve the first trace record and terminal deadline diagnostic.
    if program
        && options.trace
        && matches!(
            &stopped,
            Ok(Some(status))
                if status.code().is_some_and(
                    |code| code != i32::from(DEADLINE_CODE)
                )
        )
    {
        eprintln!(
            "\ntrace session-config supervisor modules={} packages={}",
            options.modules.len(),
            options.package.len()
        );
    }
    let publication = match (&stopped, staged_export) {
        (Ok(Some(status)), Some(export)) if status.success() => export.publish(),
        _ => Ok(()),
    };
    // Emit after the worker's output has ended. The leading newline isolates
    // this record even when guest stderr ends with an unterminated line.
    if let Some(collector) = collector {
        let termination = match (&stopped, &publication) {
            (_, Err(error)) | (Err(error), _) => Termination::SupervisorError(error),
            (Ok(Some(status)), Ok(())) => Termination::Exited(*status),
            (Ok(None), Ok(())) => Termination::Deadline,
        };
        let report = collector.report(termination, program);
        // Keep the established startup record last: the native app validates
        // and consumes it as the final stderr record. The additive session
        // report is emitted immediately before it, from the same observations.
        eprintln!("xenora-session-compat {}", report.session_json());
        eprintln!("\nxenora-startup {}", report.json());
    }
    publication?;
    match stopped? {
        Some(status) => match status.code() {
            Some(code) => Ok(ExitCode::from(u8::try_from(code)?)),
            None => Err(format!("worker terminated: {status}").into()),
        },
        None if program => {
            eprintln!(
                "{}",
                deadline_message(wall.expect("only timed waits expire"))
            );
            Ok(ExitCode::from(DEADLINE_CODE))
        }
        None => Err("experimental worker exceeded its 15 second wall deadline".into()),
    }
}

fn wait_for_worker(
    mut child: Child,
    started: Instant,
    limit: Duration,
) -> std::io::Result<Option<ExitStatus>> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(10));
            }
            status => {
                let _ = child.kill();
                child.wait()?;
                status?;
                return Ok(None);
            }
        }
    }
}

fn open_regular(
    path: &Path,
    expected_len: Option<u64>,
    rejection: &'static str,
) -> Result<File, Box<dyn Error>> {
    let valid_metadata = |metadata: fs::Metadata| {
        metadata.is_file() && expected_len.is_none_or(|len| metadata.len() == len)
    };
    if !valid_metadata(fs::metadata(path)?) {
        return Err(rejection.into());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;

        // Darwin <sys/fcntl.h>. A path can be replaced with a FIFO after
        // the first check. A nonblocking open lets the descriptor check
        // refuse it without waiting for a writer.
        const O_NONBLOCK: i32 = 0x0004;
        options.custom_flags(O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !valid_metadata(file.metadata()?) {
        return Err(rejection.into());
    }
    Ok(file)
}

fn verify_fixture(path: &Path) -> Result<&'static [u8], Box<dyn Error>> {
    let rejection =
        "execution denied: input must match an embedded trusted PE fixture byte for byte";
    let file = open_regular(path, Some(FIXTURE.len() as u64), rejection)?;
    // Bound the read even if another process changes the file after opening.
    let mut bytes = Vec::with_capacity(FIXTURE.len() + 1);
    file.take(FIXTURE.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    [FIXTURE, SERVICES_FIXTURE]
        .into_iter()
        .find(|fixture| *fixture == bytes)
        .ok_or_else(|| rejection.into())
}

fn hex(digest: [u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 15)] as char);
    }
    out
}

fn deadline_message(wall: Duration) -> String {
    format!(
        "run failed: the program exceeded the {} second wall deadline",
        wall.as_secs()
    )
}

/// What a program's deadline needs: the state that holds its output, and the
/// lock the run takes before it writes that output itself.
type Finishing = (Arc<ServicesState>, Arc<Mutex<()>>);

/// Stop the process at the wall deadline. For a program, what it had written
/// is shown first. The supervisor also enforces the deadline; the worker
/// keeps its own in case it is invoked directly.
fn start_deadline(
    wall: Duration,
    program: Option<Finishing>,
    reporter: Reporter,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("xenora-deadline".into())
        .spawn(move || {
            std::thread::sleep(wall);
            if let Some((state, finishing)) = program {
                // A run that has ended holds this lock while it writes its
                // own output and exits; then this waits and writes nothing.
                let _turn = finishing.lock();
                reporter.deadline();
                let mut stdout = std::io::stdout().lock();
                let _ = stdout.write_all(&state.standard_output());
                let _ = stdout.flush();
                let _ = std::io::stderr().write_all(&state.standard_error());
                eprintln!("{}", deadline_message(wall));
            } else {
                reporter.deadline();
            }
            std::process::exit(i32::from(DEADLINE_CODE));
        })
        .map(drop)
}

/// Read a program. If the user gave a SHA-256, the file is admitted only when
/// its bytes have it; the bytes that were hashed are the bytes that run, so a
/// change to the file afterwards cannot matter.
///
/// The snapshot is bounded even if the file grows after its metadata is read.
fn read_program(
    path: &Path,
    digest: Option<[u8; 32]>,
    budget: u64,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut file = open_regular(
        path,
        None,
        "execution denied: a program must be a regular file",
    )?;
    if file.metadata()?.len() > budget {
        return Err(
            format!("execution denied: executable exceeds the {budget} byte budget").into(),
        );
    }
    let bytes = read_program_snapshot(&mut file, budget)?;
    if let Some(expected) = digest
        && Sha256::digest(&bytes).as_slice() != expected
    {
        return Err("execution denied: the file's SHA-256 is not the one given".into());
    }
    Ok(bytes)
}

fn read_program_snapshot(file: &mut impl Read, budget: u64) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        let next = (bytes.len() as u64)
            .checked_add(n as u64)
            .ok_or("execution denied: executable size overflow")?;
        if next > budget {
            return Err(
                format!("execution denied: executable exceeds the {budget} byte budget").into(),
            );
        }
        // Grow geometrically (capped at the budget) instead of reserving
        // exactly one chunk at a time, which reallocates and recopies the
        // whole snapshot on every chunk.
        let needed = bytes.len() + n;
        if bytes.capacity() < needed {
            let budget_usize = usize::try_from(budget).unwrap_or(usize::MAX);
            let target = bytes
                .len()
                .saturating_mul(2)
                .max(needed)
                .min(budget_usize.max(needed));
            bytes
                .try_reserve_exact(target - bytes.len())
                .map_err(|_| "execution denied: cannot allocate executable snapshot")?;
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
    Ok(bytes)
}

fn check_module_counts(options: &Options) -> Result<(), Box<dyn Error>> {
    let max_companions = MAX_PACKAGE_MODULES - 1;
    if options.package.len() > max_companions {
        return Err(format!("--package accepts at most {max_companions} companions").into());
    }
    if options.modules.len() > MAX_PROVISIONED_MODULES {
        return Err(format!(
            "--module accepts at most {MAX_PROVISIONED_MODULES} provisioned modules"
        )
        .into());
    }
    Ok(())
}

struct ModuleSnapshots {
    companions: Vec<(String, Vec<u8>)>,
    provisioned: ProvisionedModuleStore,
}

/// Modules Xenora itself provides as host services, so a same-named file
/// beside the executable is never auto-loaded as a title package module.
/// Title-provided DLLs with no host service (the measured shape is the
/// title's own `Bink2Scarlett.dll` movie decoder) are auto-detected.
///
/// This name list is only the first host-provided test. Auto-discovery also
/// consults the service registry: when the registry resolves every symbol
/// observed for a module, the host serves that module and no same-named
/// title file is admitted (see `auto_package_paths`). Package-first binding
/// precedence is unaffected for modules that are admitted, whether
/// explicitly or by discovery.
fn host_provided_module(module: &str) -> bool {
    let name = module.to_ascii_lowercase();
    const EXACT: [&str; 24] = [
        "kernel32.dll",
        "kernelbase.dll",
        "advapi32.dll",
        "user32.dll",
        "gdi32.dll",
        "ucrtbase.dll",
        "msvcrt.dll",
        "dxgi.dll",
        "d3d12.dll",
        "gameinput.dll",
        "chad.dll",
        "xapu.dll",
        "acphal.dll",
        "xmem.dll",
        "xg_xs.dll",
        "xcrdapi.dll",
        "xgameruntime.dll",
        "mfplat.dll",
        "mfreadwrite.dll",
        "libhttpclient.gdk.dll",
        "xcurl.dll",
        "xboxbvhbuilder.dll",
        "concrt140.dll",
        "vccorlib140.dll",
    ];
    EXACT.contains(&name.as_str())
        || name.starts_with("api-ms-")
        || name.starts_with("ext-ms-")
        || name.starts_with("msvcp140")
        || name.starts_with("vcruntime140")
        || name.starts_with("vcomp140")
        || name.starts_with("amd_fidelityfx")
}

/// One imported symbol as `(module spelling, name)`, from either the
/// ordinary or the delay-load table of an image.
type ImportRef = (String, xenora_loader::import_table::ImportName);

/// RVA and size of the delay-load directory (data directory 13), if the
/// image declares one. Mirrors `find_import_directory` for directory 1.
fn find_delay_directory(bytes: &[u8]) -> Option<(u32, u32)> {
    let field = |offset: usize, len: usize| bytes.get(offset..offset.checked_add(len)?);
    let u32_at = |offset| Some(u32::from_le_bytes(field(offset, 4)?.try_into().ok()?));
    let coff = (u32_at(0x3C)? as usize).checked_add(4)?;
    let optional = coff.checked_add(20)?;
    let optional_len = u16::from_le_bytes(field(coff + 16, 2)?.try_into().ok()?);
    // The delay-load directory is data directory 13, at offset 216. It
    // exists only when NumberOfRvaAndSizes covers it.
    if optional_len < 224 || u32_at(optional.checked_add(108)?)? <= 13 {
        return None;
    }
    let rva = u32_at(optional.checked_add(216)?)?;
    let size = u32_at(optional.checked_add(220)?)?;
    (rva != 0).then_some((rva, size))
}

/// Every import reference of one image: ordinary imports first, then
/// delay-load imports, each in table order. Parse errors keep the entries
/// read before them, matching the existing best-effort discovery rule.
fn image_import_entries(pe: &ParsedPe, bytes: &[u8]) -> Vec<ImportRef> {
    let mut entries = Vec::new();
    if let Some((rva, size)) = xenora_loader::imports::find_import_directory(bytes) {
        let (ordinary, _) = xenora_loader::import_table::parse_imports(bytes, rva, size, |rva| {
            pe.rva_to_file_offset(rva)
        });
        entries.extend(ordinary.into_iter().map(|entry| (entry.module, entry.name)));
    }
    if let Some((rva, size)) = find_delay_directory(bytes) {
        let (delayed, _) =
            xenora_loader::import_table::parse_delay_imports(bytes, rva, size, |rva| {
                pe.rva_to_file_offset(rva)
            });
        entries.extend(delayed.into_iter().map(|entry| (entry.module, entry.name)));
    }
    entries
}

/// Read and scan one candidate image for its own import references. Any
/// failure (not a regular file, over budget, not a PE32+) yields `None`.
fn scan_image_entries(path: &Path, budget: u64) -> Option<Vec<ImportRef>> {
    let bytes = read_program(path, None, budget).ok()?;
    let pe = ParsedPe::parse(&bytes).ok()?;
    Some(image_import_entries(&pe, &bytes))
}

/// A module reference that may name one file beside the executable: a plain
/// logical file name only. Path separators, drive components (`:`), `.` /
/// `..` and leading-dot names are rejected, as are overlong, trailing-dot
/// or non-printable names, so joining the result to the title directory
/// can never escape it. Returns the name with its spelling preserved.
fn sanitized_auto_module(module: &str) -> Option<String> {
    if module.is_empty()
        || module.len() > xenora_loader::module_graph::MAX_PACKAGE_FILE_NAME_LEN
        || module == "."
        || module == ".."
        || module.starts_with('.')
        || module.ends_with('.')
        || module.ends_with(' ')
        || module.contains('/')
        || module.contains('\\')
        || module.contains(':')
        || !module
            .bytes()
            .all(|byte| byte.is_ascii_graphic() || byte == b' ')
    {
        return None;
    }
    Some(module.to_owned())
}

/// Canonical identity of a module reference, mirroring the loader graph's
/// normalization: ASCII case folded, one trailing dot removed (suppressing
/// the extension), otherwise `.dll` appended when the name has no dot.
fn auto_module_key(module: &str) -> String {
    let mut key = module.to_ascii_lowercase();
    if key.ends_with('.') {
        key.pop();
    } else if !key.contains('.') {
        key.push_str(".dll");
    }
    key
}

/// `candidate` for `module` beside the executable, admitted only when its
/// canonical path stays inside the canonical title directory and is a
/// regular file. A symlink escaping the title directory is rejected.
fn contained_auto_candidate(dir: &Path, canonical_dir: &Path, module: &str) -> Option<PathBuf> {
    let candidate = dir.join(module);
    let canonical = fs::canonicalize(&candidate).ok()?;
    (canonical.starts_with(canonical_dir) && canonical.is_file()).then_some(candidate)
}

/// Pure transitive discovery walk over in-memory import lists.
///
/// `root_entries` are the program's ordinary then delay-load references.
/// `fetch(spelling)` returns one module's own references (ordinary then
/// delay-load), or `None` when it cannot be read or parsed; it is called
/// at most once per module. `explicit` holds normalized identities already
/// admitted by the caller (`--package` companions and provisioned
/// modules): they are scanned through, so their own title dependencies are
/// still discovered, but never returned. `is_served(module, observed)`
/// reports that the host service registry resolves every symbol observed
/// for a module; such modules are neither returned nor traversed through.
///
/// Returns the first-seen spelling of each discovered module in
/// dependencies-first (post-order) sequence: a module always follows the
/// discovered modules it references. Cycles emit each module once.
fn auto_package_walk<F, S>(
    root_entries: &[ImportRef],
    program_name: &str,
    explicit: &BTreeSet<String>,
    fetch: &mut F,
    is_served: &S,
) -> Vec<String>
where
    F: FnMut(&str) -> Option<Vec<ImportRef>>,
    S: Fn(&str, &[ImportRef]) -> bool,
{
    let program_key = auto_module_key(program_name);
    let mut spelling: BTreeMap<String, String> = BTreeMap::new();
    let mut observed: BTreeMap<String, Vec<ImportRef>> = BTreeMap::new();
    let mut fetched: BTreeSet<String> = BTreeSet::new();
    let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    // Breadth-first scanning jobs: (consumer identity, that image's refs).
    let mut jobs: VecDeque<(String, Vec<ImportRef>)> =
        VecDeque::from([(program_key.clone(), root_entries.to_vec())]);

    while let Some((consumer, entries)) = jobs.pop_front() {
        for (module, name) in &entries {
            let Some(clean) = sanitized_auto_module(module) else {
                continue;
            };
            let key = auto_module_key(&clean);
            spelling.entry(key.clone()).or_insert_with(|| clean);
            let seen_names = observed.entry(key.clone()).or_default();
            if !seen_names.iter().any(|(_, prior)| prior == name) {
                seen_names.push((module.clone(), name.clone()));
            }
            let deps = edges.entry(consumer.clone()).or_default();
            if !deps.contains(&key) {
                deps.push(key.clone());
            }
            if key == program_key || !seen.insert(key.clone()) {
                continue;
            }
            // Host-provided names are never scanned or admitted unless the
            // caller already admitted the module explicitly. The scan
            // budget keeps hostile import lists finite.
            if (!explicit.contains(&key) && host_provided_module(&key))
                || seen.len() > MAX_PACKAGE_MODULES
            {
                continue;
            }
            if let Some(scanned) = fetch(&spelling[&key]) {
                fetched.insert(key.clone());
                jobs.push_back((key, scanned));
            }
        }
    }

    let included = |key: &str| {
        fetched.contains(key)
            && !explicit.contains(key)
            && key != program_key
            && !host_provided_module(key)
            && !is_served(&spelling[key], &observed[key])
    };

    // Iterative post-order from the program's references, traversing
    // through admitted (explicit) modules but not through excluded ones.
    let mut order = Vec::new();
    let mut state: BTreeMap<String, u8> = BTreeMap::new();
    let mut stack: Vec<(String, bool)> = Vec::new();
    if let Some(roots) = edges.get(&program_key) {
        for dep in roots.iter().rev() {
            if included(dep) || explicit.contains(dep) {
                stack.push((dep.clone(), false));
            }
        }
    }
    while let Some((key, expanded)) = stack.pop() {
        if expanded {
            state.insert(key.clone(), 2);
            if included(&key) {
                order.push(spelling[&key].clone());
            }
            continue;
        }
        if state.contains_key(&key) {
            continue;
        }
        state.insert(key.clone(), 1);
        stack.push((key.clone(), true));
        if let Some(deps) = edges.get(&key) {
            for dep in deps.iter().rev() {
                if (included(dep) || explicit.contains(dep)) && !state.contains_key(dep) {
                    stack.push((dep.clone(), false));
                }
            }
        }
    }
    order
}

/// Title DLLs sitting beside the executable that the exe imports or
/// delay-loads and Xenora does not provide as a host service are loaded as
/// package modules automatically (the reference emulator's title-DLL rule),
/// so `--package` is never needed for them. Discovery is transitive: each
/// discovered DLL's own ordinary and delay-load imports are scanned the
/// same way, dependencies first, and only sanitized names contained in the
/// title directory are admitted. A module is host-served when it is on the
/// `host_provided_module` list or when `imports` resolves every symbol
/// observed for it; already-admitted `--package` and `--module` images are
/// scanned through but never duplicated. `XENORA_NO_AUTO_PACKAGE=1`
/// disables detection. Parse failures simply yield no auto modules.
fn auto_package_paths(
    options: &Options,
    pe: &ParsedPe,
    bytes: &[u8],
    program_name: &str,
    imports: &ImportRegistry,
) -> Vec<PathBuf> {
    if std::env::var_os("XENORA_NO_AUTO_PACKAGE").is_some_and(|v| v == "1") {
        return Vec::new();
    }
    let Some(dir) = options.path.parent() else {
        return Vec::new();
    };
    let root_entries = image_import_entries(pe, bytes);
    if root_entries.is_empty() {
        return Vec::new();
    }
    // Images the caller already admitted, by normalized identity. Their
    // paths are scanned through during discovery but they are never
    // returned again (which would duplicate the admission and shadow a
    // provisioned image with a same-named title file).
    let mut admitted: BTreeMap<String, PathBuf> = BTreeMap::new();
    for path in &options.package {
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            admitted.insert(auto_module_key(name), path.clone());
        }
    }
    for module in &options.modules {
        admitted.insert(auto_module_key(&module.name), module.path.clone());
    }
    let explicit: BTreeSet<String> = admitted.keys().cloned().collect();
    let canonical_dir = fs::canonicalize(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    })
    .ok();
    let budget = options.executable_budget;
    let mut fetch = |spelling: &str| -> Option<Vec<ImportRef>> {
        if let Some(path) = admitted.get(&auto_module_key(spelling)) {
            return scan_image_entries(path, budget);
        }
        let candidate = contained_auto_candidate(dir, canonical_dir.as_ref()?, spelling)?;
        scan_image_entries(&candidate, budget)
    };
    // The registry is reachable here (standard services are registered
    // before package admission), so a module it fully serves needs no
    // title file. There is no module-level serves query; resolving each
    // observed symbol is the per-symbol equivalent.
    let is_served = |module: &str, entries: &[ImportRef]| {
        // Package-preferred modules (mirrors loader
        // `PACKAGE_PREFERRED_MODULES` in module_store.rs): Xenora
        // registers only a fallback fixture for the title's real DLL,
        // so a fully-served registry must not suppress admitting the
        // real file beside the executable.
        if module.eq_ignore_ascii_case("bink2scarlett.dll") {
            return false;
        }
        !entries.is_empty()
            && entries
                .iter()
                .all(|(module, name)| imports.resolve(module, name).is_some())
    };
    let names = auto_package_walk(
        &root_entries,
        program_name,
        &explicit,
        &mut fetch,
        &is_served,
    );
    let mut found = Vec::with_capacity(names.len());
    for module in names {
        let candidate = dir.join(&module);
        if options.trace {
            eprintln!(
                "trace auto package module {module} from {}",
                candidate.display()
            );
        }
        found.push(candidate);
    }
    found
}

fn read_modules(
    options: &Options,
    program_name: &str,
    imports: &ImportRegistry,
    package_paths: &[PathBuf],
) -> Result<ModuleSnapshots, Box<dyn Error>> {
    let mut names = BTreeSet::from([program_name.to_ascii_lowercase()]);
    let mut companions = Vec::with_capacity(package_paths.len());
    for path in package_paths {
        let file_name = path
            .file_name()
            .and_then(|file_name| file_name.to_str())
            .ok_or("a package module's file name must be UTF-8")?;
        if !names.insert(file_name.to_ascii_lowercase()) {
            return Err(format!("package module {file_name:?} is named more than once").into());
        }
        companions.push((file_name.to_owned(), Vec::new()));
    }

    // Provisioning retains the snapshots for later runtime lookup.
    let mut provisioned = ProvisionedModuleStore::new();
    for module in &options.modules {
        if !names.insert(module.name.to_ascii_lowercase()) {
            return Err(format!(
                "module name {:?} collides with the program or another admitted image",
                module.name
            )
            .into());
        }
        let limit = options
            .executable_budget
            .min(provisioned.remaining_budget());
        let bytes = read_program(&module.path, None, limit)?;
        if module.runtime_image {
            provisioned.insert_runtime_image(module.name.clone(), bytes, imports)?;
        } else if module.system_fixture {
            provisioned.insert_system_fixture(module.name.clone(), bytes, imports)?;
        } else {
            provisioned.insert(module.name.clone(), bytes, imports)?;
        }
    }

    // Explicit companions use the same raw-snapshot budget as the provisioned store.
    let mut remaining = MAX_PROVISIONED_TOTAL_BYTES;
    for (path, (_, bytes)) in package_paths.iter().zip(&mut companions) {
        *bytes = read_program(path, None, options.executable_budget.min(remaining))?;
        remaining -= bytes.len() as u64;
    }
    Ok(ModuleSnapshots {
        companions,
        provisioned,
    })
}

/// The host exit code for a guest exit status. A host exit code has eight
/// bits and a guest status thirty-two: the low eight are kept, except that a
/// status other than zero never becomes zero.
fn host_exit_code(status: u32) -> u8 {
    match status.to_le_bytes()[0] {
        0 if status != 0 => 1,
        low => low,
    }
}

/// The most the guest's standard input holds, in bytes. Documented in
/// docs/ as the deterministic-input limit of `xenora run`.
pub(crate) const MAX_STANDARD_INPUT: usize = 1 << 20;

/// Run a file as a program: no embedded snapshot, no fixture draw service
/// and no expected result. Its arguments, output and exit status are its own.
fn run_program(
    options: Options,
    steps: usize,
    wall: Option<Duration>,
    reporter: &Reporter,
) -> Result<ExitCode, Box<dyn Error>> {
    if options.present_window {
        let reporter = reporter.clone();
        let config = options.presentation_config();
        // Created here, before the window loop exists, because the window
        // loop (main thread) and the guest worker both need it: the poll
        // thread fills it inside run_program_inner, and in keyboard mode
        // the window loop drains its synthetic key edges.
        let controller_shared = options
            .controller
            .requested()
            .then(|| Arc::new(controller_input::SharedState::new()));
        let controller_inner = controller_shared.clone();
        return crate::present_window::run_with_window_config_and_texture_observer(
            config,
            controller_shared,
            move |observer, texture_observer, _stop| {
                run_program_inner(
                    &options,
                    steps,
                    wall,
                    &reporter,
                    Some(observer),
                    Some(texture_observer),
                    controller_inner,
                )
                .map_err(|error| error.to_string())
            },
        );
    }
    if options.pixels {
        // Mirror the xenora-pe-session line protocol
        // (crates/cli/src/bin/xenora-pe-session/host_output.rs) on stdout:
        // one flushed line per presented frame, with the RGBA bytes as hex.
        // Reused across frames: the previous form issued two write_all
        // syscalls per pixel byte. The emitted line is byte-identical.
        let scratch = Arc::new(Mutex::new(Vec::<u8>::new()));
        let observer: graphics::WindowFrameObserver = Arc::new(
            move |rgba: &[u8], width: usize, height: usize, sequence: u64| {
                let digest = Sha256::digest(rgba);
                let mut buf = scratch.lock().unwrap_or_else(|poison| poison.into_inner());
                buf.clear();
                let _ = write!(
                    &mut buf,
                    "frame {sequence} width={width} height={height} sha256={digest:x} rgba="
                );
                const HEX: &[u8; 16] = b"0123456789abcdef";
                if let Some(extra) = rgba.len().checked_mul(2) {
                    buf.reserve(extra);
                }
                for byte in rgba {
                    buf.push(HEX[usize::from(byte >> 4)]);
                    buf.push(HEX[usize::from(byte & 15)]);
                }
                buf.push(b'\n');
                let mut stdout = std::io::stdout().lock();
                let _ = stdout.write_all(&buf);
                let _ = stdout.flush();
            },
        );
        return run_program_inner(&options, steps, wall, reporter, Some(observer), None, None);
    }
    run_program_inner(&options, steps, wall, reporter, None, None, None)
}

impl Options {
    fn presentation_config(&self) -> graphics::PresentationConfig {
        let resolution = if let Some(preset) = self.resolution {
            xenora_metal::PresentationResolution::Preset(preset)
        } else if let (Some(width), Some(height)) = (self.width, self.height) {
            xenora_metal::PresentationResolution::Custom { width, height }
        } else {
            xenora_metal::PresentationResolution::default()
        };
        // Measuring-run default: a render scale < 1.0 only pays off with
        // an upscale scaler, so engage spatial unless the user opted
        // out explicitly (--metalfx off / temporal / interpolation and
        // $XENORA_METALFX non-off values are untouched).
        let metalfx = if !self.metalfx_from_cli && self.metalfx == MetalFxMode::Off {
            match graphics::render_scale_from_env() {
                Some(scale) => {
                    eprintln!(
                        "[metalfx] spatial scaling auto-enabled for the measuring run: \
                         XENORA_RENDER_SCALE={scale} (<1.0) with no explicit --metalfx; \
                         pass --metalfx off to opt out"
                    );
                    MetalFxMode::Spatial
                }
                None => self.metalfx,
            }
        } else {
            self.metalfx
        };
        graphics::PresentationConfig {
            resolution,
            fullscreen: self.fullscreen,
            explicit_output_resolution: self.resolution.is_some() || self.width.is_some(),
            metalfx,
        }
    }
}

fn run_program_inner(
    options: &Options,
    steps: usize,
    wall: Option<Duration>,
    reporter: &Reporter,
    window_observer: Option<graphics::WindowFrameObserver>,
    window_texture_observer: Option<graphics::WindowTextureFrameObserver>,
    controller_shared: Option<Arc<controller_input::SharedState>>,
) -> Result<ExitCode, Box<dyn Error>> {
    check_module_counts(options)
        .inspect_err(|error| reporter.failed(FailurePhase::Admission, error))?;
    let guest_export = if let Some(GuestExport::Worker {
        guest_path,
        descriptor,
    }) = &options.export
    {
        // SAFETY: the fresh worker owns the inherited non-stdio descriptor.
        // The options parser keeps it distinct from the startup report socket.
        let stage = unsafe { export::from_inherited(*descriptor) }?;
        Some((guest_path.as_str(), stage))
    } else {
        None
    };
    let state = Arc::new(ServicesState::new(Arc::new(ScaledClock::system_from_env())));
    // Controller polling on its own thread; the RAII handle joins it
    // on every exit path of this function. Present unless a physical
    // mode was requested (limits() already requires --present-window
    // then, so a shared state exists on exactly those runs) or a
    // scripted-input env var is set: `XENORA_KEYS` /
    // `XENORA_KEYS_FILE` / `XENORA_SYNTH_START_PRESS=1` start the
    // thread in Off scripted-only mode even headless, publishing
    // slot 0 with no physical input. Plain `--controller off` with
    // no script envs set still starts no thread.
    let _controller_poll = options
        .controller
        .poll_requested(controller_input::scripted_input_requested_from_env())
        .then(|| {
            let shared = controller_shared
                .clone()
                .unwrap_or_else(|| Arc::new(controller_input::SharedState::new()));
            controller_input::start(Arc::downgrade(&state), shared, options.controller)
        });
    let finishing = Arc::new(Mutex::new(()));
    if let Some(duration) = wall {
        start_deadline(
            duration,
            Some((Arc::clone(&state), Arc::clone(&finishing))),
            reporter.clone(),
        )?;
    }
    let bytes = read_program(&options.path, options.digest, options.executable_budget)
        .inspect_err(|error| reporter.failed(FailurePhase::Admission, error))?;
    // Leave parse errors to startup so they retain their existing failure
    // phase. A recognized DLL must never reach its initializer.
    let parsed_pe = ParsedPe::parse(&bytes).ok();
    if parsed_pe.as_ref().is_some_and(|image| image.is_dll()) {
        let error = "execution denied: program root must be a PE executable";
        reporter.failed(FailurePhase::Admission, error);
        return Err(error.into());
    }
    let name = options
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("the program's file name must be UTF-8")?;
    if options.trace {
        let policy = if options.digest.is_some() {
            "sha256"
        } else {
            "any"
        };
        let step_limit = options
            .max_steps
            .map_or_else(|| "none".to_owned(), |steps| steps.to_string());
        eprintln!(
            "trace program={name} policy={policy} entry_step_limit={step_limit} wall_limit_ms={}",
            wall.map_or_else(|| "none".to_owned(), |limit| limit.as_millis().to_string())
        );
    }
    // argv[0] is the full program path as invoked, matching what a real
    // Windows loader puts there; guest code deriving its package directory
    // from argv[0] must not see a bare file name.
    let argv0 = options.path.to_string_lossy().into_owned();
    let mut arguments = vec![argv0.as_str()];
    arguments.extend(options.arguments.iter().map(String::as_str));
    state.set_program_arguments(&arguments)?;
    options
        .environment
        .install(&state)
        .inspect_err(|error| reporter.failed(FailurePhase::Admission, error))?;
    install_fixture_data(options, &state)
        .inspect_err(|error| reporter.failed(FailurePhase::Admission, error))?;
    install_asset_snapshot(&state)
        .inspect_err(|error| reporter.failed(FailurePhase::Admission, error))?;
    install_asset_streams(&state)
        .inspect_err(|error| reporter.failed(FailurePhase::Admission, error))?;
    log_phase_footprint("rpf-admission");
    if let Some(config) = &options.microsoft_game_config {
        let mut file = open_regular(config, None, "MicrosoftGame.config must be a regular file")?;
        let bytes = read_program_snapshot(&mut file, microsoft_game_config::MAX_BYTES as u64)?;
        let manifest = microsoft_game_config::validate(&bytes, name)?;
        // Do not overwrite a separately supplied fixture-data snapshot.
        if options
            .fixture_data
            .iter()
            .any(|entry| entry.name == "microsoftgame.config")
        {
            return Err("MicrosoftGame.config supplied twice".into());
        }
        state.provision_fixture_data("microsoftgame.config", &bytes)?;
        if options.trace {
            eprintln!(
                "[microsoft-game-config] validated executable={} target={} bytes={} identity=unverified",
                manifest.executable,
                manifest.target.as_deref().unwrap_or("unspecified"),
                bytes.len()
            );
        }
    }
    // The image stays available to the guest itself: a `_spawnve` of the
    // program's own path loads the child from these bytes, not the host disk.
    state.set_spawn_image(name, &bytes);
    // The guest's standard input is the worker's own, read in full before
    // the program starts so that a run stays deterministic. A terminal means
    // no input. Oversized input is rejected before guest execution.
    let input = if std::io::stdin().is_terminal() {
        Vec::new()
    } else {
        let mut bytes = Vec::new();
        std::io::stdin()
            .take((MAX_STANDARD_INPUT + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_STANDARD_INPUT {
            return Err(format!(
                "the standard input exceeds the {MAX_STANDARD_INPUT} byte limit; feed it less, as a run must stay deterministic"
            )
            .into());
        }
        bytes
    };
    state.set_standard_input(&input);
    let mut imports = ImportRegistry::new();
    let mut private_runtime = None;
    if options.gdk_runtime == xenora_loader::services::gaming_runtime::RuntimeBackend::Synthetic {
        if options.runtime_fixture
            == xenora_loader::services::gaming_runtime::RuntimeFixture::Diagnostics
        {
            xenora_loader::services::gaming_runtime::provider::install_runtime_diagnostics_provider(
                &mut imports,
                &state,
            )?;
        }
        xenora_loader::services::gaming_runtime::select_runtime_backend(
            &mut imports,
            Arc::clone(&state),
            &ProvisionedModuleStore::new(),
            options.gdk_runtime,
        )?;
        if options.refuse_private_runtime_exports {
            xenora_loader::services::gaming_runtime::register_refusing_runtime_exports(
                &mut imports,
            )?;
        }
        if options.private_runtime_exports {
            // The six names must exist before the standard services snapshot
            // the synthetic runtime module's export table.
            private_runtime = Some(
                xenora_loader::services::gaming_runtime::private_api::
                    register_private_runtime_exports(&mut imports, &state)?,
            );
        }
    }
    register_standard_services(&mut imports, Arc::clone(&state));
    if let Some(private) = private_runtime {
        // Interface slots forward to the named exports registered above.
        private.bind_interface_slots(&mut imports)?;
    }

    // Explicit --package modules plus title DLLs auto-detected beside the
    // executable (see auto_package_paths). The registry already holds the
    // standard services at this point, so discovery can consult it.
    let mut package_paths = options.package.clone();
    if let Some(pe) = &parsed_pe {
        package_paths.extend(auto_package_paths(options, pe, &bytes, name, &imports));
    }
    let ModuleSnapshots {
        companions,
        provisioned,
    } = read_modules(options, name, &imports, &package_paths)
        .inspect_err(|error| reporter.failed(FailurePhase::Admission, error))?;
    let packaged_runtime = companions
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("xgameruntime.dll"));
    if let Some((_, bytes)) = packaged_runtime {
        if options.gdk_runtime
            != xenora_loader::services::gaming_runtime::RuntimeBackend::ProvisionedImage
        {
            return Err("a packaged Gaming Runtime requires --gdk-runtime image".into());
        }
        // Reuse the runtime-image admission rule for a statically imported
        // package DLL; the temporary store is discarded after identity check.
        let mut identity = ProvisionedModuleStore::new();
        identity.insert_runtime_image("xgameruntime.dll".to_owned(), bytes.clone(), &imports)?;
    } else {
        xenora_loader::services::gaming_runtime::select_runtime_backend(
            &mut imports,
            Arc::clone(&state),
            &provisioned,
            options.gdk_runtime,
        )
        .inspect_err(|error| reporter.failed(FailurePhase::Admission, error))?;
    }
    // Each configured class must name an explicitly admitted image, never an
    // implicit host DLL. Provisioned modules must still be loaded by the guest.
    for server in &options.com_inproc {
        let admitted = companions
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(&server.module))
            || options
                .modules
                .iter()
                .any(|m| m.name.eq_ignore_ascii_case(&server.module));
        if !admitted {
            let error = format!(
                "--com-inproc module {:?} must be admitted via --package or --module",
                server.module
            );
            reporter.failed(FailurePhase::Admission, &error);
            return Err(error.into());
        }
    }
    if !options.com_inproc.is_empty() {
        if !xenora_loader::services::com_provider::register_guest_inproc_modules(
            &mut imports,
            &state,
            &options.com_inproc,
        ) {
            return Err("could not register explicit in-process COM mappings".into());
        }
        if options.trace {
            eprintln!("trace com-inproc-configured={}", options.com_inproc.len());
        }
    }
    // One startup line naming the sampled XAudio2 tracing state, so a
    // live run log proves whether `XENORA_XAUDIO2_LOG=1` reached this
    // worker (host env is inherited by the spawned worker). The output
    // rate is the fixed 48 kHz of `xenora_audio::SAMPLE_RATE` /
    // `xenora_xaudio2::mixer::OUTPUT_RATE`.
    eprintln!(
        "[xaudio2] startup log_enabled={} output_sample_rate=48000 env=XENORA_XAUDIO2_LOG",
        std::env::var("XENORA_XAUDIO2_LOG").as_deref() == Ok("1")
    );
    if options.trace {
        eprintln!(
            "trace session-config worker modules={} packages={} admitted={}",
            options.modules.len(),
            options.package.len(),
            provisioned.len()
        );
        eprintln!(
            "trace provisioned-modules={} store-bytes={}",
            provisioned.len(),
            provisioned.total_bytes()
        );
    }
    state.set_provisioned_modules(provisioned);

    // Phoenix XXXV: explicitly opt-in replay of a reference COM observation.
    // This is a diagnostic experiment, not a verified service policy, and
    // never enabled by default. The two method meanings remain unknown.
    let _phoenix_reference_owner = match std::env::var("XENORA_EXPERIMENTAL_TELEMETRY_REFERENCE") {
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(format!("invalid reference configuration: {error}").into()),
        Ok(raw) => {
            if options.gdk_runtime
                != xenora_loader::services::gaming_runtime::RuntimeBackend::ProvisionedImage
            {
                return Err("COM reference experiment requires --gdk-runtime image".into());
            }
            let (a, b) = raw
                .split_once(',')
                .ok_or("expected two signed bytes: SLOT3,SLOT4")?;
            let a: i8 = a.parse()?;
            let b: i8 = b.parse()?;
            // Windows GUID byte order. Only the observed class/interface is admitted.
            let clsid = [
                0xda, 0x66, 0x43, 0x83, 0x43, 0x2d, 0xe3, 0x4f, 0x8d, 0xcd, 0x42, 0xff, 0x22, 0x74,
                0xbd, 0x0d,
            ];
            let iid = [
                0xb3, 0xee, 0xad, 0xd8, 0x06, 0x9e, 0x68, 0x45, 0xa6, 0x34, 0xd5, 0xe8, 0xdd, 0x18,
                0x43, 0xee,
            ];
            let proxy = [
                0x5c, 0x35, 0x7f, 0xe5, 0x15, 0x77, 0xa6, 0x4b, 0x8d, 0x4a, 0x43, 0xf4, 0x91, 0x25,
                0x5a, 0xdf,
            ];
            let owner = xenora_loader::services::com_local_server::install_byte_pair_server(
                &mut imports,
                &state,
                clsid,
                iid,
                proxy,
                xenora_loader::com_rpc::RpcTransportConfig::default(),
                move |slot| {
                    let value = match slot {
                        3 => a,
                        4 => b,
                        _ => return Err(0x8000_4001u32 as i32),
                    };
                    eprintln!("[phoenix-com-reference] slot={slot} replayed-byte={value}");
                    Ok(value)
                },
            )?;
            eprintln!(
                "[phoenix-com-reference] enabled observation replay; slot3={a} slot4={b}; local IPC only; semantics unverified"
            );
            Some(owner)
        }
    };

    let presentation_config = options.presentation_config();
    let presentation_stats = Arc::new(Mutex::new(None));
    let mut binary_archive_session = None;
    if let Some(graphics::Backend::Metal) = options.graphics_backend {
        // Both observers are passed on the present-window path: the
        // texture observer carries a matching retained target with
        // zero CPU copies, and the pixel observer remains the
        // fallback for every present the producer cannot supply a
        // matching texture for (see `present_route` in
        // runner_graphics.rs). The --pixels and headless paths pass
        // no texture observer, so they are unchanged. Keeping the
        // pixel observer installed also leaves `synchronous_fences`
        // false exactly as the pixel-only window path already had
        // it -- installing the texture observer adds no fence flip.
        binary_archive_session = graphics::install_metal_with_archive_session_and_texture_observer(
            &state,
            None,
            window_observer,
            window_texture_observer,
            presentation_config,
            Some(Arc::clone(&presentation_stats)),
        )
        .inspect_err(|error| reporter.failed(FailurePhase::Startup, error))?;
        // Finish the archive session before propagating: a bare `?` here
        // would skip the stats/summary line (the Drop backstop still
        // saves the archives, but prints neither).
        if let Err(error) = graphics::install_phoenix_fixture_dxil(&state, &bytes) {
            reporter.failed(FailurePhase::Startup, &error);
            if let Some(binary_archive_session) = &binary_archive_session {
                binary_archive_session.finish();
            }
            return Err(error);
        }
    }

    let phoenix_window_capture = phoenix_window_capture::Capture::start(&state);
    let packaged = !companions.is_empty();
    let mut entered = false;
    let mut left_entry = false;
    let mut package_initialization_started = false;
    let mut package_shutdown_fault = None;
    let mut failure_phase = FailurePhase::Startup;
    // Diagnostic override for scheduling-interleaving A/B tests
    // (`XENORA_QUANTUM=<instrs>`); default is DEFAULT_QUANTUM.
    let quantum = std::env::var_os("XENORA_QUANTUM")
        .and_then(|v| v.to_str().and_then(|s| s.parse::<usize>().ok()))
        .filter(|&q| q >= 1)
        .unwrap_or(DEFAULT_QUANTUM);
    let execution = if !packaged {
        // The entry point runs under the deterministic cooperative scheduler,
        // so a program that creates threads with CreateThread runs them all,
        // one guest thread at a time. A program that creates none behaves as
        // before: its main thread takes every turn.
        run_synthetic_startup_scheduled_with_budget(
            &bytes,
            StartupLayout {
                image_base: IMAGE_BASE,
                stack_top: 0x200010000,
                tls_base: 0x300000000,
            },
            imports,
            Arc::clone(&state),
            steps,
            quantum,
            options.mapped_image_budget,
            |event| {
                entered |= matches!(event, StartupEvent::Entering { .. });
                match &event {
                    StartupEvent::Mapped { .. } => log_phase_footprint("module-layout"),
                    StartupEvent::TlsCompleted { .. } => log_phase_footprint("tls-completed"),
                    _ => {}
                }
                reporter.observed(&event);
                if options.trace {
                    let mut stderr = std::io::stderr().lock();
                    write_startup_line(&mut stderr, &event);
                }
            },
        )
        .map(|startup| startup.execution)
    } else {
        let mut package = Vec::with_capacity(1 + companions.len());
        package.push(PackageModule {
            file_name: name,
            bytes: &bytes,
        });
        package.extend(companions.iter().map(|(file_name, bytes)| PackageModule {
            file_name: file_name.as_str(),
            bytes,
        }));
        if options.trace {
            eprintln!(
                "trace package modules={} entry={name} entry_step_limit={} wall_limit_ms={}",
                package.len(),
                options
                    .max_steps
                    .map_or_else(|| "none".to_owned(), |steps| steps.to_string()),
                wall.map_or_else(|| "none".to_owned(), |limit| limit.as_millis().to_string())
            );
        }
        xenora_loader::package::run_package_startup_with_entry_observer(
            &package,
            xenora_loader::PackageStartupLayout {
                arena: xenora_loader::module_layout::ModuleLayoutArena {
                    base: IMAGE_BASE,
                    size: options.mapped_image_budget,
                },
                stack_top: 0x200010000,
                thread_tls_base: 0x300000000,
            },
            0,
            imports,
            steps,
            Some((Arc::clone(&state), quantum)),
            |event| match event {
                xenora_loader::package::PackageEntryEvent::Entering { .. } => {
                    entered = true;
                    report_package_startup_stages(reporter, true);
                    reporter.stage(Stage::EntryStarted);
                }
                xenora_loader::package::PackageEntryEvent::Leaving => left_entry = true,
            },
        )
        .map_err(|error| {
            match &error {
                PackageStartupError::Graph(
                    ModuleGraphError::InvalidPe { module, .. }
                    | ModuleGraphError::TruncatedDataDirectory { module, .. },
                ) if module.index == 0 => {}
                PackageStartupError::Graph(_) => failure_phase = FailurePhase::Admission,
                PackageStartupError::Initialization { .. } => {
                    report_package_startup_stages(reporter, false);
                }
                _ => {}
            }
            Box::new(error) as Box<dyn Error>
        })
        .map(|result| {
            package_initialization_started = !result.diagnostics.initialization.is_empty();
            if options.trace {
                eprintln!(
                    "trace package imports={} initialization={}",
                    result.diagnostics.imports.len(),
                    result.diagnostics.initialization.len()
                );
            }
            let shutdown = result.diagnostics.shutdown;
            package_shutdown_fault = shutdown
                .into_iter()
                .find(|record| matches!(record.outcome, InitializationOutcome::Fault(_)));
            result.execution
        })
    };
    drop(phoenix_window_capture);
    if let Some(binary_archive_session) = &binary_archive_session {
        binary_archive_session.finish();
    }
    // Whatever the program wrote is shown, however the run ended. From here
    // the deadline no longer writes it.
    let _turn = finishing.lock();
    let execution = execution.inspect_err(|error| reporter.failed(failure_phase, error));
    if execution.is_ok() {
        if package_initialization_started && !entered {
            report_package_startup_stages(reporter, false);
        }
        if entered && (!packaged || left_entry) {
            reporter.stage(Stage::EntryReturned);
        }
    }
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&state.standard_output())?;
    stdout.flush()?;
    std::io::stderr().write_all(&state.standard_error())?;
    if entered
        && (!packaged || left_entry)
        && execution.is_ok()
        && graphics::native_draw_completed(&state)
    {
        reporter.stage(Stage::NativeGuestDrawCompleted);
        if graphics::native_frame_presented(&state) {
            reporter.stage(Stage::NativeGuestFramePresented);
        }
    }
    if options.trace && options.graphics_backend.is_some() {
        graphics::trace(&state);
        if presentation_config.explicit_output_resolution
            && !options.present_window
            && let Ok(guard) = presentation_stats.lock()
            && let Some(stats) = guard.as_ref()
        {
            let (out_w, out_h) = presentation_config.resolution.extent();
            eprintln!(
                "trace present output={}x{} source={}x{} frames={} tex_allocs={} tex_reuses={} staging_allocs={} avg_encode_us={:.1}",
                out_w,
                out_h,
                stats.last_source_extent.0,
                stats.last_source_extent.1,
                stats.frames_submitted,
                stats.source_texture_allocations,
                stats.source_texture_reuses,
                stats.staging_buffer_allocations,
                stats.average_encode_ns() as f64 / 1000.0
            );
        }
    }
    let execution = execution?;
    if options.trace {
        eprintln!(
            "trace stage=exit entry_steps={} exit={:?}",
            execution.instructions_executed, execution.exit_reason
        );
    }
    print_dbt_fallback_histogram();
    match execution.exit_reason {
        ExitReason::ProcessExit(status) => {
            if let Some(fault) = package_shutdown_fault {
                let message = format!(
                    "package shutdown callback failed after guest exit status {status} in {} {:?} ({:?})",
                    fault.file_name, fault.phase, fault.outcome
                );
                reporter.failed(FailurePhase::Execution, &message);
                return Err(message.into());
            }
            if status == 0
                && let Some((guest_path, stage)) = guest_export
            {
                export::stage_copy(stage, &state, guest_path)
                    .inspect_err(|error| reporter.failed(FailurePhase::Verification, error))?;
            }
            let code = host_exit_code(status);
            if u32::from(code) != status {
                eprintln!("guest exit status {status} ({status:#x}); host exit code {code}");
            }
            // PHOENIX_V70_DIAGNOSTICS: final per-category rejection totals
            // at session shutdown (totals advance even when detailed
            // deduped lines were suppressed during the run).
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                xenora_loader::graphics::phoenix_v70_diag_totals();
            }
            reporter.guest_exit(status);
            Ok(ExitCode::from(code))
        }
        other => {
            let message = format!(
                "the program stopped without exiting after {} entry steps: {other:?}",
                execution.instructions_executed
            );
            reporter.failed(FailurePhase::Execution, &message);
            Err(message.into())
        }
    }
}

/// Print the per-class DBT fallback histogram at exit when the
/// `XENORA_DBT_FALLBACK_HIST` latch is set and the engine mirror has
/// counts to show. Exit-only by design: one environment read and 15
/// atomic loads at shutdown, never in the guest loop, and the engine
/// side already latches counting to one predictable branch per helper
/// instruction. An all-zero snapshot prints nothing (latch off in the
/// engine, or no DBT slice has published into the mirror yet).
fn print_dbt_fallback_histogram() {
    if std::env::var_os("XENORA_DBT_FALLBACK_HIST").is_none() {
        return;
    }
    if let Some(line) =
        dbt_fallback_histogram_line(xenora_loader::cpu::dbt_fallback_histogram_snapshot())
    {
        eprintln!("{line}");
    }
}

/// Format `[dbt-fallback-hist] total=<n> <class>=<count> ...` with
/// nonzero classes first (largest count, then name), or `None` when
/// every class is zero. Class order/names are the engine's
/// `FALLBACK_HISTOGRAM_NAMES`.
fn dbt_fallback_histogram_line(
    snapshot: [u64; xenora_loader::dbt::FALLBACK_HISTOGRAM_CLASSES],
) -> Option<String> {
    let mut classes: Vec<(&str, u64)> = xenora_loader::dbt::FALLBACK_HISTOGRAM_NAMES
        .iter()
        .zip(snapshot.iter())
        .filter(|(_, count)| **count > 0)
        .map(|(name, count)| (*name, *count))
        .collect();
    if classes.is_empty() {
        return None;
    }
    classes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let total: u64 = classes.iter().map(|(_, count)| *count).sum();
    let detail = classes
        .iter()
        .map(|(name, count)| format!("{name}={count}"))
        .collect::<Vec<_>>()
        .join(" ");
    Some(format!("[dbt-fallback-hist] total={total} {detail}"))
}

fn run_worker(options: &Options, steps: usize, reporter: &Reporter) -> Result<(), Box<dyn Error>> {
    start_deadline(WALL_LIMIT, None, reporter.clone())?;
    let fixture = verify_fixture(&options.path)
        .inspect_err(|error| reporter.failed(FailurePhase::Admission, error))?;
    let (name, ticket, bound_imports) = if fixture == SERVICES_FIXTURE {
        ("runtime-services", 23, 3)
    } else {
        ("trusted-runner", TICKET, 1)
    };
    if options.trace {
        println!(
            "trace fixture={name} policy=exact-bytes entry_step_limit={} wall_limit_ms=15000",
            steps
        );
    }

    let capture = Arc::new(Mutex::new(None));
    let draw_capture = Arc::clone(&capture);
    let mut imports = ImportRegistry::new();
    register_standard_services(
        &mut imports,
        Arc::new(ServicesState::new(Arc::new(ScaledClock::system_from_env()))),
    );
    let trace = options.trace;
    imports.register("xenora.dll", "fixture_draw", move |args, _, memory| {
        let ticket_address = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
        let mut result = draw_capture
            .lock()
            .map_err(|_| ExitReason::IllegalInstruction(0xff))?;
        if result.is_some() {
            return Err(ExitReason::IllegalInstruction(0xff));
        }
        if ticket_address != TICKET_ADDRESS
            || memory
                .read_u64(ticket_address)
                .map_err(ExitReason::MemoryFault)?
                != ticket
        {
            *result = Some(Err(
                "guest draw ticket differed from the expected value".into()
            ));
            return Err(ExitReason::IllegalInstruction(0xff));
        }
        if trace {
            println!("trace import=xenora.dll!fixture_draw tls_ticket={ticket}");
        }
        let frame = draw().map_err(|error| error.to_string());
        let drawn = frame.is_ok();
        *result = Some(frame);
        if drawn {
            Ok(DRAW_RESULT)
        } else {
            Err(ExitReason::IllegalInstruction(0xff))
        }
    });

    let started = Instant::now();
    // Use only the embedded snapshot. The file is solely an exact-byte gate.
    let mut entered = false;
    let startup = run_synthetic_startup_with_observer(
        fixture,
        StartupLayout {
            image_base: IMAGE_BASE,
            stack_top: 0x200010000,
            tls_base: 0x300000000,
        },
        imports,
        steps,
        |event| {
            entered |= matches!(event, StartupEvent::Entering { .. });
            reporter.observed(&event);
            if options.trace {
                trace_startup(event);
            }
        },
    )
    .inspect_err(|error| reporter.failed(FailurePhase::Startup, error))?;
    if entered {
        reporter.stage(Stage::EntryReturned);
    }
    let host_ms = started.elapsed().as_secs_f64() * 1000.0;
    let result = capture
        .lock()
        .map_err(|_| "fixture draw result lock failed")?
        .take();
    let exit = startup.execution.exit_reason;
    let rax = startup.execution.final_state.get(Register::Rax);
    if options.trace {
        println!(
            "trace stage=exit entry_steps={} exit={exit:?} rax={rax:#x}",
            startup.execution.instructions_executed,
        );
    }
    if let Some(Err(error)) = &result {
        let message = format!("fixture draw failed: {error}");
        reporter.failed(FailurePhase::Verification, &message);
        return Err(message.into());
    }
    if exit != ExitReason::Halt {
        reporter.failed(FailurePhase::Execution, exit);
        return Err(exit.into());
    }
    if startup.relocations.applied_dir64 != 4
        || startup.bound_imports != bound_imports
        || startup.tls_callbacks != 1
        || rax != DRAW_RESULT
    {
        let message = "trusted fixture startup or result differs from the expected values";
        reporter.failed(FailurePhase::Verification, message);
        return Err(message.into());
    }
    let frame = result
        .ok_or("guest halted without a draw")
        .inspect_err(|error| reporter.failed(FailurePhase::Verification, error))??;
    reporter.stage(Stage::FramebufferVerified);
    if options.trace {
        println!(
            "trace stage=framebuffer extent={}x{} verified_pixels={}",
            EXTENT[0],
            EXTENT[1],
            EXTENT[0] * EXTENT[1],
        );
    }
    if options.hud {
        let gpu_time = frame.gpu_seconds.map_or_else(
            || "unavailable".to_owned(),
            |seconds| format!("{:.3}", seconds * 1000.0),
        );
        println!(
            "Metal HUD | device={} | offscreen={}x{} | draw_calls=1 | verified_pixels={} | host_render_readback_ms={:.3} | host_startup_ms={host_ms:.3} | gpu_command_ms={gpu_time}",
            frame.device,
            EXTENT[0],
            EXTENT[1],
            EXTENT[0] * EXTENT[1],
            frame.host_render_readback_ms,
        );
        let metrics = startup.dbt_metrics;
        println!(
            "DBT | entry_steps={} | native_steps_tls_and_entry={} | blocks_compiled={} | native_bytes={} | native_dispatches={} | service_calls={} | interpreter_fallbacks={}",
            startup.execution.instructions_executed,
            metrics.instructions_executed,
            metrics.blocks_compiled,
            metrics.native_bytes_emitted,
            metrics.dbt_dispatches,
            metrics.service_calls,
            metrics.interpreter_fallbacks,
        );
        print_dbt_fallback_histogram();
    }
    println!("Trusted fixture completed one verified offscreen Metal draw.");
    reporter.verified();
    Ok(())
}

/// Report the package phases that must have completed before module initialization.
///
/// The package loader performs these as whole-package phases. `tls_completed`
/// is emitted only when the entry observer proves that every TLS callback and
/// DLL attach completed and the root executable is about to be entered.
fn report_package_startup_stages(reporter: &Reporter, tls_completed: bool) {
    reporter.stage(Stage::Parsed);
    reporter.stage(Stage::Mapped);
    // The packaged loader performs layout/TLS as whole-package phases
    // before this report point, so both lines observe post-completion state.
    log_phase_footprint("module-layout");
    reporter.stage(Stage::Relocated);
    reporter.stage(Stage::ImportsBound);
    if tls_completed {
        reporter.stage(Stage::TlsCompleted);
        log_phase_footprint("tls-completed");
    }
}

fn trace_startup(event: StartupEvent) {
    let mut stdout = std::io::stdout().lock();
    write_startup_line(&mut stdout, &event);
}

/// Write one trace line directly to `out` instead of building a String and
/// formatting it a second time. The bytes written are unchanged.
fn write_startup_line(out: &mut impl Write, event: &StartupEvent) {
    match event {
        StartupEvent::Parsed {
            sections,
            entry_rva,
        } => {
            let _ = writeln!(
                out,
                "trace stage=parsed sections={sections} entry_rva={entry_rva:#x}"
            );
        }
        StartupEvent::Mapped { entry_va } => {
            let _ = writeln!(
                out,
                "trace stage=mapped base={IMAGE_BASE:#x} entry_va={entry_va:#x}"
            );
        }
        StartupEvent::Relocated { applied_dir64 } => {
            let _ = writeln!(out, "trace stage=relocated dir64_applied={applied_dir64}");
        }
        StartupEvent::ImportsBound { count } => {
            let _ = writeln!(out, "trace stage=imports_bound bound_imports={count}");
        }
        StartupEvent::TlsCompleted {
            callbacks,
            native_steps,
        } => {
            let _ = writeln!(
                out,
                "trace stage=tls_completed tls_callbacks={callbacks} native_steps={native_steps}"
            );
        }
        StartupEvent::Entering { step_limit } => {
            let _ = writeln!(out, "trace stage=entry step_limit={step_limit}");
        }
    }
}

struct Frame {
    device: String,
    host_render_readback_ms: f64,
    gpu_seconds: Option<f64>,
}

fn draw() -> Result<Frame, Box<dyn Error>> {
    let msl = graphics::compile_rgba_shader()?;
    let gpu = NativeCompute::new()?;
    let started = Instant::now();
    let (pixels, gpu_seconds) = gpu.render_rgba8_profiled(
        &msl,
        [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
        &[
            [-1.0, -1.0, 0.5, 1.0],
            [3.0, -1.0, 0.5, 1.0],
            [-1.0, 3.0, 0.5, 1.0],
        ],
        &[[0.0; 4]; 3],
        EXTENT,
        [19, 43, 93, 251],
    )?;
    let host_render_readback_ms = started.elapsed().as_secs_f64() * 1000.0;
    if pixels != EXPECTED_PIXEL.repeat(EXTENT[0] * EXTENT[1]) {
        return Err("offscreen readback did not match opaque red at every pixel".into());
    }
    Ok(Frame {
        device: gpu.device_name().to_owned(),
        host_render_readback_ms,
        gpu_seconds,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        GuestExport, MetalFxMode, Options, dbt_fallback_histogram_line, hex, host_exit_code,
        parse_sha256, read_program, read_program_snapshot,
    };
    use std::ffi::OsString;

    #[test]
    fn dbt_fallback_histogram_line_sorts_nonzero_classes() {
        assert_eq!(
            dbt_fallback_histogram_line([0; xenora_loader::dbt::FALLBACK_HISTOGRAM_CLASSES]),
            None
        );
        let mut snapshot = [0u64; xenora_loader::dbt::FALLBACK_HISTOGRAM_CLASSES];
        // Index 10 is string_ops, 2 is div_idiv, 1 is mul_imul.
        snapshot[10] = 7;
        snapshot[2] = 42;
        snapshot[1] = 42;
        assert_eq!(
            dbt_fallback_histogram_line(snapshot).as_deref(),
            Some("[dbt-fallback-hist] total=91 div_idiv=42 mul_imul=42 string_ops=7")
        );
    }

    #[test]
    fn unlimited_program_requires_explicit_opt_in() {
        let parse = |extra: &[&str]| {
            Options::parse(
                ["--pe", "authored.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        };
        let unlimited = parse(&["--no-wall-limit"]).unwrap();
        assert_eq!(unlimited.limits(true).unwrap().1, None);
        assert!(unlimited.limits(false).is_err());
        assert_eq!(
            parse(&[]).unwrap().limits(true).unwrap().1,
            Some(super::WALL_LIMIT)
        );
        assert_eq!(
            parse(&["--wall-seconds", "3600"])
                .unwrap()
                .limits(true)
                .unwrap()
                .1,
            Some(std::time::Duration::from_secs(3600))
        );
        assert!(parse(&["--no-wall-limit", "--wall-seconds", "1"]).is_err());
        assert!(parse(&["--wall-seconds", "1", "--no-wall-limit"]).is_err());
        assert!(parse(&["--no-wall-limit", "--no-wall-limit"]).is_err());
    }

    #[test]
    fn phoenix_xxii_com_cli_roundtrip_and_refusals() {
        use super::{com_inproc_arg, parse_com_inproc};
        let parse = |extra: &[&str]| {
            Options::parse(
                ["--pe", "authored.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        };
        let good = "12345678-1234-5678-90ab-cdef12345678=Authored.dll";
        let parsed = parse_com_inproc(&OsString::from(good)).unwrap();
        assert_eq!(
            parsed.clsid,
            [
                0x78, 0x56, 0x34, 0x12, 0x34, 0x12, 0x78, 0x56, 0x90, 0xab, 0xcd, 0xef, 0x12, 0x34,
                0x56, 0x78
            ]
        );
        assert_eq!(
            com_inproc_arg(&parsed),
            "12345678-1234-5678-90ab-cdef12345678=authored.dll"
        );
        let forwarded = com_inproc_arg(&parsed);
        let opts = parse(&["--com-inproc", &forwarded, "--package", "Authored.dll"]).unwrap();
        assert_eq!(opts.com_inproc.len(), 1);
        assert_eq!(opts.com_inproc[0].clsid, parsed.clsid);
        assert!(parse(&["--com-inproc", good, "--com-inproc", good]).is_err());
        for bad in [
            "bad=Authored.dll",
            "00000000-0000-0000-0000-000000000000=a.dll",
            "12345678-1234-5678-90ab-cdef12345678=/tmp/a.dll",
            "12345678-1234-5678-90ab-cdef12345678=a.exe",
        ] {
            assert!(parse(&["--com-inproc", bad]).is_err());
        }
        assert!(parse(&["--worker", "--com-inproc", good]).is_err());
        assert!(
            parse(&["--com-inproc", good])
                .unwrap()
                .limits(false)
                .is_err()
        );
    }

    #[test]
    fn phoenix_xxx_fixture_data_cli() {
        let parse = |extra: &[&str]| {
            Options::parse(
                ["--pe", "authored.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        };
        let opts = parse(&["--fixture-data", "Authored.xml=/tmp/authored.xml"]).unwrap();
        assert_eq!(opts.fixture_data[0].name, "authored.xml");
        assert_eq!(
            opts.fixture_data[0].path,
            std::path::PathBuf::from("/tmp/authored.xml")
        );
        assert!(opts.limits(false).is_err());
        for bad in ["../a.xml=x", "a.exe=x", "a.xml=", "a/b.xml=x"] {
            assert!(parse(&["--fixture-data", bad]).is_err());
        }
        assert!(parse(&["--fixture-data", "a.xml=x", "--fixture-data", "A.XML=y"]).is_err());
        assert!(parse(&["--worker", "--fixture-data", "a.xml=x"]).is_err());
        assert!(parse(&["--gdk-runtime", "image", "--fixture-data", "a.xml=x"]).is_err());
        let mut many = Vec::new();
        for i in 0..17 {
            many.push(format!("f{i}.txt=x"));
        }
        let args: Vec<&str> = many
            .iter()
            .flat_map(|s| ["--fixture-data", s.as_str()])
            .collect();
        assert!(parse(&args).is_err());
    }

    #[test]
    fn controller_flag_parses_values_bare_alias_and_refusals() {
        use super::controller_input::ControllerMode;
        let parse = |extra: &[&str]| {
            Options::parse(
                ["--pe", "authored.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        };
        for (extra, expected) in [
            (vec!["--controller", "auto"], ControllerMode::Auto),
            (vec!["--controller", "gamepad"], ControllerMode::Auto),
            (vec!["--controller", "keyboard"], ControllerMode::Keyboard),
            (vec!["--controller", "off"], ControllerMode::Off),
            (vec!["--controller"], ControllerMode::Auto),
            (
                vec!["--controller", "--present-window"],
                ControllerMode::Auto,
            ),
        ] {
            let opts = parse(&extra).unwrap();
            assert_eq!(opts.controller, expected, "{extra:?}");
            assert!(opts.controller_from_cli, "{extra:?}");
        }
        assert_eq!(
            parse(&["--controller", "gamepad"])
                .unwrap()
                .controller
                .name(),
            "auto"
        );
        assert!(parse(&["--controller", "bogus"]).is_err());
        assert!(parse(&["--controller", "auto", "--controller", "off"]).is_err());
        // A controller only makes sense for a hosted program in a window.
        assert!(
            parse(&["--controller", "auto"])
                .unwrap()
                .limits(false)
                .is_err()
        );
        assert!(
            parse(&["--graphics-backend", "metal", "--controller", "auto"])
                .unwrap()
                .limits(true)
                .is_err()
        );
        assert!(
            parse(&[
                "--graphics-backend",
                "metal",
                "--present-window",
                "--controller",
                "auto",
            ])
            .unwrap()
            .limits(true)
            .is_ok()
        );
    }

    #[test]
    fn gdk_backend_requires_an_explicit_valid_choice() {
        let parse = |extra: &[&str]| {
            Options::parse(
                ["--pe", "fixture.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        };
        assert_eq!(parse(&[]).unwrap().gdk_runtime.name(), "none");
        assert_eq!(
            parse(&["--gdk-runtime", "synthetic"])
                .unwrap()
                .gdk_runtime
                .name(),
            "synthetic"
        );
        assert_eq!(
            parse(&["--gdk-runtime", "image"])
                .unwrap()
                .gdk_runtime
                .name(),
            "image"
        );
        assert!(parse(&["--gdk-runtime", "auto"]).is_err());
        assert!(parse(&["--gdk-runtime", "image", "--gdk-runtime", "synthetic"]).is_err());
        assert!(parse(&["--refuse-private-runtime-exports"]).is_err());
        assert!(parse(&["--gdk-runtime", "image", "--refuse-private-runtime-exports"]).is_err());
        assert!(
            parse(&[
                "--gdk-runtime",
                "synthetic",
                "--refuse-private-runtime-exports"
            ])
            .unwrap()
            .refuse_private_runtime_exports
        );
    }

    #[test]
    fn metalfx_window_admission_requires_real_temporal_inputs() {
        let limits = |extra: &[&str]| {
            Options::parse(
                [
                    "--pe",
                    "fixture.exe",
                    "--experimental",
                    "--graphics-backend",
                    "metal",
                    "--present-window",
                ]
                .into_iter()
                .chain(extra.iter().copied())
                .map(OsString::from),
            )
            .unwrap()
            .limits(true)
        };
        for mode in ["off", "spatial"] {
            assert!(limits(&["--metalfx", mode]).is_ok());
        }
        let temporal = limits(&["--metalfx", "temporal"]).unwrap_err();
        assert!(temporal.contains("depth, motion vectors and projection jitter"));
        assert_eq!(limits(&["--metalfx-temporal"]).unwrap_err(), temporal);
        let interpolation = limits(&["--metalfx", "interpolation"]).unwrap_err();
        assert!(interpolation.contains("camera parameters and real-frame timing"));
    }

    #[test]
    fn metalfx_bare_flag_means_spatial_and_explicit_values_parse() {
        let parse = |extra: &[&str]| {
            Options::parse(
                ["--pe", "fixture.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        };
        // No flag at all: off (unless the environment supplied a mode).
        if std::env::var_os("XENORA_METALFX").is_none() {
            let opts = parse(&[]).unwrap();
            assert_eq!(opts.metalfx, MetalFxMode::Off);
            assert!(!opts.metalfx_from_cli);
        }
        // Bare --metalfx at end of args means spatial.
        let opts = parse(&["--metalfx"]).unwrap();
        assert_eq!(opts.metalfx, MetalFxMode::Spatial);
        assert!(opts.metalfx_from_cli);
        // Bare --metalfx before another flag does not consume the flag.
        let opts = parse(&["--metalfx", "--trace"]).unwrap();
        assert_eq!(opts.metalfx, MetalFxMode::Spatial);
        assert!(opts.trace);
        // Bare --metalfx before the program-argument separator.
        let opts = parse(&["--metalfx", "--", "program-arg"]).unwrap();
        assert_eq!(opts.metalfx, MetalFxMode::Spatial);
        assert_eq!(opts.arguments, ["program-arg"]);
        // Explicit values keep working, including off after a bare env mode.
        for (value, expected) in [
            ("spatial", MetalFxMode::Spatial),
            ("temporal", MetalFxMode::Temporal),
            ("interpolation", MetalFxMode::Interpolation),
            ("off", MetalFxMode::Off),
        ] {
            let opts = parse(&["--metalfx", value]).unwrap();
            assert_eq!(opts.metalfx, expected);
            assert!(opts.metalfx_from_cli);
        }
        // Legacy shorthand still means temporal.
        assert_eq!(
            parse(&["--metalfx-temporal"]).unwrap().metalfx,
            MetalFxMode::Temporal
        );
        assert!(parse(&["--metalfx", "banana"]).is_err());
        assert!(parse(&["--metalfx", "--metalfx-temporal"]).is_err());
        assert!(parse(&["--metalfx", "spatial", "--metalfx", "off"]).is_err());
    }

    #[test]
    fn private_runtime_exports_requires_synthetic_backend_and_is_exclusive() {
        let parse = |extra: &[&str]| {
            Options::parse(
                ["--pe", "fixture.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        };
        assert!(!parse(&[]).unwrap().private_runtime_exports);
        assert!(parse(&["--private-runtime-exports"]).is_err());
        assert!(parse(&["--gdk-runtime", "image", "--private-runtime-exports"]).is_err());
        assert!(
            parse(&["--gdk-runtime", "synthetic", "--private-runtime-exports"])
                .unwrap()
                .private_runtime_exports
        );
        assert!(
            parse(&[
                "--gdk-runtime",
                "synthetic",
                "--private-runtime-exports",
                "--refuse-private-runtime-exports"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--gdk-runtime",
                "synthetic",
                "--private-runtime-exports",
                "--runtime-fixture",
                "diagnostics"
            ])
            .is_err()
        );
        assert!(parse(&["--private-runtime-exports", "--private-runtime-exports"]).is_err());
    }

    #[test]
    fn runtime_fixture_requires_synthetic_backend_and_is_exclusive() {
        let parse = |extra: &[&str]| {
            Options::parse(
                ["--pe", "fixture.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        };
        assert_eq!(
            parse(&[]).unwrap().runtime_fixture,
            xenora_loader::services::gaming_runtime::RuntimeFixture::None
        );
        assert_eq!(
            parse(&[
                "--gdk-runtime",
                "synthetic",
                "--runtime-fixture",
                "diagnostics"
            ])
            .unwrap()
            .runtime_fixture
            .name(),
            "diagnostics"
        );
        assert!(parse(&["--runtime-fixture", "diagnostics"]).is_err());
        assert!(parse(&["--gdk-runtime", "image", "--runtime-fixture", "diagnostics"]).is_err());
        assert!(parse(&["--runtime-fixture", "unknown"]).is_err());
        assert!(
            parse(&[
                "--gdk-runtime",
                "synthetic",
                "--runtime-fixture",
                "diagnostics",
                "--refuse-private-runtime-exports"
            ])
            .is_err()
        );
    }

    #[test]
    fn guest_export_options_keep_supervisor_worker_and_guest_arguments_distinct() {
        fn parse(extra: &[&str]) -> Result<Options, String> {
            Options::parse(
                ["--pe", "fixture.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        }

        assert!(parse(&["--export-guest-file", "source"]).is_err());
        assert!(
            parse(&[
                "--export-guest-file",
                "source",
                "output",
                "--export-guest-file",
                "again",
                "second"
            ])
            .is_err()
        );
        assert!(parse(&["--guest-file-export-worker", "source", "4"]).is_err());
        assert!(
            parse(&[
                "--worker",
                "--program",
                "--export-guest-file",
                "source",
                "output"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--worker",
                "--program",
                "--startup-report-worker",
                "4",
                "--guest-file-export-worker",
                "source",
                "4"
            ])
            .is_err()
        );
        let worker = parse(&[
            "--worker",
            "--program",
            "--startup-report-worker",
            "4",
            "--guest-file-export-worker",
            "source",
            "5",
        ])
        .unwrap();
        assert!(matches!(
            worker.export,
            Some(GuestExport::Worker { descriptor: 5, .. })
        ));
        let embedded = parse(&["--export-guest-file", "source", "output"]).unwrap();
        assert!(embedded.limits(false).is_err());
        let guest = parse(&["--", "--export-guest-file", "source", "output"]).unwrap();
        assert!(guest.export.is_none());
        assert_eq!(guest.arguments, ["--export-guest-file", "source", "output"]);
    }

    #[test]
    fn program_budget_options_are_checked() {
        let args = |extra: &[&str]| {
            Options::parse(
                ["--pe", "test.exe", "--experimental"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(OsString::from),
            )
        };
        let options = args(&[
            "--max-executable-bytes",
            "700000000",
            "--max-mapped-image-bytes",
            "400000000",
        ])
        .unwrap();
        assert_eq!(options.executable_budget, 700_000_000);
        assert_eq!(options.mapped_image_budget, 400_000_000);
        assert!(args(&["--max-mapped-image-bytes", "0"]).is_err());
        assert!(args(&["--max-executable-bytes", "0"]).is_err());
        assert!(
            args(&[
                "--max-mapped-image-bytes",
                "1",
                "--max-mapped-image-bytes",
                "2"
            ])
            .is_err()
        );
    }

    #[test]
    fn executable_snapshot_respects_budget_for_sparse_files() {
        let path = std::env::temp_dir().join(format!("xenora-budget-{}", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(1024 * 1024 + 1).unwrap();
        drop(file);
        assert!(read_program(&path, None, 1024 * 1024).is_err());
        let bytes = read_program(&path, None, 1024 * 1024 + 1).unwrap();
        assert_eq!(bytes.len(), 1024 * 1024 + 1);
        assert!(bytes.iter().all(|&byte| byte == 0));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn executable_snapshot_rejects_growth_past_budget() {
        let mut source = std::io::Cursor::new(vec![7; 65_537]);
        assert!(read_program_snapshot(&mut source, 65_536).is_err());
        let mut source = std::io::Cursor::new(vec![7; 65_536]);
        assert_eq!(
            read_program_snapshot(&mut source, 65_536).unwrap().len(),
            65_536
        );
    }

    #[test]
    fn a_nonzero_status_never_becomes_a_zero_exit_code() {
        // (guest status, host exit code)
        for (status, code) in [
            (0, 0),
            (1, 1),
            (255, 255),
            (256, 1),
            (0x00A1_A1A1, 0xA1),
            (0x8000_0000, 1),
            (u32::MAX, 255),
        ] {
            assert_eq!(host_exit_code(status), code, "{status:#x}");
        }
    }

    #[test]
    fn a_digest_is_sixty_four_hexadecimal_digits() {
        let mut expected = [0; 32];
        for (index, byte) in expected.iter_mut().enumerate() {
            *byte = u8::try_from(index * 8 + 1).unwrap();
        }
        let lower: String = expected.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(parse_sha256(&lower), Some(expected));
        assert_eq!(parse_sha256(&lower.to_uppercase()), Some(expected));
        assert_eq!(hex(expected), lower);
        for wrong in [
            &lower[..63],
            &format!("{lower}0"),
            &format!("{}g", &lower[..63]),
            &format!("+{}", &lower[..63]),
            &format!(" {}", &lower[..63]),
            // Sixty-four bytes, but not sixty-four digits.
            &format!("{}\u{e9}", &lower[..62]),
            "",
        ] {
            assert_eq!(parse_sha256(wrong), None, "{wrong:?}");
        }
    }

    #[test]
    fn asset_stream_collection_walks_subdirectories_with_relative_keys() {
        use super::collect_asset_streams;
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = std::env::temp_dir().join(format!(
            "xenora-asset-streams-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("movies/nested")).unwrap();
        let _scratch = Scratch(root.clone());
        for relative in [
            "root.rpf",
            "data/levels.rpf",
            "movies/intro.bik",
            "movies/nested/deep.BIK",
            "movies/clip.bk2",
            "movies/clip2.BK2",
            "xbs_splash.png",
            "data/ignored.txt",
        ] {
            std::fs::write(root.join(relative), b"x").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("root.rpf"), root.join("linked.rpf")).unwrap();

        let collected = collect_asset_streams(&root).unwrap();
        let keys: Vec<&str> = collected.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "data\\levels.rpf",
                "movies\\clip.bk2",
                "movies\\clip2.BK2",
                "movies\\intro.bik",
                "movies\\nested\\deep.BIK",
                "root.rpf",
                "xbs_splash.png",
            ]
        );
    }

    #[test]
    fn case_folded_duplicate_detects_keys_differing_only_by_case() {
        use super::case_folded_duplicate;
        assert_eq!(
            case_folded_duplicate(["a\\b.rpf", "c.rpf"].into_iter()),
            None
        );
        assert_eq!(
            case_folded_duplicate(["Movies\\Intro.bik", "movies\\intro.BIK"].into_iter()),
            Some("movies\\intro.BIK")
        );
        // The fold is the loader's Unicode lowercase, not ASCII-only.
        assert_eq!(
            case_folded_duplicate(["FÜNF.rpf", "fünf.rpf"].into_iter()),
            Some("fünf.rpf")
        );
    }

    #[test]
    fn auto_package_walk_discovers_delay_and_transitive_dependencies_deps_first() {
        use super::{ImportRef, auto_package_walk, sanitized_auto_module};
        use std::collections::{BTreeMap, BTreeSet};
        use xenora_loader::import_table::ImportName;
        let named =
            |module: &str| -> ImportRef { (module.to_owned(), ImportName::Name("Sym".to_owned())) };
        // Ordinary references first, then the delay-load reference, exactly
        // as image_import_entries chains them for the program.
        let root = vec![
            named("middle.dll"),
            named("kernel32.dll"),
            named("Bink2Scarlett.dll"),
        ];
        let mut images: BTreeMap<String, Vec<ImportRef>> = BTreeMap::new();
        images.insert(
            "middle.dll".into(),
            vec![named("leaf.dll"), named("kernel32.dll")],
        );
        images.insert("leaf.dll".into(), vec![named("leaf2.dll")]);
        images.insert("leaf2.dll".into(), Vec::new());
        images.insert("bink2scarlett.dll".into(), vec![named("codec.dll")]);
        images.insert("codec.dll".into(), Vec::new());
        // Host-listed modules are never scanned, so this dep stays unseen.
        images.insert("kernel32.dll".into(), vec![named("evil-dep.dll")]);
        let mut fetch = |spelling: &str| images.get(&spelling.to_ascii_lowercase()).cloned();
        let never_served = |_: &str, _: &[ImportRef]| false;
        let found = auto_package_walk(
            &root,
            "game.exe",
            &BTreeSet::new(),
            &mut fetch,
            &never_served,
        );
        assert_eq!(
            found,
            [
                "leaf2.dll",
                "leaf.dll",
                "middle.dll",
                "codec.dll",
                "Bink2Scarlett.dll"
            ]
        );
        assert_eq!(
            sanitized_auto_module("Bink2Scarlett.dll").as_deref(),
            Some("Bink2Scarlett.dll")
        );
    }

    #[test]
    fn auto_package_walk_skips_served_unsanitary_and_traverses_explicit() {
        use super::{ImportRef, auto_package_walk};
        use std::cell::RefCell;
        use std::collections::{BTreeMap, BTreeSet};
        use xenora_loader::import_table::ImportName;
        let named =
            |module: &str| -> ImportRef { (module.to_owned(), ImportName::Name("Sym".to_owned())) };
        let root = vec![
            named("served.dll"),
            named("explicit.dll"),
            named("../evil.dll"),
            named("C:\\evil.dll"),
            named("sub\\dir.dll"),
            named(".."),
            named("ok.dll"),
            named("cycle-a.dll"),
        ];
        let mut images: BTreeMap<String, Vec<ImportRef>> = BTreeMap::new();
        images.insert("served.dll".into(), vec![named("served-dep.dll")]);
        images.insert("served-dep.dll".into(), Vec::new());
        images.insert("explicit.dll".into(), vec![named("ok.dll")]);
        images.insert("ok.dll".into(), Vec::new());
        images.insert("cycle-a.dll".into(), vec![named("cycle-b.dll")]);
        images.insert("cycle-b.dll".into(), vec![named("cycle-a.dll")]);
        let calls = RefCell::new(BTreeMap::<String, usize>::new());
        let mut fetch = |spelling: &str| {
            *calls
                .borrow_mut()
                .entry(spelling.to_ascii_lowercase())
                .or_default() += 1;
            images.get(&spelling.to_ascii_lowercase()).cloned()
        };
        let served = |module: &str, _: &[ImportRef]| module.eq_ignore_ascii_case("served.dll");
        let explicit: BTreeSet<String> = ["explicit.dll".to_owned()].into_iter().collect();
        let found = auto_package_walk(&root, "game.exe", &explicit, &mut fetch, &served);
        assert_eq!(found, ["ok.dll", "cycle-b.dll", "cycle-a.dll"]);
        let calls = calls.borrow();
        assert_eq!(calls["cycle-a.dll"], 1);
        assert_eq!(calls["cycle-b.dll"], 1);
        assert!(!calls.contains_key("../evil.dll"));
    }

    #[test]
    fn auto_module_names_reject_paths_drives_and_dots() {
        use super::sanitized_auto_module;
        for bad in [
            "",
            ".",
            "..",
            "../evil.dll",
            "..\\evil.dll",
            "sub\\evil.dll",
            "sub/evil.dll",
            "C:evil.dll",
            "C:\\evil.dll",
            "\\\\share\\evil.dll",
            ".hidden.dll",
            "evil.dll.",
            "evil.dll ",
            "evil\tdll",
        ] {
            assert_eq!(sanitized_auto_module(bad), None, "{bad:?}");
        }
    }
}

// PHOENIX_PE_WINDOW_V1: opt-in host-only, bounded latest-draw transport.
mod phoenix_window_capture {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use xenora_loader::{
        ServicesState,
        graphics::{FramePresentation, GraphicsBackendId},
    };

    pub(super) struct Capture {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Capture {
        pub(super) fn start(state: &ServicesState) -> Option<Self> {
            let directory = PathBuf::from(std::env::var_os("XENORA_HOST_FRAME_CAPTURE_DIR")?);
            if !directory.is_absolute() || !directory.is_dir() {
                return None;
            }
            let presentation = Arc::clone(&state.graphics.lock().ok()?.last_presentation);
            let stop = Arc::new(AtomicBool::new(false));
            let signal = Arc::clone(&stop);
            let thread = thread::Builder::new()
                .name("xenora-frame-capture".into())
                .spawn(move || {
                    let mut last = 0;
                    loop {
                        if let Err(error) = capture(&presentation, &directory, &mut last) {
                            eprintln!("[phoenix-window] capture stopped: {error}");
                            break;
                        }
                        if signal.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(33));
                    }
                })
                .ok()?;
            Some(Self {
                stop,
                thread: Some(thread),
            })
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn capture(
        source: &Mutex<FramePresentation>,
        dir: &Path,
        last: &mut u64,
    ) -> std::io::Result<()> {
        let frame = {
            let Ok(frame) = source.lock() else {
                return Ok(());
            };
            if frame.frame_index <= *last
                || frame.draw_count == 0
                || frame.backend != Some(GraphicsBackendId::MetalNative)
                || frame.width == 0
                || frame.height == 0
                || frame.width > 4096
                || frame.height > 4096
            {
                return Ok(());
            }
            let size = frame
                .width
                .checked_mul(frame.height)
                .and_then(|n| n.checked_mul(4));
            if size != Some(frame.pixels.len()) || frame.pixels.len() > 16 * 1024 * 1024 {
                return Ok(());
            }
            frame.clone()
        };
        let temp = dir.join("frame.pending");
        let final_path = dir.join("frame.rgba");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let result = (|| -> std::io::Result<()> {
            file.write_all(b"XFW1")?;
            file.write_all(&frame.frame_index.to_le_bytes())?;
            file.write_all(&(frame.width as u32).to_le_bytes())?;
            file.write_all(&(frame.height as u32).to_le_bytes())?;
            file.write_all(&frame.pixels)?;
            drop(file);
            std::fs::rename(&temp, &final_path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result?;
        *last = frame.frame_index;
        Ok(())
    }
}
