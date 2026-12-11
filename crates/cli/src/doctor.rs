// SPDX-License-Identifier: GPL-3.0-or-later

//! `xenora doctor`: bounded, privacy-safe environment diagnostics.
//!
//! The default text output preserves the historical one-line summaries
//! ("Build architecture:", "PE headers: skipped (unconfigured)", ...).
//! `--json` and `--markdown` render the same report model for issue
//! reports. Reports never include host paths supplied on the command line,
//! usernames, hostnames, hardware serials, or environment dumps; every
//! emitted string is either a static literal or validated numeric/label
//! data. Exit codes: 0 = no FAIL check, 1 = at least one FAIL, 2 = usage.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[path = "doctor_devices.rs"]
mod devices;
#[path = "microsoft_game_config.rs"]
mod microsoft_game_config;

const USAGE: &str = "usage: xenora doctor [--json|--markdown] [--verbose] [--self-test] \
[--output PATH] [--pe PATH [--microsoft-game-config PATH]] [--content PATH] [--save-dir PATH]";
const SCHEMA_VERSION: u32 = 1;
const XENORA_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Pass,
    Warn,
    Fail,
    Skip,
    Unknown,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
            Self::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Clone)]
struct Check {
    section: &'static str,
    name: &'static str,
    status: Status,
    detail: String,
}

impl Check {
    fn new(
        section: &'static str,
        name: &'static str,
        status: Status,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            section,
            name,
            status,
            detail: detail.into(),
        }
    }
}

#[derive(Clone)]
enum Fact {
    Text(String),
    Number(u64),
    Bool(bool),
}

struct Report {
    facts: Vec<(&'static str, Fact)>,
    checks: Vec<Check>,
}

impl Report {
    fn fact(&self, key: &str) -> Option<&Fact> {
        self.facts
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
    }

    fn fact_text(&self, key: &str) -> String {
        match self.fact(key) {
            Some(Fact::Text(text)) => text.clone(),
            Some(Fact::Number(value)) => value.to_string(),
            Some(Fact::Bool(value)) => value.to_string(),
            None => "unavailable".to_owned(),
        }
    }

    fn counts(&self) -> (usize, usize, usize, usize, usize) {
        let mut counts = (0, 0, 0, 0, 0);
        for check in &self.checks {
            match check.status {
                Status::Pass => counts.0 += 1,
                Status::Warn => counts.1 += 1,
                Status::Fail => counts.2 += 1,
                Status::Skip => counts.3 += 1,
                Status::Unknown => counts.4 += 1,
            }
        }
        counts
    }

    fn exit_code(&self) -> ExitCode {
        exit_code_for(&self.checks)
    }
}

fn exit_code_for(checks: &[Check]) -> ExitCode {
    if checks.iter().any(|check| check.status == Status::Fail) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[derive(Default)]
struct Inputs {
    pe: Option<PathBuf>,
    microsoft_game_config: Option<PathBuf>,
    content: Option<PathBuf>,
    save_dir: Option<PathBuf>,
    json: bool,
    markdown: bool,
    verbose: bool,
    self_test: bool,
    output: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Text,
    Json,
    Markdown,
}

pub(super) fn command(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let mut inputs = Inputs::default();
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--json") if !inputs.json && !inputs.markdown => inputs.json = true,
            Some("--markdown") if !inputs.markdown && !inputs.json => inputs.markdown = true,
            Some("--verbose") if !inputs.verbose => inputs.verbose = true,
            Some("--self-test") if !inputs.self_test => inputs.self_test = true,
            Some("--pe")
            | Some("--microsoft-game-config")
            | Some("--content")
            | Some("--save-dir")
            | Some("--output") => {
                let slot = match flag.to_str() {
                    Some("--pe") => &mut inputs.pe,
                    Some("--microsoft-game-config") => &mut inputs.microsoft_game_config,
                    Some("--content") => &mut inputs.content,
                    Some("--save-dir") => &mut inputs.save_dir,
                    _ => &mut inputs.output,
                };
                let Some(value) = args.next() else {
                    return usage_error();
                };
                if slot.is_some() || value.is_empty() || value.as_encoded_bytes().starts_with(b"--")
                {
                    return usage_error();
                }
                *slot = Some(PathBuf::from(value));
            }
            _ => return usage_error(),
        }
    }
    if inputs.microsoft_game_config.is_some() && inputs.pe.is_none() {
        return usage_error();
    }

    let report = gather(&inputs);
    let mode = if inputs.json {
        Mode::Json
    } else if inputs.markdown {
        Mode::Markdown
    } else {
        Mode::Text
    };
    let rendered = render(&report, mode, inputs.verbose);
    match &inputs.output {
        Some(path) => match std::fs::write(path, rendered) {
            Ok(()) => println!("Doctor report written; review it before sharing."),
            Err(_) => {
                eprintln!("doctor: could not write the requested report file");
                return ExitCode::FAILURE;
            }
        },
        None => print!("{rendered}"),
    }
    report.exit_code()
}

