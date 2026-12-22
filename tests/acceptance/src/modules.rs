// SPDX-License-Identifier: GPL-3.0-or-later

//! V2: the original multi-module package in `fixtures/pe/acceptance-modules`.
//!
//! Expected order follows from the package's dependency graph (app → plugin →
//! shapes → core): providers attach before consumers, TLS callbacks before
//! static constructors, and detach runs in the reverse order. Both the guest's
//! own journal file and the loader's initialization records are checked
//! against it.

use std::sync::Arc;

use xenora_loader::imports::ImportRegistry;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::package::{
    PackageStartupError, PackageStartupLayout, PackageStartupResult, run_package_startup,
};
use xenora_loader::pe::DEFAULT_MAPPED_IMAGE_BUDGET;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{InitializationPhase, InitializationRecord};
use xenora_xtre::{ApplicationConfig, FailurePhase, GuestLayout};

use crate::app::{self, Launch};
use crate::record::{Failure, FailureClass, Record};

macro_rules! image {
    ($name:literal) => {
        include_bytes!(concat!("../../../fixtures/pe/acceptance-modules/", $name)).as_slice()
    };
}

pub const APP: &[u8] = image!("modules-app.exe");
pub const CORE: &[u8] = image!("core.dll");
pub const SHAPES: &[u8] = image!("shapes.dll");
pub const PLUGIN: &[u8] = image!("plugin.dll");
const PLUGIN_REFUSES: &[u8] = image!("fail/plugin.dll");
const SHAPES_WITHOUT_MAKE: &[u8] = image!("missing/shapes.dll");
const CYCLE_APP: &[u8] = image!("cycle/cycle-app.exe");
const LEFT: &[u8] = image!("cycle/left.dll");
const RIGHT: &[u8] = image!("cycle/right.dll");

const FIXTURE: &str = "fixtures/pe/acceptance-modules";
const JOURNAL: &str = r"C:\v2.txt";
const IMAGE_BASE: u64 = 0x1_0000_0000;
const LIMITATIONS: &str = "Explicitly supplied package images; no LoadLibrary, delay loading, \
     worker threads or unloading. A refused attach still detaches the refusing module and the \
     modules already attached, as Microsoft documents for a failed DllMain attach; the \
     TLS-callback-before-DllMain order within each module is Xenora's policy.";

/// Every step of a successful run, in the order the dependencies require.
pub const LIFECYCLE: [&str; 18] = [
    "core:ctor",
    "core:attach",
    "shapes:tls-attach",
    "shapes:ctor",
    "shapes:attach",
    "plugin:tls-attach",
    "plugin:ctor",
    "plugin:attach",
    "app:entry",
    "app:exit",
    "plugin:tls-detach",
    "plugin:dtor",
    "plugin:detach",
    "shapes:tls-detach",
    "shapes:dtor",
    "shapes:detach",
    "core:dtor",
    "core:detach live=0",
];

/// The steps of a refused `plugin.dll` attach. Microsoft's DllMain contract
/// says a DLL whose process attach returns FALSE receives DLL_PROCESS_DETACH,
/// and a process-initialization failure terminates the process, which detaches
/// the modules that already attached in reverse order (with their TLS
/// callbacks and static destructors). The TLS-callback-before-DllMain order
/// within each module is Xenora's deterministic policy.
const REFUSED_ATTACH: [&str; 16] = [
    "core:ctor",
    "core:attach",
    "shapes:tls-attach",
    "shapes:ctor",
    "shapes:attach",
    "plugin:tls-attach",
    "plugin:ctor",
    "plugin:attach-refused",
    "plugin:tls-detach",
    "plugin:dtor",
    "plugin:detach",
    "shapes:tls-detach",
    "shapes:dtor",
    "shapes:detach",
    "core:dtor",
    "core:detach live=0",
];

