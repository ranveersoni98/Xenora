// SPDX-License-Identifier: GPL-3.0-or-later

//! V4: the complete lifecycle of the original application in
//! `fixtures/pe/acceptance-lifecycle`.
//!
//! The run is checked at every boundary it exposes: the shared static
//! compatibility report for each image before launch, XTRE's milestones, the
//! guest's journal of its own startup and teardown, the values it computed
//! from its configuration, its frame presentations and its open handles.
//! This is a synthetic, Windows-shaped application contract, not Xbox startup.

use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::{ServicesState, compat_report_json};
use xenora_xtre::{ApplicationConfig, FailurePhase, GraphicsBackend, Milestone};

use crate::app::{self, Launch};
use crate::record::{Blocker, Failure, FailureClass, Record};

/// `ReadFile` on the standard input handle fails with ERROR_INVALID_HANDLE.
pub const READFILE_ISSUE: &str = "https://github.com/ranveersoni98/Xenora/issues/1626";

pub const APP: &[u8] = include_bytes!("../../../fixtures/pe/acceptance-lifecycle/app.exe");
const ENGINE: &[u8] = include_bytes!("../../../fixtures/pe/acceptance-lifecycle/engine.dll");
const READFILE: &[u8] =
    include_bytes!("../../../fixtures/pe/acceptance-lifecycle/app_readfile.exe");
const UNSUPPORTED: &[u8] =
    include_bytes!("../../../fixtures/pe/acceptance-lifecycle/app_unsupported.exe");

const FIXTURE: &str = "fixtures/pe/acceptance-lifecycle";
const JOURNAL: &str = r"C:\v4.txt";
const RESULT: &str = r"C:\v4.res";
const SCOPE: &str = "v4-scope1";
const LIMITATIONS: &str = "Synthetic Windows-shaped application; no Xbox behaviour. Configuration \
     arrives on standard input because the host cannot seed guest files. The static report covers \
     one image at a time and does not know package exports or opt-in services.";

/// XTRE's milestones for a package with storage and graphics, in order.
const MILESTONES: [&str; 7] = [
    "config-validated",
    "services-prepared",
    "storage-scope-prepared",
    "graphics-prepared",
    "package-initialized",
    "package-shutdown",
    "exited",
];

const STARTUP: [&str; 4] = [
    "engine:tls-attach",
    "engine:attach",
    "app:tls-callback",
    "app:entry",
];
const RUN: [&str; 5] = [
    "app:configured",
    "app:runtime-ready",
    "app:workers-done",
    "app:frames-done",
    "app:teardown",
];
const SHUTDOWN: [&str; 2] = ["engine:tls-detach", "engine:detach"];

/// The guest's own configuration values.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub workers: u64,
    pub rounds: u64,
    pub frames: u64,
}

impl Settings {
    pub fn text(self) -> String {
        format!(
            "workers={}\nrounds={}\nframes={}\n",
            self.workers, self.rounds, self.frames
        )
    }

    /// Workers 1..=n each add `weight * r` for every round r.
    fn result(self) -> String {
        let total = self.workers * (self.workers + 1) / 2 * (self.rounds * (self.rounds - 1) / 2);
        format!("total={total}\ncallbacks={}\nfailures=0\n", self.workers)
    }
}

pub const SETTINGS: [Settings; 2] = [
    Settings {
        workers: 4,
        rounds: 100,
        frames: 2,
    },
    Settings {
        workers: 7,
        rounds: 33,
        frames: 3,
    },
];

fn package(image: &[u8], expected_exit: u32) -> ApplicationConfig {
    let mut config = ApplicationConfig::single("app.exe", image.to_vec(), expected_exit)
        .with_module("engine.dll", ENGINE.to_vec())
        .with_storage_scope(SCOPE)
        .with_graphics_backend(GraphicsBackend::Reference);
    config.gaming_runtime = true;
    config.layout.image_base = 0x1_0000_0000;
    config.step_budget = 5_000_000;
    config
}

/// The application as it is meant to be launched.
pub fn application() -> ApplicationConfig {
    package(APP, 0)
}

pub fn launch(config: ApplicationConfig, input: &str) -> Launch {
    app::launch(config, |state: &ServicesState| {
        state.set_standard_input(input.as_bytes());
    })
}