fn gather(inputs: &Inputs) -> Report {
    let mut facts: Vec<(&'static str, Fact)> = Vec::new();
    let mut checks: Vec<Check> = Vec::new();

    facts.push((
        "build_architecture",
        Fact::Text(std::env::consts::ARCH.to_owned()),
    ));
    facts.push(("target", Fact::Text(target_triple())));
    facts.push(("xenora_version", Fact::Text(XENORA_VERSION.to_owned())));
    facts.push((
        "build_revision",
        Fact::Text(
            option_env!("XENORA_BUILD_REVISION")
                .unwrap_or("unknown")
                .to_owned(),
        ),
    ));
    facts.push((
        "build_dirty",
        Fact::Bool(option_env!("XENORA_BUILD_DIRTY") == Some("true")),
    ));
    facts.push(("debug_assertions", Fact::Bool(cfg!(debug_assertions))));
    facts.push(("schema_version", Fact::Number(u64::from(SCHEMA_VERSION))));

    let macos_release = macos_release();
    facts.push((
        "macos_release",
        Fact::Text(match &macos_release {
            Some(release) => release.clone(),
            None if cfg!(target_os = "macos") => "unavailable".to_owned(),
            None => "unavailable for this build target".to_owned(),
        }),
    ));
    checks.push(Check::new(
        "host",
        "macOS release",
        if macos_release.is_some() {
            Status::Pass
        } else {
            Status::Unknown
        },
        macos_release.as_deref().unwrap_or("unavailable"),
    ));

    let macos_build = macos_build();
    facts.push((
        "macos_build",
        Fact::Text(match &macos_build {
            Some(build) => build.clone(),
            None if cfg!(target_os = "macos") => "unavailable".to_owned(),
            None => "unavailable for this build target".to_owned(),
        }),
    ));
    checks.push(Check::new(
        "host",
        "macOS build",
        if macos_build.is_some() {
            Status::Pass
        } else {
            Status::Unknown
        },
        macos_build.as_deref().unwrap_or("unavailable"),
    ));

    #[cfg(target_os = "macos")]
    {
        if let Some(brand) = sysctl_string("machdep.cpu.brand_string") {
            facts.push(("cpu_brand", Fact::Text(brand)));
        }
        if let Some(memsize) = sysctl_u64("hw.memsize") {
            facts.push(("physical_memory_bytes", Fact::Number(memsize)));
            checks.push(Check::new(
                "host",
                "Physical memory",
                Status::Pass,
                format!("{memsize} bytes"),
            ));
        } else {
            checks.push(Check::new(
                "host",
                "Physical memory",
                Status::Unknown,
                "unavailable",
            ));
        }
        match sysctl_u64("sysctl.proc_translated") {
            Some(0) => checks.push(Check::new(
                "host",
                "Rosetta translation",
                Status::Pass,
                "native execution",
            )),
            Some(_) => checks.push(Check::new(
                "host",
                "Rosetta translation",
                Status::Warn,
                "process is running under Rosetta translation",
            )),
            None => checks.push(Check::new(
                "host",
                "Rosetta translation",
                Status::Unknown,
                "unavailable",
            )),
        }
        if let Some(perf) = sysctl_u64("hw.perflevel0.physicalcpu") {
            facts.push(("performance_cores", Fact::Number(perf)));
        }
        if let Some(eff) = sysctl_u64("hw.perflevel1.physicalcpu") {
            facts.push(("efficiency_cores", Fact::Number(eff)));
        }
        // Swap use is informational: macOS swaps under memory pressure on
        // healthy systems, so presence of swap is reported as a fact and a
        // detected-value pass, never as a failure or a performance claim.
        match swap_used_mib() {
            Some(mib) => {
                facts.push(("swap_used_mib", Fact::Number(mib)));
                checks.push(Check::new(
                    "host",
                    "Swap in use",
                    Status::Pass,
                    format!("{mib} MiB (informational)"),
                ));
            }
            None => checks.push(Check::new(
                "host",
                "Swap in use",
                Status::Unknown,
                "unavailable",
            )),
        }
        match sysctl_u64("kern.memorystatus_vm_pressure_level") {
            Some(level) => {
                facts.push(("memory_pressure_level", Fact::Number(level)));
                checks.push(Check::new(
                    "host",
                    "Memory pressure level",
                    Status::Pass,
                    format!("{level} (raw kern.memorystatus_vm_pressure_level, informational)"),
                ));
            }
            None => checks.push(Check::new(
                "host",
                "Memory pressure level",
                Status::Unknown,
                "unavailable",
            )),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        checks.push(Check::new(
            "host",
            "Physical memory",
            Status::Unknown,
            "unavailable",
        ));
        checks.push(Check::new(
            "host",
            "Rosetta translation",
            Status::Skip,
            "not applicable to this build target",
        ));
        checks.push(Check::new(
            "host",
            "Swap in use",
            Status::Skip,
            "not applicable to this build target",
        ));
        checks.push(Check::new(
            "host",
            "Memory pressure level",
            Status::Skip,
            "not applicable to this build target",
        ));
    }

    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    facts.push(("logical_cpu_cores", Fact::Number(cores as u64)));
    checks.push(Check::new(
        "host",
        "Logical CPU cores",
        if cores > 0 {
            Status::Pass
        } else {
            Status::Unknown
        },
        if cores > 0 {
            cores.to_string()
        } else {
            "unavailable".to_owned()
        },
    ));

    match storage_free_kib() {
        Some(kib) => {
            facts.push(("temp_volume_free_kib", Fact::Number(kib)));
            checks.push(Check::new(
                "host",
                "Temporary volume free space",
                if kib >= 1024 * 1024 {
                    Status::Pass
                } else {
                    Status::Warn
                },
                format!("{kib} KiB available"),
            ));
        }
        None => checks.push(Check::new(
            "host",
            "Temporary volume free space",
            Status::Unknown,
            "unavailable",
        )),
    }

    let temp_writable = temp_writable_probe();
    facts.push(("temp_dir_writable", Fact::Bool(temp_writable)));
    checks.push(Check::new(
        "host",
        "Temporary directory writable",
        if temp_writable {
            Status::Pass
        } else {
            Status::Fail
        },
        if temp_writable {
            "writable"
        } else {
            "write probe failed"
        },
    ));

    // Legacy device lines (kept verbatim in text mode).
    let metal_included = cfg!(all(target_arch = "aarch64", target_os = "macos"));
    facts.push((
        "metal_backend",
        Fact::Text(
            if metal_included {
                "included in build"
            } else {
                "unavailable for this build target"
            }
            .to_owned(),
        ),
    ));
    checks.push(Check::new(
        "metal",
        "Native Metal backend",
        if metal_included {
            Status::Pass
        } else {
            Status::Unknown
        },
        if metal_included {
            "included in build"
        } else {
            "unavailable for this build target"
        },
    ));

    let devices = devices::query();
    let audio_detail = devices
        .audio_count
        .map(|count| count.to_string())
        .unwrap_or_else(|| "unavailable".to_owned());
    facts.push(("coreaudio_device_count", Fact::Text(audio_detail.clone())));
    checks.push(device_check(
        "audio",
        "CoreAudio devices",
        devices.audio_count.map(|c| c.to_string()),
        "count",
    ));
    let default_output = match devices.default_output {
        Some(true) => "present",
        Some(false) => "none",
        None => "unavailable",
    };
    facts.push((
        "coreaudio_default_output",
        Fact::Text(default_output.to_owned()),
    ));
    checks.push(Check::new(
        "audio",
        "CoreAudio default output",
        if devices.default_output.is_some() {
            Status::Pass
        } else {
            Status::Unknown
        },
        default_output,
    ));
    facts.push((
        "gamecontroller_count",
        Fact::Text(
            devices
                .controller_count
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unavailable".to_owned()),
        ),
    ));
    checks.push(device_check(
        "input",
        "GameController connected controllers",
        devices.controller_count.map(|c| c.to_string()),
        "count",
    ));
    match &devices.metal_default_device {
        Some(Some(name)) => {
            facts.push(("metal_default_device", Fact::Text(name.clone())));
            checks.push(Check::new(
                "metal",
                "Metal default device",
                Status::Pass,
                name.clone(),
            ));
        }
        Some(None) => {
            facts.push((
                "metal_default_device",
                Fact::Text("none detected".to_owned()),
            ));
            checks.push(Check::new(
                "metal",
                "Metal default device",
                Status::Warn,
                "no Metal device detected",
            ));
        }
        None => {
            facts.push(("metal_default_device", Fact::Text("unavailable".to_owned())));
            checks.push(Check::new(
                "metal",
                "Metal default device",
                Status::Unknown,
                "unavailable for this build target",
            ));
        }
    }
    if let Some(working) = devices.metal_recommended_working_set_bytes {
        facts.push(("metal_recommended_working_set_bytes", Fact::Number(working)));
        checks.push(Check::new(
            "metal",
            "Metal recommended working set",
            Status::Pass,
            format!("{working} bytes"),
        ));
    }
    if let Some(max_buffer) = devices.metal_max_buffer_length {
        facts.push(("metal_max_buffer_length", Fact::Number(max_buffer)));
        checks.push(Check::new(
            "metal",
            "Metal max buffer length",
            Status::Pass,
            format!("{max_buffer} bytes"),
        ));
    }
    // Guarded Metal capability detection (IRONHEART Doctor 3.0). Each fact
    // is present only when the default device answered the public selector;
    // a missing fact means "not reported by this device/OS", never
    // "unsupported". Detection is not pipeline execution: mesh, raytracing
    // and indirect execution remain Phoenix-owned runtime verification.
    for (fact_key, value, name) in [
        (
            "metal_has_unified_memory",
            devices.metal_has_unified_memory,
            "Metal unified memory",
        ),
        (
            "metal_is_low_power",
            devices.metal_is_low_power,
            "Metal low-power device",
        ),
        (
            "metal_supports_raytracing",
            devices.metal_supports_raytracing,
            "Metal raytracing support (detected)",
        ),
    ] {
        if let Some(detected) = value {
            facts.push((fact_key, Fact::Bool(detected)));
            checks.push(Check::new(
                "metal",
                name,
                Status::Pass,
                if name.contains("raytracing") {
                    format!("{detected}; detected capability only, not an execution test")
                } else {
                    detected.to_string()
                },
            ));
        }
    }
    if let Some(support) = devices.metal_argument_buffers_support {
        facts.push(("metal_argument_buffers_support", Fact::Number(support)));
        checks.push(Check::new(
            "metal",
            "Metal argument buffers support (detected)",
            Status::Pass,
            format!("{support} (raw MTLArgumentBuffersSupport value; detected only)"),
        ));
    }

    // Audio backend selection mirrors the loader policy
    // (crates/loader/src/services/xaudio2_audio.rs): explicit env values are
    // honored verbatim, unset means automatic CoreAudio preference with
    // offline-capture fallback. Doctor only reports the configured policy;
    // it does not open a native stream outside --self-test.
    let configured_backend = audio_output_policy();
    facts.push((
        "audio_backend_configured",
        Fact::Text(configured_backend.to_owned()),
    ));
    checks.push(Check::new(
        "audio",
        "Configured audio backend",
        if configured_backend == "invalid" {
            Status::Fail
        } else {
            Status::Pass
        },
        if configured_backend == "invalid" {
            "XENORA_AUDIO_OUTPUT must be offline or coreaudio"
        } else {
            configured_backend
        },
    ));
    checks.push(Check::new(
        "audio",
        "Audio backend policy",
        Status::Pass,
        "Core Audio preferred by default on supported macOS; automatic failures fall back to offline capture with a diagnostic",
    ));
    let interpolation = audio_interpolation_policy();
    facts.push((
        "audio_interpolation_configured",
        Fact::Text(interpolation.to_owned()),
    ));
    checks.push(Check::new(
        "audio",
        "Configured audio interpolation",
        if interpolation == "invalid" {
            Status::Fail
        } else {
            Status::Pass
        },
        if interpolation == "invalid" {
            "XENORA_AUDIO_INTERPOLATION must be linear or cubic"
        } else {
            interpolation
        },
    ));

    // Effective-configuration reporting (IRONHEART V1, docs/configuration.md):
    // precedence is CLI flag > environment > built-in default. Doctor
    // reports whether an override is present, never its value, so roots
    // (which may contain usernames) stay out of shareable reports.
    for (var, fact_key, label) in [
        ("XENORA_SAVE_ROOT", "save_root_configured", "Save root"),
        (
            "XENORA_PROFILE_ROOT",
            "profile_root_configured",
            "Profile root",
        ),
    ] {
        let configured = std::env::var_os(var).is_some_and(|value| !value.is_empty());
        facts.push((fact_key, Fact::Bool(configured)));
        checks.push(Check::new(
            "configuration",
            label,
            Status::Pass,
            if configured {
                "environment override present (value not reported)"
            } else {
                "built-in default root"
            },
        ));
    }

    // Compiled-in subsystem inventory. Presence in the binary is a fact;
    // functional verification happens only under --self-test below.
    for (name, detail) in [
        ("Save storage (xenora-save)", "compiled in"),
        ("Import metadata (xenora-import-gen)", "compiled in"),
        ("Instruction decoder (xenora-decoder)", "compiled in"),
        ("Guest runtime loader (xenora-loader)", "compiled in"),
        ("Shader translation (xenora-shader)", "compiled in"),
        ("Media clock (xenora-media)", "compiled in"),
        ("Input routing (xenora-input)", "compiled in"),
        ("Profile directory (xenora-profile)", "compiled in"),
        ("Texture layouts (xenora-texture)", "compiled in"),
    ] {
        checks.push(Check::new(
            "subsystems",
            name,
            Status::Pass,
            format!("{detail}; --self-test verifies behavior"),
        ));
    }

    // Runtime execution configuration (Doctor 4.0): the scheduler quantum
    // the hosted runner compiles in as its default. Per-run sessions may
    // override it; Doctor reports the compiled default only.
    facts.push((
        "scheduler_default_quantum",
        Fact::Number(xenora_loader::scheduler::DEFAULT_QUANTUM as u64),
    ));
    checks.push(Check::new(
        "runtime",
        "Scheduler default quantum",
        Status::Pass,
        format!(
            "{} instructions (compiled default)",
            xenora_loader::scheduler::DEFAULT_QUANTUM
        ),
    ));

    // Cache-root status (Doctor 4.0): existence and a bounded entry count
    // per root. Root paths themselves are never reported (they contain the
    // username); roots are labelled by position only.
    for (index, root) in xenora_cache_roots().iter().enumerate() {
        let (label, exists_key, entries_key) = match index {
            0 => (
                "Cache root 1",
                "cache_root_0_exists",
                "cache_root_0_entries",
            ),
            1 => (
                "Cache root 2",
                "cache_root_1_exists",
                "cache_root_1_entries",
            ),
            _ => continue,
        };
        match cache_root_status(root) {
            Some(Some(count)) => {
                facts.push((exists_key, Fact::Bool(true)));
                facts.push((entries_key, Fact::Number(count)));
                checks.push(Check::new(
                    "cache",
                    label,
                    Status::Pass,
                    if count >= CACHE_ENTRY_CAP {
                        format!("exists, at least {count} entries (count capped)")
                    } else {
                        format!("exists, {count} entries")
                    },
                ));
            }
            Some(None) => {
                facts.push((exists_key, Fact::Bool(false)));
                checks.push(Check::new(
                    "cache",
                    label,
                    Status::Pass,
                    "absent (no cached data; created on demand)",
                ));
            }
            None => {
                checks.push(Check::new(
                    "cache",
                    label,
                    Status::Unknown,
                    "exists but could not be listed",
                ));
            }
        }
    }

    // Known limitations (Doctor 4.0): a stable factual pointer so a shared
    // report states the evidence scope without prose inference.
    facts.push((
        "known_limitations",
        Fact::Text("see README Current limitations".to_owned()),
    ));
    checks.push(Check::new(
        "runtime",
        "Known limitations",
        Status::Pass,
        "commercial/Xbox application execution unsupported; verified results are synthetic fixtures and bounded library services (README: Current limitations)",
    ));

    // Requested-input checks, preserving the historical labels and details.
    let pe = requested_check(
        "requested",
        "PE headers",
        inputs.pe.as_deref(),
        |path| xenora_loader::triage_file(path).is_ok_and(|report| report.is_amd64),
        "valid AMD64 PE32+",
        "expected a readable AMD64 PE32+ file",
    );
    let pe_ok = pe.status != Status::Fail;
    checks.push(pe);
    checks.push(requested_check(
        "requested",
        "Content directory",
        inputs.content.as_deref(),
        readable_directory,
        "readable",
        "expected a readable directory",
    ));
    checks.push(requested_check(
        "requested",
        "Save directory",
        inputs.save_dir.as_deref(),
        readable_directory,
        "readable (write access unchecked)",
        "expected a readable directory",
    ));
    match inputs.microsoft_game_config.as_deref() {
        Some(_) if !pe_ok => checks.push(Check::new(
            "requested",
            "MicrosoftGame.config",
            Status::Fail,
            "requires readable AMD64 PE32+ input",
        )),
        Some(path) => checks.push(check_manifest(
            path,
            inputs.pe.as_deref().expect("manifest requires PE"),
        )),
        None => checks.push(Check::new(
            "requested",
            "MicrosoftGame.config",
            Status::Skip,
            "skipped (unconfigured)",
        )),
    }

    if inputs.self_test {
        checks.extend(self_test_checks());
    }
    if inputs.verbose {
        checks.extend(dev_tool_checks());
    }

    Report { facts, checks }
}

fn device_check(
    section: &'static str,
    name: &'static str,
    value: Option<String>,
    _unit: &'static str,
) -> Check {
    match value {
        Some(detail) => Check::new(section, name, Status::Pass, detail),
        None => Check::new(section, name, Status::Unknown, "unavailable"),
    }
}

fn requested_check(
    section: &'static str,
    name: &'static str,
    path: Option<&Path>,
    check: impl FnOnce(&Path) -> bool,
    success: &'static str,
    failure: &'static str,
) -> Check {
    match path {
        None => Check::new(section, name, Status::Skip, "skipped (unconfigured)"),
        Some(path) if check(path) => Check::new(section, name, Status::Pass, success),
        Some(_) => Check::new(section, name, Status::Fail, failure),
    }
}

fn check_manifest(path: &Path, pe: &Path) -> Check {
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
        Ok(target) => Check::new(
            "requested",
            "MicrosoftGame.config",
            Status::Pass,
            format!(
                "selected executable declaration matched (declared target: {})",
                target.as_deref().unwrap_or("unspecified")
            ),
        ),
        Err(reason) => Check::new("requested", "MicrosoftGame.config", Status::Fail, reason),
    }
}

fn self_test_checks() -> Vec<Check> {
    // IRONHEART V1 expanded the original three probes. Every probe is
    // bounded, opt-in (only under --self-test), non-destructive, and uses
    // authored in-memory or temporary-directory fixtures. None opens a
    // native audio stream or produces audible output.
    let probes: [(&str, bool, &str, &str); 9] = [
        (
            "Save round-trip",
            self_test_save_roundtrip(),
            "committed bytes matched after reopen",
            "round-trip failed",
        ),
        (
            "Import CSV parse",
            self_test_import_csv(),
            "authored fixture parsed",
            "parse failed",
        ),
        (
            "Decoder smoke",
            self_test_decoder(),
            "end-program word decoded",
            "decode failed",
        ),
        (
            "Media timestamp conversion",
            self_test_media_clock(),
            "100-ns unit positions matched exact sample-rate expectations",
            "clock conversion mismatch",
        ),
        (
            "Input state transition",
            self_test_input_transition(),
            "connect/state/disconnect produced the authored slot transitions",
            "input transition mismatch",
        ),
        (
            "Filesystem round-trip",
            self_test_filesystem_roundtrip(),
            "temporary file bytes matched after read-back",
            "filesystem round-trip failed",
        ),
        (
            "Configuration validation",
            self_test_configuration(),
            "effective audio settings are valid",
            "an effective audio setting is invalid",
        ),
        (
            "Profile fixture isolation",
            self_test_profile_fixture(),
            "fixture handles duplicated and closed without cross-user leakage",
            "profile fixture check failed",
        ),
        (
            "Cache roots",
            self_test_cache_roots(),
            "Xenora cache roots are directories (or absent), never symlinks",
            "a Xenora cache root is unsafe",
        ),
    ];
    probes
        .into_iter()
        .map(|(name, ok, pass, fail)| {
            Check::new(
                "self-test",
                name,
                if ok { Status::Pass } else { Status::Fail },
                if ok { pass } else { fail },
            )
        })
        .collect()
}

fn probe_dir(tag: &str) -> Option<PathBuf> {
    probe_dir_in(&std::env::temp_dir(), tag, std::process::id())
}

/// Create a probe directory exclusively: a pre-existing path (leftover,
/// PID reuse, or planted by another process — possibly a symlink) is
/// never reused and never later deleted by cleanup, because cleanup may
/// only remove what this call created. Suffixes disambiguate collisions.
fn probe_dir_in(root: &Path, tag: &str, pid: u32) -> Option<PathBuf> {
    for attempt in 0..16u32 {
        let name = if attempt == 0 {
            format!("xenora-doctor-{tag}-{pid}")
        } else {
            format!("xenora-doctor-{tag}-{pid}-{attempt}")
        };
        let dir = root.join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => return Some(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn self_test_save_roundtrip() -> bool {
    let Some(dir) = probe_dir("save") else {
        return false;
    };
    let outcome = (|| {
        let provider = xenora_save::SaveProvider::open(&dir, 1024 * 1024).ok()?;
        let container = provider.create_container("doctor-self-test").ok()?;
        let mut update = container.create_update().ok()?;
        update.write_blob("probe", b"doctor").ok()?;
        update.submit().ok()?;
        drop(container);
        provider.close();
        let provider = xenora_save::SaveProvider::open(&dir, 1024 * 1024).ok()?;
        let container = provider.create_container("doctor-self-test").ok()?;
        let bytes = container.read_blob("probe").ok()?;
        container.close();
        provider.close();
        Some(bytes == b"doctor")
    })()
    .unwrap_or(false);
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

fn self_test_import_csv() -> bool {
    let Some(dir) = probe_dir("imports") else {
        return false;
    };
    let path = dir.join("imports.csv");
    let outcome = std::fs::write(
        &path,
        "module,symbol_or_ordinal,iat_rva\n\"m.dll\",\"f\",0x10\n",
    )
    .is_ok()
        && xenora_import_gen::parse_csv(path.to_str().unwrap_or_default())
            .is_ok_and(|records| records.len() == 1 && records[0].module == "m.dll");
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

fn self_test_decoder() -> bool {
    // s_end_program (0xbf81_0000) from the public fixture corpus.
    let bytes = 0xbf81_0000u32.to_le_bytes();
    xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030, &bytes)
        .is_ok_and(|instructions| instructions.len() == 1 && instructions[0].byte_len == 4)
}

fn self_test_media_clock() -> bool {
    // Expectations are literal: 48,000 samples at 48 kHz are exactly one
    // second (10,000,000 100-ns units), and 441 samples at 44.1 kHz are
    // exactly 100,000 units. Neither value is derived from the crate's own
    // conversion code.
    let sync =
        match xenora_media::AvSynchronizer::once(48_000, 10 * xenora_media::MEDIA_UNITS_PER_SECOND)
        {
            Ok(sync) => sync,
            Err(_) => return false,
        };
    if sync.advance_audio_samples(48_000).is_err()
        || sync.master_time_units() != Ok(xenora_media::MEDIA_UNITS_PER_SECOND)
    {
        return false;
    }
    let sync44 =
        match xenora_media::AvSynchronizer::once(44_100, 10 * xenora_media::MEDIA_UNITS_PER_SECOND)
        {
            Ok(sync) => sync,
            Err(_) => return false,
        };
    sync44.advance_audio_samples(441).is_ok() && sync44.master_time_units() == Ok(100_000)
}

fn self_test_input_transition() -> bool {
    use xenora_input::router::{InputConfig, Router};
    let mut router = Router::new(InputConfig::default());
    let Some(slot) = router.connect_device(41) else {
        return false;
    };
    let pressed = xenora_input::PadState {
        buttons: xenora_input::buttons::A,
        left_trigger: 128,
        ..Default::default()
    };
    if !router.device_state(41, pressed, 0) {
        return false;
    }
    let Some(observed) = router.output(0).get(usize::from(slot)).copied().flatten() else {
        return false;
    };
    if observed != pressed {
        return false;
    }
    if !router.disconnect_device(41) || router.device_slot(41).is_some() {
        return false;
    }
    // After disconnect the device is forgotten: further reports are refused.
    !router.device_state(41, pressed, 1)
}

fn self_test_filesystem_roundtrip() -> bool {
    let Some(dir) = probe_dir("fs") else {
        return false;
    };
    let path = dir.join("probe.bin");
    let payload = b"ironheart doctor filesystem probe";
    let outcome = std::fs::write(&path, payload).is_ok()
        && std::fs::read(&path).is_ok_and(|bytes| bytes == payload);
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

fn self_test_configuration() -> bool {
    audio_output_policy() != "invalid" && audio_interpolation_policy() != "invalid"
}

fn self_test_profile_fixture() -> bool {
    let directory = xenora_profile::LocalUserDirectory::with_default_fixture();
    let outcome = (|| {
        let ids = directory.local_user_ids().ok()?;
        if ids.len() != 1 {
            return None;
        }
        let handle = directory.user_handle(ids[0]).ok()?;
        let duplicate = handle.duplicate().ok()?;
        let same = duplicate.same_user(&handle).unwrap_or(false);
        handle.close();
        duplicate.close();
        Some(same)
    })()
    .unwrap_or(false);
    directory.close();
    outcome
}

fn self_test_cache_roots() -> bool {
    // Mirrors scripts/sentinel/cache_tool.py root selection. Doctor only
    // verifies that existing roots are real directories; it never deletes.
    let roots = xenora_cache_roots();
    roots
        .iter()
        .all(|root| match std::fs::symlink_metadata(root) {
            Ok(metadata) => metadata.is_dir() && !metadata.file_type().is_symlink(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        })
}

/// Cap on entries counted per cache root: enough to distinguish "absent",
/// "small" and "large" without walking an unbounded tree.
const CACHE_ENTRY_CAP: u64 = 10_000;

/// Existence and bounded top-level entry count for one cache root:
/// `Some(Some(count))` when listed, `Some(None)` when absent, `None` when
/// present but unreadable.
fn cache_root_status(root: &Path) -> Option<Option<u64>> {
    if !root.exists() {
        return Some(None);
    }
    let entries = std::fs::read_dir(root).ok()?;
    let mut count = 0u64;
    for entry in entries {
        if count >= CACHE_ENTRY_CAP {
            break;
        }
        let _ = entry;
        count += 1;
    }
    Some(Some(count))
}

fn xenora_cache_roots() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) else {
        return Vec::new();
    };
    let home = PathBuf::from(home);
    let xdg = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cache"));
    vec![xdg.join("xenora"), home.join("Library/Caches/Xenora")]
}

/// Hard cap on bytes kept from any probe subprocess. Version banners,
/// `df`, `sw_vers` and `sysctl` answers are all far smaller; anything
/// larger is a malfunctioning or hostile tool and is discarded whole.
const PROBE_OUTPUT_CAP: usize = 8 * 1024;
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Run a probe tool with bounded output and bounded time: the child's
/// stdout is read through an 8 KiB cap on a side thread while the main
/// thread polls `try_wait`; on timeout the child is killed and reaped.
/// Returns `None` on spawn failure, timeout, or oversized output, so
/// callers keep their existing Unknown/Skip mapping. Nothing is read
/// into memory unboundedly, whatever the tool in PATH does.
fn run_probe<I, S>(program: &str, args: I) -> Option<(bool, Vec<u8>)>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout
            .by_ref()
            .take((PROBE_OUTPUT_CAP + 1) as u64)
            .read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };
    let _ = child.wait();
    let bytes = reader.join().ok()?;
    let status = status?;
    if bytes.len() > PROBE_OUTPUT_CAP {
        return None;
    }
    Some((status.success(), bytes))
}

fn dev_tool_checks() -> Vec<Check> {
    let mut checks = Vec::new();
    for (name, program, args) in [
        ("rustc", "rustc", ["--version"].as_slice()),
        ("cargo", "cargo", ["--version"].as_slice()),
        ("git", "git", ["--version"].as_slice()),
        ("clang", "clang", ["--version"].as_slice()),
        ("xcodebuild", "xcodebuild", ["-version"].as_slice()),
    ] {
        let version = run_probe(program, args.iter().copied())
            .filter(|(success, _)| *success)
            .and_then(|(_, stdout)| first_safe_line(&stdout));
        checks.push(match version {
            Some(version) => Check::new("development", name, Status::Pass, version),
            None => Check::new("development", name, Status::Skip, "not available"),
        });
    }
    checks
}

/// First line of a tool version banner, only when it is a short printable
/// label containing no path separators or other report-unsafe characters.
fn first_safe_line(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let line = text.lines().next()?.trim();
    safe_label(line).then(|| line.to_owned())
}

fn safe_label(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        && !text.contains(['/', '\\', ':', '@'])
}

/// Free space on the temporary volume in KiB, parsed from `df -k` output.
/// Only the numeric column is used; the path is passed to the subprocess
/// but never appears in the report.
fn storage_free_kib() -> Option<u64> {
    let dir = std::env::temp_dir();
    let (success, stdout) = run_probe("/bin/df", [std::ffi::OsStr::new("-k"), dir.as_os_str()])?;
    if !success {
        return None;
    }
    let text = std::str::from_utf8(&stdout).ok()?;
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // df columns: Filesystem 1024-blocks Used Available Capacity Mounted-on
        if fields.len() >= 4
            && let Ok(kib) = fields[3].parse::<u64>()
        {
            return Some(kib);
        }
    }
    None
}

fn temp_writable_probe() -> bool {
    temp_writable_probe_in(&std::env::temp_dir(), std::process::id())
}

/// Exclusive-create variant: a file already at the probe path is never
/// truncated, and only a file this probe created is removed afterwards,
/// so a default (non-self-test) doctor run cannot delete a pre-existing
/// user file that happens to sit at the predictable path.
fn temp_writable_probe_in(root: &Path, pid: u32) -> bool {
    use std::io::Write;
    for attempt in 0..16u32 {
        let name = if attempt == 0 {
            format!("xenora-doctor-probe-{pid}")
        } else {
            format!("xenora-doctor-probe-{pid}-{attempt}")
        };
        let path = root.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                let written = file.write_all(b"x").is_ok();
                drop(file);
                if written {
                    let _ = std::fs::remove_file(&path);
                }
                return written;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        }
    }
    false
}

fn target_triple() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

fn render(report: &Report, mode: Mode, verbose: bool) -> String {
    match mode {
        Mode::Json => render_json(report),
        Mode::Markdown => render_markdown(report),
        Mode::Text => render_text(report, verbose),
    }
}

fn render_text(report: &Report, verbose: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Build architecture: {}\n",
        report.fact_text("build_architecture")
    ));
    out.push_str(&format!(
        "macOS release: {}\n",
        report.fact_text("macos_release")
    ));
    out.push_str(&format!(
        "Native Metal backend: {}\n",
        report.fact_text("metal_backend")
    ));
    out.push_str(&format!(
        "CoreAudio devices: {}\n",
        report.fact_text("coreaudio_device_count")
    ));
    out.push_str(&format!(
        "CoreAudio default output: {}\n",
        report.fact_text("coreaudio_default_output")
    ));
    out.push_str(&format!(
        "GameController connected controllers: {}\n",
        report.fact_text("gamecontroller_count")
    ));
    for check in &report.checks {
        if check.section == "requested" {
            out.push_str(&format!("{}: {}\n", check.name, check.detail));
        }
    }
    out.push_str(&format!(
        "\nXenora {} (report schema {SCHEMA_VERSION}, target {})\n",
        report.fact_text("xenora_version"),
        report.fact_text("target")
    ));
    let mut current_section = "";
    for check in &report.checks {
        if matches!(check.section, "requested" | "metal" | "audio" | "input")
            && !verbose
            && !matches!(check.status, Status::Fail | Status::Warn)
        {
            // Metal/audio/input checks were already summarized above; the
            // Metal default device line is added below when detected.
            // FAIL/WARN checks always surface so their cause is never hidden.
            continue;
        }
        if check.section != current_section {
            current_section = check.section;
            out.push_str(&format!("[{}]\n", check.section));
        }
        out.push_str(&format!(
            "  [{}] {}: {}\n",
            check.status.as_str(),
            check.name,
            check.detail
        ));
    }
    if let Some(Fact::Text(name)) = report.fact("metal_default_device")
        && name != "unavailable"
        && name != "none detected"
    {
        out.push_str(&format!("Metal default device: {name}\n"));
    }
    let (pass, warn, fail, skip, unknown) = report.counts();
    out.push_str(&format!(
        "\nDoctor summary: {pass} pass, {warn} warn, {fail} fail, {skip} skip, {unknown} unknown\n"
    ));
    out.push_str("Exit codes: 0 = no FAIL check, 1 = a FAIL check, 2 = usage error.\n");
    out.push_str("Review this report before sharing it in a public issue.\n");
    out
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn render_json(report: &Report) -> String {
    let (pass, warn, fail, skip, unknown) = report.counts();
    let mut out = String::from("{\n");
    out.push_str(&format!("  \"schema_version\": {SCHEMA_VERSION},\n"));
    out.push_str(&format!(
        "  \"xenora_version\": \"{}\",\n",
        json_escape(&report.fact_text("xenora_version"))
    ));
    out.push_str(&format!(
        "  \"target\": \"{}\",\n",
        json_escape(&report.fact_text("target"))
    ));
    out.push_str(&format!(
        "  \"debug_assertions\": {},\n",
        matches!(report.fact("debug_assertions"), Some(Fact::Bool(true)))
    ));
    out.push_str("  \"facts\": {");
    for (index, (key, value)) in report.facts.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        let rendered = match value {
            Fact::Text(text) => format!("\"{}\"", json_escape(text)),
            Fact::Number(number) => number.to_string(),
            Fact::Bool(flag) => flag.to_string(),
        };
        out.push_str(&format!("\"{}\": {rendered}", json_escape(key)));
    }
    out.push_str("},\n  \"checks\": [\n");
    for (index, check) in report.checks.iter().enumerate() {
        if index > 0 {
            out.push_str(",\n");
        }
        out.push_str(&format!(
            "    {{\"section\": \"{}\", \"name\": \"{}\", \"status\": \"{}\", \"detail\": \"{}\"}}",
            json_escape(check.section),
            json_escape(check.name),
            check.status.as_str(),
            json_escape(&check.detail)
        ));
    }
    out.push_str(&format!(
        "\n  ],\n  \"summary\": {{\"pass\": {pass}, \"warn\": {warn}, \"fail\": {fail}, \"skip\": {skip}, \"unknown\": {unknown}}}\n}}\n"
    ));
    out
}

