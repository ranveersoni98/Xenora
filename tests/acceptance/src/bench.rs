// SPDX-License-Identifier: GPL-3.0-or-later

//! V8: repeatable performance measurements of correct runs.
//!
//! Every sample is checked for the right result before it is kept; a wrong
//! result fails the metric and no number is reported for it. Each group runs
//! in its own process, so its peak footprint is its own.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use xenora_loader::cpu::{ExitReason, Interpreter};
use xenora_loader::dbt::DbtEngine;
use xenora_xtre::{ApplicationConfig, GraphicsBackend};

use crate::record::{Environment, escape};
use crate::stats::Stats;
use crate::{concurrency, cpu, cpu_oracle, interactive, lifecycle, modules, process};

const STARTUP: &[u8] = include_bytes!("../../../fixtures/pe/xtre-startup.exe");
const SERVICE_CALLS: &[u8] =
    include_bytes!("../../../fixtures/pe/acceptance-bench/service-calls.exe");
const LOCAL_CALLS: &[u8] = include_bytes!("../../../fixtures/pe/acceptance-bench/local-calls.exe");
const EMPTY_LOOP: &[u8] = include_bytes!("../../../fixtures/pe/acceptance-bench/empty-calls.exe");
/// Iterations of each call-loop image.
const CALLS: f64 = 100_000.0;
const BUDGET: usize = 5_000_000;

pub const GROUPS: [&str; 7] = [
    "cpu",
    "persistent-cache",
    "startup",
    "service",
    "session-reference",
    "session-metal",
    "metal",
];

/// One measured quantity.
pub struct Metric {
    pub name: String,
    pub unit: &'static str,
    pub workload: String,
    pub warmup: usize,
    pub samples: Result<Vec<f64>, String>,
}

impl Metric {
    /// One JSON object. A failed metric carries its error and no statistics.
    pub fn to_json(&self, env: &Environment, power: &str, peak_footprint: u64) -> String {
        let text = |name: &str, value: &str| format!("\"{name}\":\"{}\"", escape(value));
        let mut fields = vec![
            text("milestone", "V8"),
            text("metric", &self.name),
            text("unit", self.unit),
            text("workload", &self.workload),
            format!("\"warmup\":{}", self.warmup),
        ];
        let stats = self
            .samples
            .as_ref()
            .ok()
            .and_then(|samples| Stats::of(samples));
        match stats {
            Some(s) => {
                fields.push(text("status", "measured"));
                fields.push(format!(
                    "\"n\":{},\"median\":{:.3},\"p95\":{:.3},\"p99\":{:.3},\"min\":{:.3},\
                     \"max\":{:.3},\"q1\":{:.3},\"q3\":{:.3},\"mad\":{:.3}",
                    s.n, s.median, s.p95, s.p99, s.min, s.max, s.q1, s.q3, s.mad
                ));
            }
            None => {
                fields.push(text("status", "failed"));
                let error = match &self.samples {
                    Err(error) => error.as_str(),
                    Ok(_) => "no usable samples",
                };
                fields.push(text("error", error));
            }
        }
        fields.extend([
            format!("\"group_peak_footprint_kib\":{}", peak_footprint >> 10),
            text("commit", &env.commit),
            text("dirty", if env.dirty { "true" } else { "false" }),
            text("hardware", &env.hardware),
            text("os_version", &env.os_version),
            text("build", env.build),
            text("power_and_load", power),
        ]);
        format!("{{{}}}", fields.join(","))
    }
}

/// Run `sample` `warmup` times unrecorded, then `count` times.
fn collect(
    warmup: usize,
    count: usize,
    mut sample: impl FnMut() -> Result<f64, String>,
) -> Result<Vec<f64>, String> {
    for _ in 0..warmup {
        sample()?;
    }
    (0..count).map(|_| sample()).collect()
}

fn record_sample<T>(slot: &mut Result<Vec<T>, String>, keep: bool, value: Result<T, String>) {
    if let Ok(samples) = slot {
        match value {
            Ok(v) if keep => samples.push(v),
            Ok(_) => {}
            Err(err) => *slot = Err(err),
        }
    }
}