fn record(case: impl Into<String>, expected: impl Into<String>) -> Record {
    Record {
        milestone: "V4",
        fixture: FIXTURE.into(),
        case: case.into(),
        engine: "dbt".into(),
        runtime: "XTRE package, storage scope, reference graphics, Gaming Runtime".into(),
        gpu_backend: "reference",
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

/// Imports the static report may not know: package exports and the opt-in
/// Gaming Runtime lifecycle.
fn static_report(name: &str, image: &[u8], expected_gaps: &[&str]) -> Record {
    let mut record = record(
        format!("static-report/{name}"),
        format!("accepted, loader validation accepted, unknown imports {expected_gaps:?}"),
    );
    record.runtime = "compat_report_json and probe_pe_bytes".into();
    record.cleanup = "host-only".into();
    let report = compat_report_json(image).map_err(|error| error.to_string());
    let probe = probe_pe_bytes(image, &ProbeConfig::default()).map_err(|error| error.to_string());
    record.failure = match (report, probe) {
        (Ok(report), Ok(probe)) => {
            let mut gaps: Vec<String> = probe
                .imports
                .iter()
                .filter(|import| !import.is_supported)
                .map(|import| format!("{}!{}", import.dll, import.symbol))
                .collect();
            gaps.sort();
            let accepted = report.contains("\"status\":\"accepted\"")
                && report.contains("\"loader_validation\":\"accepted\"")
                && report.contains("\"scope\":\"static_only\"");
            record.actual = format!("accepted {accepted}, unknown imports {gaps:?}");
            if !accepted {
                wrong("the shared report did not accept the image")
            } else if gaps != expected_gaps {
                wrong(record.actual.clone())
            } else {
                None
            }
        }
        (report, probe) => Some(Failure::new(
            FailureClass::Setup,
            format!("{:?} {:?}", report.err(), probe.err()),
        )),
    };
    record
}

/// One successful lifecycle with `settings`.
pub fn check_lifecycle(case: &str, settings: Settings, launch: &Launch) -> Record {
    let journal: Vec<&str> = STARTUP.into_iter().chain(RUN).chain(SHUTDOWN).collect();
    let mut record = record(
        case,
        format!(
            "milestones {MILESTONES:?}, journal of {} steps, result {:?}, {} frames",
            journal.len(),
            settings.result(),
            settings.frames
        ),
    );
    let text = launch.text(JOURNAL).unwrap_or_default();
    let result = launch.text(RESULT).unwrap_or_default();
    let frames = launch.state.as_ref().map_or(0, |state| {
        let graphics = state.graphics.lock().expect("graphics context");
        let presentation = graphics.last_presentation.lock().expect("presentation");
        presentation.frame_index
    });
    record.actual = format!(
        "{}; journal {:?}; result {result:?}; {frames} frames",
        launch.summary(),
        text.lines().collect::<Vec<_>>()
    );
    record.cleanup = format!("open handles {}", launch.open_handles());
    record.failure = match &launch.result {
        Err(failure) => wrong(format!("launch failed: {failure}")),
        Ok(report) => {
            let milestones: Vec<&str> = report.milestones.iter().map(Milestone::kind).collect();
            if milestones != MILESTONES {
                wrong(format!("milestones {milestones:?}"))
            } else if text.lines().collect::<Vec<_>>() != journal {
                wrong("journal differs")
            } else if result != settings.result() {
                wrong(format!("result {result:?}"))
            } else if report.exit_status != Some(0)
                || report.storage_scope.as_deref() != Some(SCOPE)
            {
                wrong("report fields differ")
            } else if frames != settings.frames {
                wrong(format!("{frames} presentations"))
            } else {
                (launch.open_handles() != 0)
                    .then(|| Failure::new(FailureClass::Leak, record.cleanup.clone()))
            }
        }
    };
    record
}

/// A configuration the guest must reject before doing any work.
fn check_rejected_input(case: &str, input: &str, status: u32, step: &str) -> Record {
    let journal: Vec<&str> = STARTUP.into_iter().chain([step]).chain(SHUTDOWN).collect();
    let mut record = record(
        format!("rejected-config/{case}"),
        format!("exit {status}, journal {journal:?}"),
    );
    // Expecting the rejection status makes XTRE report it as a clean exit.
    let launch = launch(package(APP, status), input);
    let text = launch.text(JOURNAL).unwrap_or_default();
    record.actual = format!(
        "{}; journal {:?}",
        launch.summary(),
        text.lines().collect::<Vec<_>>()
    );
    record.cleanup = format!("open handles {}", launch.open_handles());
    record.failure = match &launch.result {
        Err(failure) => wrong(format!("launch failed: {failure}")),
        Ok(_) if text.lines().collect::<Vec<_>>() != journal => wrong("journal differs"),
        Ok(_) if launch.text(RESULT).is_some() => wrong("work ran after the rejection"),
        Ok(_) => (launch.open_handles() != 0)
            .then(|| Failure::new(FailureClass::Leak, record.cleanup.clone())),
    };
    record
}

/// A startup XTRE must refuse in `phase` before the guest journals anything.
fn check_refused(
    case: &str,
    config: ApplicationConfig,
    phase: FailurePhase,
    needle: &str,
) -> Record {
    let mut record = record(
        format!("refused-startup/{case}"),
        format!("refused in {phase:?} mentioning {needle:?}"),
    );
    let launch = launch(config, &SETTINGS[0].text());
    record.actual = launch.summary();
    record.cleanup = format!("open handles {}", launch.open_handles());
    let journal = launch.text(JOURNAL);
    record.failure = match &launch.result {
        Err(failure) if failure.phase == phase && failure.message.contains(needle) => {
            // An expected-status mismatch is found only after the run.
            (phase != FailurePhase::Execution && journal.is_some())
                .then(|| Failure::new(FailureClass::WrongResult, "guest code ran"))
        }
        _ => wrong(record.actual.clone()),
    };
    record
}

/// The whole V4 suite.
pub fn run_v4() -> Vec<Record> {
    let engine_gaps = [
        "engine.dll!EngineLog",
        "xgameruntime.dll!XGameRuntimeInitialize",
        "xgameruntime.dll!XGameRuntimeUninitialize",
    ];
    let unsupported_gaps = [
        "engine.dll!EngineLog",
        "xenora_graphics.dll!XenoraSetGraphicsRootConstantBufferView",
        "xgameruntime.dll!XGameRuntimeInitialize",
        "xgameruntime.dll!XGameRuntimeUninitialize",
    ];
    let mut records = vec![
        static_report("app", APP, &engine_gaps),
        static_report("engine", ENGINE, &[]),
        static_report("app-unsupported", UNSUPPORTED, &unsupported_gaps),
    ];
    for (n, settings) in SETTINGS.into_iter().enumerate() {
        let first = launch(application(), &settings.text());
        let second = launch(application(), &settings.text());
        records.push(check_lifecycle(&format!("lifecycle/{n}"), settings, &first));
        let mut replay = record(format!("replay/{n}"), "identical startup reports");
        let summary = |launch: &Launch| {
            launch
                .result
                .as_ref()
                .map(|report| report.summary_json())
                .ok()
        };
        replay.actual = format!("{:?}", summary(&first));
        replay.cleanup = "two independent sessions".into();
        replay.failure = (summary(&first).is_none() || summary(&first) != summary(&second))
            .then(|| Failure::new(FailureClass::Divergence, "reports differ"));
        records.push(replay);
    }
    let complete = SETTINGS[0].text();
    for (case, input, status, step) in [
        (
            "not-a-number",
            "workers=abc\nrounds=5\nframes=1\n",
            20,
            "app:config-unparsable",
        ),
        (
            "unknown-key",
            "threads=2\nrounds=5\nframes=1\n",
            20,
            "app:config-unparsable",
        ),
        (
            "duplicate-key",
            "workers=1\nworkers=2\nrounds=5\n",
            20,
            "app:config-unparsable",
        ),
        (
            "truncated",
            &complete[..complete.len() - 1],
            20,
            "app:config-unparsable",
        ),
        (
            "missing-key",
            "rounds=5\nframes=1\n",
            21,
            "app:config-incomplete",
        ),
        ("empty", "", 21, "app:config-incomplete"),
        (
            "too-many-workers",
            "workers=99\nrounds=5\nframes=1\n",
            22,
            "app:config-out-of-range",
        ),
        (
            "zero-rounds",
            "workers=1\nrounds=0\nframes=1\n",
            22,
            "app:config-out-of-range",
        ),
    ] {
        records.push(check_rejected_input(case, input, status, step));
    }

    let mut missing_module = application();
    missing_module.modules.clear();
    let mut misaligned = application();
    misaligned.layout.stack_top += 8;
    records.extend([
        // A single image with an import nobody provides is refused while the
        // image loads, with the symbol named.
        check_refused(
            "missing-module",
            missing_module,
            FailurePhase::Package,
            "engine.dll!EngineLog",
        ),
        check_refused(
            "unsupported-import",
            package(UNSUPPORTED, 0),
            FailurePhase::Imports,
            "unresolved",
        ),
        check_refused(
            "misaligned-stack",
            misaligned,
            FailurePhase::Config,
            "align",
        ),
        check_refused(
            "invalid-storage-scope",
            application().with_storage_scope("not/a/name"),
            FailurePhase::Config,
            "storage",
        ),
        check_refused(
            "unexpected-exit-status",
            package(APP, 7),
            FailurePhase::Execution,
            "ProcessExit(7)",
        ),
    ]);
    let mut readfile = check_lifecycle(
        "lifecycle/input-through-readfile",
        SETTINGS[0],
        &launch(package(READFILE, 0), &SETTINGS[0].text()),
    );
    readfile.blocker = Some(Blocker {
        issue: READFILE_ISSUE,
        class: FailureClass::WrongResult,
        // The guest reads nothing and reports an incomplete configuration.
        signature: "observed guest process exited with status 21",
    });
    records.push(readfile);
    let after = launch(application(), &SETTINGS[0].text());
    records.push(check_lifecycle(
        "lifecycle-after-refusals",
        SETTINGS[0],
        &after,
    ));
    records
}