fn markdown_escape(text: &str) -> String {
    text.replace('|', "/").replace('\n', " ")
}

fn render_markdown(report: &Report) -> String {
    let (pass, warn, fail, skip, unknown) = report.counts();
    let mut out = String::from("# Xenora Doctor report\n\n");
    out.push_str(&format!(
        "Xenora `{}` · target `{}` · report schema {SCHEMA_VERSION} · \
         {pass} pass, {warn} warn, {fail} fail, {skip} skip, {unknown} unknown\n\n",
        markdown_escape(&report.fact_text("xenora_version")),
        markdown_escape(&report.fact_text("target")),
    ));
    out.push_str("> Review this report before sharing. It contains no paths, usernames, or save contents.\n\n");
    let mut sections: Vec<&str> = Vec::new();
    for check in &report.checks {
        if !sections.contains(&check.section) {
            sections.push(check.section);
        }
    }
    for section in sections {
        out.push_str(&format!(
            "## {}\n\n| Check | Status | Detail |\n| --- | --- | --- |\n",
            section
        ));
        for check in report
            .checks
            .iter()
            .filter(|check| check.section == section)
        {
            out.push_str(&format!(
                "| {} | {} | {} |\n",
                markdown_escape(check.name),
                check.status.as_str(),
                markdown_escape(&check.detail)
            ));
        }
        out.push('\n');
    }
    out.push('\n');
    out
}