/// The application with the given companion images.
pub fn config(image: &[u8], name: &str, modules: &[(&str, &[u8])]) -> ApplicationConfig {
    let mut config = ApplicationConfig::single(name, image.to_vec(), 0);
    config.layout.image_base = IMAGE_BASE;
    for (name, bytes) in modules {
        config = config.with_module(*name, bytes.to_vec());
    }
    config
}

/// The complete, working package.
pub fn package() -> ApplicationConfig {
    config(
        APP,
        "modules-app.exe",
        &[
            ("core.dll", CORE),
            ("shapes.dll", SHAPES),
            ("plugin.dll", PLUGIN),
        ],
    )
}

fn record(case: &str, runtime: &str, expected: impl Into<String>) -> Record {
    Record {
        milestone: "V2",
        fixture: FIXTURE.into(),
        case: case.into(),
        engine: "dbt".into(),
        runtime: runtime.into(),
        gpu_backend: "none",
        expected: expected.into(),
        actual: String::new(),
        cleanup: String::new(),
        limitations: LIMITATIONS,
        failure: None,
        blocker: None,
    }
}

fn wrong(detail: impl Into<String>) -> Option<Failure> {
    Some(Failure::new(FailureClass::WrongResult, detail))
}

fn journal_lines(launch: &Launch) -> Vec<String> {
    launch
        .text(JOURNAL)
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// A successful run must exit 0, journal the lifecycle exactly and leave no
/// handle open.
pub fn check_lifecycle(case: &str, launch: &Launch) -> Record {
    let mut record = record(case, "XTRE", format!("exit 0, journal {LIFECYCLE:?}"));
    let journal = journal_lines(launch);
    record.actual = format!("{}; journal {journal:?}", launch.summary());
    record.cleanup = format!("open handles {}", launch.open_handles());
    record.failure = match &launch.result {
        Err(failure) => wrong(format!("startup failed: {failure}")),
        Ok(report) if report.exit_status != Some(0) => {
            wrong(format!("guest check {:?} failed", report.exit_status))
        }
        Ok(_) if journal != LIFECYCLE => wrong(format!("journal was {journal:?}")),
        Ok(_) => (launch.open_handles() != 0)
            .then(|| Failure::new(FailureClass::Leak, record.cleanup.clone())),
    };
    record
}

/// Run the package through the loader alone, with `shapes` as shapes.dll.
fn load_directly(
    shapes: &[u8],
) -> (
    Result<PackageStartupResult, PackageStartupError>,
    Arc<ServicesState>,
) {
    let package: Vec<PackageModule<'_>> = [
        ("modules-app.exe", APP),
        ("core.dll", CORE),
        ("shapes.dll", shapes),
        ("plugin.dll", PLUGIN),
    ]
    .into_iter()
    .map(|(file_name, bytes)| PackageModule { file_name, bytes })
    .collect();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let layout = GuestLayout::fixture();
    let result = run_package_startup(
        &package,
        PackageStartupLayout {
            arena: ModuleLayoutArena {
                base: IMAGE_BASE,
                size: DEFAULT_MAPPED_IMAGE_BUDGET,
            },
            stack_top: layout.stack_top,
            thread_tls_base: layout.tls_base,
        },
        0,
        registry,
        1_000_000,
        Some((Arc::clone(&state), 64)),
    );
    (result, state)
}

/// XTRE reports unresolved imports as counts. The loader's diagnostics must
/// name each importer and symbol.
fn missing_export_names() -> Record {
    let expected = ["modules-app.exe:XsMake", "plugin.dll:XsMake"];
    let mut record = record(
        "missing-export-names",
        "run_package_startup",
        format!("unresolved {expected:?}"),
    );
    let (result, state) = load_directly(SHAPES_WITHOUT_MAKE);
    record.cleanup = format!("open handles {}", state.open_handle_count());
    record.failure = match result {
        Err(PackageStartupError::UnresolvedImports(diagnostics)) => {
            let mut actual: Vec<String> = diagnostics
                .unresolved_imports()
                .map(|import| format!("{}:{}", import.file_name, import.symbol))
                .collect();
            actual.sort();
            record.actual = format!("unresolved {actual:?}");
            (actual != expected)
                .then(|| Failure::new(FailureClass::WrongResult, "unresolved set differs"))
        }
        Err(error) => wrong(format!("refused otherwise: {error}")),
        Ok(_) => wrong("the package was accepted"),
    };
    record
}