/// Run `sample` `warmup` times unrecorded, then `count` times, storing a pair of series.
pub(crate) fn collect_pair<A, B>(
    warmup: usize,
    count: usize,
    mut sample: impl FnMut() -> Result<(Result<A, String>, Result<B, String>), String>,
) -> (Result<Vec<A>, String>, Result<Vec<B>, String>) {
    let mut first = Ok(Vec::with_capacity(count));
    let mut second = Ok(Vec::with_capacity(count));
    for i in 0..(warmup + count) {
        let keep = i >= warmup;
        match sample() {
            Ok((a, b)) => {
                record_sample(&mut first, keep, a);
                record_sample(&mut second, keep, b);
            }
            Err(error) => {
                if first.is_ok() {
                    first = Err(error.clone());
                }
                if second.is_ok() {
                    second = Err(error);
                }
                break;
            }
        }
        if first.is_err() && second.is_err() {
            break;
        }
    }
    (first, second)
}

fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

#[derive(Clone, Copy)]
struct Plan {
    warmup: usize,
    count: usize,
}

impl Plan {
    /// `--quick` keeps the shape of a run at a size that only checks it works.
    const fn new(warmup: usize, count: usize, quick: bool) -> Self {
        if quick {
            Self {
                warmup: 1,
                count: 3,
            }
        } else {
            Self { warmup, count }
        }
    }

    fn metric(
        self,
        name: impl Into<String>,
        unit: &'static str,
        workload: impl Into<String>,
        sample: impl FnMut() -> Result<f64, String>,
    ) -> Metric {
        self.with_samples(
            name,
            unit,
            workload,
            collect(self.warmup, self.count, sample),
        )
    }

    fn with_samples(
        self,
        name: impl Into<String>,
        unit: &'static str,
        workload: impl Into<String>,
        samples: Result<Vec<f64>, String>,
    ) -> Metric {
        Metric {
            name: name.into(),
            unit,
            workload: workload.into(),
            warmup: self.warmup,
            samples,
        }
    }
}

/// Run a prepared V1 machine and check its outputs.
fn run_cpu(
    id: u64,
    input: &cpu_oracle::Inputs,
    run: impl FnOnce(&mut cpu::Machine) -> xenora_loader::cpu::ExecutionResult,
) -> Result<(f64, usize), String> {
    let mut machine = cpu::Machine::new(id, input)?;
    let started = Instant::now();
    let result = run(&mut machine);
    let elapsed = micros(started.elapsed());
    let outputs = machine.outputs().map_err(|error| error.to_string())?;
    if result.exit_reason != ExitReason::Halt || outputs != cpu_oracle::expected(id, input) {
        return Err(format!("wrong result: {:?}", result.exit_reason));
    }
    Ok((elapsed, result.instructions_executed))
}

fn cpu_group(quick: bool) -> Vec<Metric> {
    let plan = Plan::new(20, 200, quick);
    let (_, input) = cpu::input_sets()[1];
    let mut metrics = Vec::new();
    for (id, name) in cpu::WORKLOADS.iter().enumerate() {
        let id = id as u64;
        let interpret = |machine: &mut cpu::Machine| {
            Interpreter::new(machine.cpu.clone(), &mut machine.memory, BUDGET).run()
        };
        let size = match run_cpu(id, &input, interpret) {
            Ok((_, instructions)) => format!("{instructions} guest instructions"),
            Err(error) => error,
        };
        let new_dbt = || DbtEngine::new(4 << 20).map_err(|error| error.to_string());
        let translated = |dbt: &mut DbtEngine| {
            run_cpu(id, &input, |machine| {
                dbt.run(&mut machine.cpu.clone(), &mut machine.memory, BUDGET)
            })
        };
        metrics.push(
            plan.metric(format!("cpu/{name}/interpreter"), "us", &size, || {
                run_cpu(id, &input, interpret).map(|(time, _)| time)
            }),
        );
        metrics.push(
            plan.metric(format!("cpu/{name}/dbt-cold"), "us", &size, || {
                translated(&mut new_dbt()?).map(|(time, _)| time)
            }),
        );
        for (case, linking) in [("dbt-warm", true), ("dbt-warm-unlinked", false)] {
            let mut dbt = new_dbt();
            metrics.push(plan.metric(format!("cpu/{name}/{case}"), "us", &size, || {
                let dbt = dbt.as_mut().map_err(|error| error.clone())?;
                dbt.set_block_linking(linking);
                translated(dbt).map(|(time, _)| time)
            }));
        }
        let (cold_translation, cold_dispatch) = collect_pair(plan.warmup, plan.count, || {
            let mut dbt = new_dbt()?;
            dbt.set_profiling(true);
            translated(&mut dbt)?;
            let profile = dbt.profile();
            Ok((
                Ok(profile.translation_ns as f64 / 1e3),
                Ok(profile.dispatch_ns as f64 / 1e3),
            ))
        });
        let cold_workload = format!("{size}; DBT profile counters, profiling on");
        metrics.push(plan.with_samples(
            format!("cpu/{name}/cold-translation-time"),
            "us",
            &cold_workload,
            cold_translation,
        ));
        metrics.push(plan.with_samples(
            format!("cpu/{name}/cold-dispatch-time"),
            "us",
            &cold_workload,
            cold_dispatch,
        ));
    }
    metrics
}