fn usage_error() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

#[cfg(target_os = "macos")]
fn macos_release() -> Option<String> {
    let (success, stdout) = run_probe("/usr/bin/sw_vers", ["-productVersion"])?;
    let release = std::str::from_utf8(&stdout).ok()?.trim();
    // Only print the dotted numeric release, even if the command fails or
    // returns unexpected output.
    (success
        && !release.is_empty()
        && release.len() <= 32
        && release
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())))
    .then(|| release.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn macos_release() -> Option<String> {
    None
}

/// Effective `XENORA_AUDIO_OUTPUT` policy, mirroring the loader resolver in
/// `crates/loader/src/services/xaudio2_audio.rs` (`resolve_backend`).
fn audio_output_policy() -> &'static str {
    match std::env::var("XENORA_AUDIO_OUTPUT").as_deref() {
        Ok("coreaudio") => "coreaudio",
        Ok("offline") => "offline",
        Ok(_) => "invalid",
        Err(std::env::VarError::NotPresent) => "unset (automatic)",
        Err(_) => "invalid",
    }
}

/// Effective `XENORA_AUDIO_INTERPOLATION` policy, mirroring the loader's
/// `prepare_output` resolution (unset and `linear` select linear mixing).
fn audio_interpolation_policy() -> &'static str {
    match std::env::var("XENORA_AUDIO_INTERPOLATION").as_deref() {
        Ok("linear") => "linear",
        Ok("cubic") => "cubic",
        Err(std::env::VarError::NotPresent) => "linear (default)",
        _ => "invalid",
    }
}