/// The loader's own record of initialization and shutdown.
fn loader_records() -> Record {
    let phase = |record: &InitializationRecord| {
        let phase = match record.phase {
            InitializationPhase::TlsCallback { .. } => "tls",
            InitializationPhase::DllMain => "attach",
            InitializationPhase::ProcessEntry => "entry",
            InitializationPhase::DllDetach => "detach",
            InitializationPhase::TlsDetach { .. } => "tls-detach",
        };
        format!("{}:{phase}", record.file_name)
    };
    let expected = [
        "core.dll:attach",
        "shapes.dll:tls",
        "shapes.dll:attach",
        "plugin.dll:tls",
        "plugin.dll:attach",
        "modules-app.exe:entry",
        "plugin.dll:tls-detach",
        "plugin.dll:detach",
        "shapes.dll:tls-detach",
        "shapes.dll:detach",
        "core.dll:detach",
    ];
    let mut record = record(
        "loader-records",
        "run_package_startup",
        format!("{expected:?}"),
    );
    let (result, state) = load_directly(SHAPES);
    record.cleanup = format!("open handles {}", state.open_handle_count());
    record.failure = match result {
        Err(error) => wrong(format!("startup failed: {error}")),
        Ok(result) => {
            let actual: Vec<String> = result
                .diagnostics
                .initialization
                .iter()
                .chain(&result.diagnostics.shutdown)
                .map(phase)
                .collect();
            record.actual = format!("{actual:?}");
            (actual != expected)
                .then(|| Failure::new(FailureClass::WrongResult, "loader order differs"))
        }
    };
    record
}

/// The circular pair initializes and runs the root. Left and right attach by
/// calling their cross-imports, whose nonzero results prove the circular
/// bindings resolved correct values before either initializer ran; the root
/// then exits `LeftValue() + 40` — 41 — proving its own circular import.
fn check_import_cycle() -> Record {
    let mut cycle = ApplicationConfig::single("cycle-app.exe", CYCLE_APP.to_vec(), 41);
    cycle.layout.image_base = IMAGE_BASE;
    cycle = cycle.with_module("left.dll", LEFT.to_vec());
    cycle = cycle.with_module("right.dll", RIGHT.to_vec());
    let mut record = record("import-cycle", "XTRE", "exit 41");
    let launch = app::launch(cycle, |_| {});
    record.actual = launch.summary();
    record.cleanup = format!("open handles {}", launch.open_handles());
    record.failure = match &launch.result {
        Err(failure) => wrong(format!("startup failed: {failure}")),
        Ok(report) if report.exit_status != Some(41) => {
            wrong(format!("guest check {:?} failed", report.exit_status))
        }
        Ok(_) => (launch.open_handles() != 0)
            .then(|| Failure::new(FailureClass::Leak, record.cleanup.clone())),
    };
    record
}

/// A package that must be refused: `phase`, every needle in the message, the
/// journal as given, and no open handle.
struct Refusal {
    case: &'static str,
    config: ApplicationConfig,
    phase: FailurePhase,
    needles: &'static [&'static str],
    journal: &'static [&'static str],
}