/// Launch one application and return the wall time of preparing and running it.
fn launch_time(config: ApplicationConfig, input: &str) -> Result<f64, String> {
    let expected = config.expected_exit_code;
    let started = Instant::now();
    let launch = lifecycle::launch(config, input);
    let elapsed = micros(started.elapsed());
    match &launch.result {
        Ok(report) if report.exit_status == Some(expected) => Ok(elapsed),
        _ => Err(launch.summary()),
    }
}

fn startup_group(quick: bool) -> Vec<Metric> {
    let plan = Plan::new(5, 50, quick);
    let single = || {
        let mut config = ApplicationConfig::single("xtre-startup.exe", STARTUP.to_vec(), 0);
        config.gaming_runtime = true;
        config
    };
    let settings = lifecycle::SETTINGS[0];
    vec![
        plan.metric(
            "startup/single-image",
            "us",
            "xtre-startup.exe, session and run",
            || launch_time(single(), ""),
        ),
        plan.metric(
            "startup/multi-module",
            "us",
            "V2 package: EXE and three DLLs",
            || launch_time(modules::package(), ""),
        ),
        plan.metric(
            "startup/lifecycle",
            "us",
            "V4 application, 4 workers, 2 frames",
            || launch_time(lifecycle::application(), &settings.text()),
        ),
        plan.metric(
            "startup/concurrency",
            "us",
            "V3 guest at quantum 64",
            || launch_time(concurrency::application(64), ""),
        ),
    ]
}

fn service_group(quick: bool) -> Vec<Metric> {
    let plan = Plan::new(3, 30, quick);
    let image = |bytes: &[u8]| {
        let mut config = ApplicationConfig::single("calls.exe", bytes.to_vec(), 0);
        config.step_budget = 10_000_000;
        config
    };
    let run = |bytes: &[u8]| launch_time(image(bytes), "");

    let mut service = Ok(Vec::with_capacity(plan.count));
    let mut local = Ok(Vec::with_capacity(plan.count));
    let mut empty = Ok(Vec::with_capacity(plan.count));
    let mut diff_service = Ok(Vec::with_capacity(plan.count));
    let mut diff_local = Ok(Vec::with_capacity(plan.count));

    for i in 0..(plan.warmup + plan.count) {
        let keep = i >= plan.warmup;
        let s = run(SERVICE_CALLS);
        let l = run(LOCAL_CALLS);
        let e = run(EMPTY_LOOP);
        let ds = match (&s, &e) {
            (Ok(sv), Ok(ev)) => Ok((sv - ev) * 1e3 / CALLS),
            (Err(err), _) | (_, Err(err)) => Err(err.clone()),
        };
        let dl = match (&l, &e) {
            (Ok(lv), Ok(ev)) => Ok((lv - ev) * 1e3 / CALLS),
            (Err(err), _) | (_, Err(err)) => Err(err.clone()),
        };
        record_sample(&mut service, keep, s);
        record_sample(&mut local, keep, l);
        record_sample(&mut empty, keep, e);
        record_sample(&mut diff_service, keep, ds);
        record_sample(&mut diff_local, keep, dl);
    }

    vec![
        plan.with_samples(
            "service/service-loop",
            "us",
            "100000 GetCurrentProcessId calls, whole run",
            service,
        ),
        plan.with_samples(
            "service/local-call-loop",
            "us",
            "100000 local calls, whole run",
            local,
        ),
        plan.with_samples(
            "service/empty-loop",
            "us",
            "100000 iterations without a call, whole run",
            empty,
        ),
        plan.with_samples(
            "service/added-per-service-call",
            "ns",
            "paired (service loop - empty loop) / 100000",
            diff_service,
        ),
        plan.with_samples(
            "service/added-per-local-call",
            "ns",
            "paired (local-call loop - empty loop) / 100000",
            diff_local,
        ),
    ]
}