#[cfg(target_os = "macos")]
fn macos_build() -> Option<String> {
    let (success, stdout) = run_probe("/usr/bin/sw_vers", ["-buildVersion"])?;
    let build = std::str::from_utf8(&stdout).ok()?.trim();
    // Build identifiers such as "26C60" are short alphanumeric labels; only
    // that shape is reportable.
    (success
        && !build.is_empty()
        && build.len() <= 32
        && build
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.'))
    .then(|| build.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn macos_build() -> Option<String> {
    None
}

/// Used swap in MiB from `sysctl -n vm.swapusage` output of the form
/// `total = 2048.00M  used = 863.44M  free = 1184.56M  (encrypted)`.
/// Only the numeric `used` amount and its unit suffix are consumed.
#[cfg(target_os = "macos")]
fn swap_used_mib() -> Option<u64> {
    let (success, stdout) = run_probe("/usr/sbin/sysctl", ["-n", "vm.swapusage"])?;
    if !success {
        return None;
    }
    parse_swap_used_mib(std::str::from_utf8(&stdout).ok()?)
}

#[cfg(not(target_os = "macos"))]
fn swap_used_mib() -> Option<u64> {
    None
}

#[cfg(any(target_os = "macos", test))]
fn parse_swap_used_mib(text: &str) -> Option<u64> {
    let rest = text.split("used =").nth(1)?;
    let token = rest.split_whitespace().next()?;
    let (number, suffix) = token.split_at(
        token
            .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
            .unwrap_or(token.len()),
    );
    let value: f64 = number.parse().ok()?;
    let mib = match suffix {
        "G" => value * 1024.0,
        "M" | "" => value,
        "K" => value / 1024.0,
        _ => return None,
    };
    (mib.is_finite() && mib >= 0.0).then_some(mib as u64)
}

#[cfg(target_os = "macos")]
fn sysctl_string(key: &str) -> Option<String> {
    let (success, stdout) = run_probe("/usr/sbin/sysctl", ["-n", key])?;
    if !success {
        return None;
    }
    let text = std::str::from_utf8(&stdout).ok()?.trim();
    safe_label(text).then(|| text.to_owned())
}

#[cfg(target_os = "macos")]
fn sysctl_u64(key: &str) -> Option<u64> {
    let (success, stdout) = run_probe("/usr/sbin/sysctl", ["-n", key])?;
    if !success {
        return None;
    }
    let text = std::str::from_utf8(&stdout).ok()?.trim();
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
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

fn readable_directory(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(status: Status) -> Check {
        Check::new("test", "probe", status, "detail")
    }

    #[test]
    fn exit_code_fails_only_on_fail_checks() {
        assert_eq!(exit_code_for(&[]), ExitCode::SUCCESS);
        assert_eq!(
            exit_code_for(&[
                check(Status::Pass),
                check(Status::Warn),
                check(Status::Skip),
                check(Status::Unknown)
            ]),
            ExitCode::SUCCESS
        );
        assert_eq!(exit_code_for(&[check(Status::Fail)]), ExitCode::FAILURE);
    }

    #[test]
    fn json_escapes_quotes_and_controls() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }

    #[test]
    fn swap_usage_parses_only_the_used_amount() {
        assert_eq!(
            parse_swap_used_mib("total = 2048.00M  used = 863.44M  free = 1184.56M  (encrypted)"),
            Some(863)
        );
        assert_eq!(
            parse_swap_used_mib("total = 2.00G used = 1.50G free = 0.50G"),
            Some(1536)
        );
        assert_eq!(parse_swap_used_mib("no swap here"), None);
        assert_eq!(parse_swap_used_mib("used = bogus"), None);
    }

    #[test]
    fn probe_locations_never_clobber_preexisting_paths() {
        let root = std::env::temp_dir().join(format!("xenora-doctor-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // Pre-planted directory and file at the predictable first-choice
        // paths must survive: probes create exclusively and only remove
        // what they created.
        let planted_dir = root.join("xenora-doctor-save-4242");
        std::fs::create_dir(&planted_dir).unwrap();
        std::fs::write(planted_dir.join("keep.txt"), b"sentinel").unwrap();
        let planted_file = root.join("xenora-doctor-probe-4242");
        std::fs::write(&planted_file, b"sentinel").unwrap();

        let dir = probe_dir_in(&root, "save", 4242).unwrap();
        assert_ne!(dir, planted_dir);
        assert_eq!(
            std::fs::read(planted_dir.join("keep.txt")).unwrap(),
            b"sentinel"
        );
        let _ = std::fs::remove_dir_all(&dir);

        assert!(temp_writable_probe_in(&root, 4242));
        assert_eq!(std::fs::read(&planted_file).unwrap(), b"sentinel");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_runner_bounds_output_and_returns_small_output() {
        let (success, stdout) = run_probe("/bin/echo", ["hello"]).unwrap();
        assert!(success);
        assert_eq!(stdout, b"hello\n");
        // A missing binary is a clean None, not a panic.
        assert!(run_probe("/nonexistent/xenora-probe-missing", [] as [&str; 0]).is_none());
        // Oversized output is discarded whole rather than buffered.
        let big = run_probe("/bin/sh", ["-c", "head -c 100000 /dev/zero | tr '\\0' 'x'"]);
        assert!(big.is_none());
    }

    #[test]
    fn probe_runner_kills_a_hanging_tool() {
        let started = std::time::Instant::now();
        assert!(run_probe("/bin/sh", ["-c", "sleep 30"]).is_none());
        assert!(
            started.elapsed() < PROBE_TIMEOUT + std::time::Duration::from_secs(5),
            "hanging probe must be killed near the deadline, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn expanded_self_test_probes_pass_on_authored_fixtures() {
        assert!(self_test_media_clock());
        assert!(self_test_input_transition());
        assert!(self_test_filesystem_roundtrip());
        assert!(self_test_profile_fixture());
        // Cache roots are deliberately not unit-asserted: they depend on
        // the developer machine's real home directory.
    }

    #[test]
    fn safe_labels_reject_paths_and_controls() {
        assert!(safe_label("Apple M5"));
        assert!(safe_label("rustc 1.100.0 (0ef1bc386 2026-11-09)"));
        assert!(!safe_label("/usr/local/bin/rustc"));
        assert!(!safe_label("user@host"));
        assert!(!safe_label(""));
        assert!(!safe_label(&"x".repeat(65)));
    }

    #[test]
    fn rendered_reports_carry_schema_and_status_counts() {
        let report = Report {
            facts: vec![
                ("build_architecture", Fact::Text("aarch64".to_owned())),
                ("macos_release", Fact::Text("27.3".to_owned())),
                ("metal_backend", Fact::Text("included in build".to_owned())),
                ("coreaudio_device_count", Fact::Text("2".to_owned())),
                ("coreaudio_default_output", Fact::Text("present".to_owned())),
                ("gamecontroller_count", Fact::Text("0".to_owned())),
                ("xenora_version", Fact::Text("0.0.0".to_owned())),
                ("target", Fact::Text("aarch64-macos".to_owned())),
                ("debug_assertions", Fact::Bool(true)),
                ("metal_default_device", Fact::Text("unavailable".to_owned())),
            ],
            checks: vec![
                Check::new(
                    "requested",
                    "PE headers",
                    Status::Skip,
                    "skipped (unconfigured)",
                ),
                Check::new("host", "Logical CPU cores", Status::Pass, "8"),
            ],
        };
        let json = render_json(&report);
        assert!(json.contains("\"schema_version\": 1"), "{json}");
        assert!(json.contains("\"status\": \"SKIP\""), "{json}");
        let markdown = render_markdown(&report);
        assert!(markdown.contains("# Xenora Doctor report"), "{markdown}");
        assert!(markdown.contains("| SKIP |"), "{markdown}");
        let text = render_text(&report, false);
        assert!(text.contains("Build architecture: aarch64"), "{text}");
        assert!(
            text.contains("PE headers: skipped (unconfigured)"),
            "{text}"
        );
    }
}