fn check_refusal(refusal: Refusal) -> Record {
    let mut record = record(
        refusal.case,
        "XTRE",
        format!(
            "refused in {:?} naming {:?}, journal {:?}",
            refusal.phase, refusal.needles, refusal.journal
        ),
    );
    let launch = app::launch(refusal.config, |_| {});
    let journal = journal_lines(&launch);
    record.actual = format!("{}; journal {journal:?}", launch.summary());
    record.cleanup = format!("open handles {}", launch.open_handles());
    record.failure = match &launch.result {
        Ok(_) => wrong("the package was accepted"),
        Err(failure) if failure.phase != refusal.phase => {
            wrong(format!("refused in {:?}: {failure}", failure.phase))
        }
        Err(failure)
            if !refusal
                .needles
                .iter()
                .all(|needle| failure.message.contains(needle)) =>
        {
            wrong(format!("the refusal does not explain itself: {failure}"))
        }
        Err(_) if journal != refusal.journal => wrong(format!("journal was {journal:?}")),
        Err(_) => (launch.open_handles() != 0)
            .then(|| Failure::new(FailureClass::Leak, record.cleanup.clone())),
    };
    record
}

/// The application image with its import directory RVA pointing outside it.
fn corrupt_imports() -> Vec<u8> {
    let mut image = APP.to_vec();
    let header = u32::from_le_bytes(image[0x3c..0x40].try_into().expect("e_lfanew")) as usize;
    // COFF header (24 bytes), PE32+ optional header up to the data
    // directories (112 bytes), then entry 1: the import table.
    let entry = header + 24 + 112 + 8;
    image[entry..entry + 4].copy_from_slice(&0x00ff_ff00u32.to_le_bytes());
    image
}

fn refusals() -> Vec<Refusal> {
    let full: &[(&str, &[u8])] = &[
        ("core.dll", CORE),
        ("shapes.dll", SHAPES),
        ("plugin.dll", PLUGIN),
    ];
    vec![
        Refusal {
            case: "missing-dependency",
            config: config(
                APP,
                "modules-app.exe",
                &[("core.dll", CORE), ("plugin.dll", PLUGIN)],
            ),
            phase: FailurePhase::Imports,
            // The app imports five names from shapes.dll and plugin.dll one.
            needles: &["missing-module=6"],
            journal: &[],
        },
        Refusal {
            case: "missing-export",
            config: config(
                APP,
                "modules-app.exe",
                &[
                    ("core.dll", CORE),
                    ("shapes.dll", SHAPES_WITHOUT_MAKE),
                    ("plugin.dll", PLUGIN),
                ],
            ),
            phase: FailurePhase::Imports,
            // Both consumers import XsMake.
            needles: &["missing-export=2"],
            journal: &[],
        },
        Refusal {
            case: "corrupt-import-directory",
            config: config(&corrupt_imports(), "modules-app.exe", full),
            phase: FailurePhase::Package,
            needles: &[],
            journal: &[],
        },
        Refusal {
            case: "refused-attach",
            config: config(
                APP,
                "modules-app.exe",
                &[
                    ("core.dll", CORE),
                    ("shapes.dll", SHAPES),
                    ("plugin.dll", PLUGIN_REFUSES),
                ],
            ),
            phase: FailurePhase::Initialization,
            needles: &["plugin.dll", "returned FALSE"],
            journal: &REFUSED_ATTACH,
        },
        Refusal {
            case: "dll-as-root",
            config: config(CORE, "core.dll", &[]),
            phase: FailurePhase::Config,
            needles: &["DLL"],
            journal: &[],
        },
    ]
}

/// The whole V2 suite. The good package runs again after every refusal, in
/// the same process, so a failure cannot leave state behind for the next run.
pub fn run_v2() -> Vec<Record> {
    let mut records = vec![
        check_lifecycle("lifecycle", &app::launch(package(), |_| {})),
        loader_records(),
        missing_export_names(),
        check_import_cycle(),
    ];
    for refusal in refusals() {
        let after = format!("lifecycle-after/{}", refusal.case);
        records.push(check_refusal(refusal));
        records.push(check_lifecycle(&after, &app::launch(package(), |_| {})));
    }
    records
}