fn session_group(backend: GraphicsBackend, quick: bool) -> Vec<Metric> {
    let plan = Plan::new(2, 30, quick);
    let values = interactive::inputs(0x5631_0001, interactive::FRAMES);
    let name = match backend {
        GraphicsBackend::Metal => "metal",
        _ => "reference",
    };
    // Full frame checks once; each sample then compares with the checked run.
    let checked = interactive::session(backend, interactive::plan(&values));
    let verdict = interactive::check_session(backend, "bench", &values, &checked);
    let expected = checked
        .result
        .as_ref()
        .map(|report| report.frames.clone())
        .unwrap_or_default();
    let sample = || -> Result<f64, String> {
        if let Some(failure) = &verdict.failure {
            return Err(failure.detail.clone());
        }
        let started = Instant::now();
        let session = interactive::session(backend, interactive::plan(&values));
        let elapsed = micros(started.elapsed());
        match session.result {
            Ok(report) if report.frames == expected => Ok(elapsed),
            Ok(_) => Err("frames differ from the checked run".into()),
            Err(failure) => Err(failure.to_string()),
        }
    };
    let mut whole = plan.metric(
        format!("session/{name}/64-frames"),
        "us",
        "V6 session including startup and shutdown",
        sample,
    );
    let per_frame = Metric {
        name: format!("session/{name}/per-frame-mean"),
        unit: "us",
        workload: "each session time divided by its 64 frames".into(),
        warmup: whole.warmup,
        samples: whole
            .samples
            .as_mut()
            .map(|samples| samples.iter().map(|s| s / 64.0).collect())
            .map_err(|error| error.clone()),
    };
    vec![whole, per_frame]
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn metal_group(quick: bool) -> Vec<Metric> {
    crate::bench_metal::run(quick)
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
fn metal_group(_: bool) -> Vec<Metric> {
    Vec::new()
}

/// Measure one group in this process.
pub fn run_group(group: &str, quick: bool) -> Option<Vec<Metric>> {
    Some(match group {
        "cpu" => cpu_group(quick),
        "persistent-cache" => crate::bench_cache::run(quick),
        "startup" => startup_group(quick),
        "service" => service_group(quick),
        "session-reference" => session_group(GraphicsBackend::Reference, quick),
        "session-metal" => session_group(GraphicsBackend::Metal, quick),
        "metal" => metal_group(quick),
        _ => return None,
    })
}

/// Power source, thermal state and load, as the host reports them.
pub fn power_and_load() -> String {
    let read = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_else(|| "unknown".into())
    };
    let power = read("/usr/bin/pmset", &["-g", "ps"]);
    let thermal = read("/usr/bin/pmset", &["-g", "therm"]);
    format!(
        "{}; thermal: {}; load average {}",
        power.lines().next().unwrap_or("unknown"),
        if thermal.contains("No thermal warning level has been recorded") {
            "no warning recorded"
        } else {
            "see pmset -g therm"
        },
        read("/usr/sbin/sysctl", &["-n", "vm.loadavg"])
    )
}

/// The JSON lines of one group, produced in this process.
pub fn group_lines(group: &str, quick: bool) -> Option<String> {
    let power = power_and_load();
    let metrics = run_group(group, quick)?;
    let peak = process::usage().map_or(0, |usage| usage.peak_footprint);
    let env = Environment::detect();
    Some(
        metrics
            .iter()
            .map(|metric| metric.to_json(&env, &power, peak) + "\n")
            .collect(),
    )
}

/// Run every group in its own child process of `binary`, with Metal
/// validation left off and a deadline per group.
pub fn run_isolated(
    binary: &std::path::Path,
    quick: bool,
    deadline: Duration,
) -> Result<String, String> {
    let mut lines = String::new();
    for group in GROUPS {
        let mut command = Command::new(binary);
        command
            .env_clear()
            .envs(
                ["PATH", "HOME", "TMPDIR"]
                    .into_iter()
                    .filter_map(|name| Some((name, std::env::var_os(name)?))),
            )
            .args(["v8-group", group])
            .stdout(Stdio::piped());
        if quick {
            command.arg("--quick");
        }
        let mut child = command.spawn().map_err(|error| error.to_string())?;
        let mut stdout = child.stdout.take().ok_or("no child output")?;
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut stdout, &mut text).map(|_| text)
        });
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
                break status;
            }
            if started.elapsed() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("group {group} exceeded {deadline:?}"));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let text = reader
            .join()
            .map_err(|_| "reader panicked")?
            .map_err(|error| error.to_string())?;
        if !status.success() {
            return Err(format!("group {group} exited with {status}"));
        }
        lines.push_str(&text);
    }
    Ok(lines)
}
