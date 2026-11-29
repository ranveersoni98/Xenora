// SPDX-License-Identifier: GPL-3.0-or-later

//! V7: repeat the milestone workloads in one process.
//!
//! Each iteration runs a milestone's own checks, which include their failure
//! cases, and must reproduce the first iteration's results exactly. Between
//! iterations the host process is measured. A steady climb after warm-up is a
//! leak; a one-off rise that then stays level is allocator or driver caching.

use xenora_xtre::GraphicsBackend;

use crate::process::{self, Usage};
use crate::record::{Failure, FailureClass, Record, Status, digest};
use crate::{concurrency, cpu, interactive, lifecycle, modules, scene};

/// Growth per iteration, over the later half of a soak, that counts as a leak
/// once the total growth is also above [`TOTAL_LIMIT`].
pub const SLOPE_LIMIT: f64 = 256.0 * 1024.0;
/// Total growth below this is attributed to caching.
pub const TOTAL_LIMIT: u64 = 16 << 20;
/// Extra host threads a Metal workload may end with. Over 200 iterations the
/// process was observed to gain one thread once, at a varying point, and then
/// stay level, which the driver or dispatch pool can do. Headless workloads
/// get none.
pub const METAL_THREAD_SLACK: u64 = 2;

const LIMITATIONS: &str = "Footprint is measured for the whole host process, so a growth cannot \
     be attributed to one allocation, and a leak smaller than the limits passes. The host cannot \
     count guest allocations or live graphics objects.";

/// One repeatable workload.
pub struct Workload {
    pub name: &'static str,
    pub gpu: &'static str,
    run: fn() -> Vec<Record>,
}

pub const HEADLESS: [Workload; 6] = [
    Workload {
        name: "cpu",
        gpu: "none",
        run: cpu::run_v1,
    },
    Workload {
        name: "modules",
        gpu: "none",
        run: modules::run_v2,
    },
    Workload {
        name: "concurrency",
        gpu: "none",
        run: concurrency::run_v3,
    },
    Workload {
        name: "lifecycle",
        gpu: "reference",
        run: lifecycle::run_v4,
    },
    Workload {
        name: "scene",
        gpu: "reference",
        run: || scene::run_config(scene::Config::Reference),
    },
    Workload {
        name: "interactive",
        gpu: "reference",
        run: || interactive::run_backend(GraphicsBackend::Reference),
    },
];

pub const METAL: [Workload; 3] = [
    Workload {
        name: "metal-scene",
        gpu: "metal",
        run: || scene::run_config(scene::Config::MetalTextured),
    },
    Workload {
        name: "metal-interactive",
        gpu: "metal",
        run: || interactive::run_backend(GraphicsBackend::Metal),
    },
    Workload {
        name: "metal-backend",
        gpu: "metal",
        run: backend_cases,
    },
];

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn backend_cases() -> Vec<Record> {
    crate::backend::run_backend()
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
fn backend_cases() -> Vec<Record> {
    Vec::new()
}

/// Bytes Metal currently has allocated for this process.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn metal_allocated() -> Option<u64> {
    use objc2_metal::MTLDevice as _;
    let gpu = xenora_metal::NativeCompute::new().ok()?;
    Some(gpu.device().currentAllocatedSize() as u64)
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
fn metal_allocated() -> Option<u64> {
    None
}

/// Host threads a workload may gain after warm-up.
pub fn thread_slack(gpu: &str) -> u64 {
    if gpu == "metal" {
        METAL_THREAD_SLACK
    } else {
        0
    }
}

/// Least-squares growth per sample.
pub fn slope(samples: &[u64]) -> f64 {
    let n = samples.len() as f64;
    if samples.len() < 2 {
        return 0.0;
    }
    let mean_x = (n - 1.0) / 2.0;
    let mean_y = samples.iter().sum::<u64>() as f64 / n;
    let (top, bottom) = samples
        .iter()
        .enumerate()
        .fold((0.0, 0.0), |(top, bottom), (x, &y)| {
            let dx = x as f64 - mean_x;
            (top + dx * (y as f64 - mean_y), bottom + dx * dx)
        });
    top / bottom
}

/// Whether measurements taken after warm-up show a leak.
pub fn leaking(samples: &[u64]) -> Option<String> {
    let (&first, &last) = (samples.first()?, samples.last()?);
    let growth = last.saturating_sub(first);
    let later = slope(&samples[samples.len() / 2..]);
    (growth > TOTAL_LIMIT && later > SLOPE_LIMIT).then(|| {
        format!(
            "grew {} KiB, still {:.0} KiB per iteration in the later half",
            growth >> 10,
            later / 1024.0
        )
    })
}

fn fingerprint(records: &[Record]) -> String {
    let text: String = records
        .iter()
        .map(|record| {
            format!(
                "{}|{}|{}|{}\n",
                record.case,
                record.engine,
                record.status().code(),
                record.actual
            )
        })
        .collect();
    digest(text.as_bytes())
}

fn record(name: &str, gpu: &'static str, iterations: usize) -> Record {
    Record {
        milestone: "V7",
        fixture: "the V1 to V6 workloads".into(),
        case: format!("soak/{name}"),
        engine: "dbt".into(),
        runtime: format!("{iterations} iterations in one process"),
        gpu_backend: gpu,
        expected: "identical passing results, bounded footprint, threads and descriptors".into(),
        actual: String::new(),
        cleanup: String::new(),
        limitations: LIMITATIONS,
        failure: None,
        blocker: None,
    }
}

/// Run `iterate` repeatedly and judge results and resource use.
pub fn soak(
    name: &str,
    gpu: &'static str,
    iterations: usize,
    mut iterate: impl FnMut() -> Vec<Record>,
) -> Record {
    let mut result = record(name, gpu, iterations);
    let warmup = (iterations / 4).max(2);
    if iterations < warmup + 4 {
        result.failure = Some(Failure::new(
            FailureClass::Setup,
            format!("{iterations} iterations are too few to separate warm-up from growth"),
        ));
        return result;
    }
    let mut first = None;
    let mut samples: Vec<Usage> = Vec::new();
    let mut metal: Vec<u64> = Vec::new();
    let mut cases = 0;
    for n in 0..iterations {
        let records = iterate();
        cases = records.len();
        let failed = records
            .iter()
            .find(|r| matches!(r.status(), Status::Fail | Status::Resolved));
        if records.is_empty() || failed.is_some() {
            result.failure = Some(Failure::new(
                FailureClass::WrongResult,
                match failed {
                    Some(r) => format!("iteration {n}: {} {:?}", r.case, r.failure),
                    None => format!("iteration {n} produced no records"),
                },
            ));
            return result;
        }
        let print = fingerprint(&records);
        match &first {
            None => first = Some(print),
            Some(expected) if *expected != print => {
                result.failure = Some(Failure::new(
                    FailureClass::Divergence,
                    format!("iteration {n} differs from iteration 0"),
                ));
                return result;
            }
            Some(_) => {}
        }
        drop(records);
        if n >= warmup {
            match process::usage() {
                Ok(usage) => samples.push(usage),
                Err(error) => {
                    result.failure = Some(Failure::new(FailureClass::Setup, error));
                    return result;
                }
            }
            if gpu == "metal" {
                metal.extend(metal_allocated());
            }
        }
    }
    let footprint: Vec<u64> = samples.iter().map(|s| s.footprint).collect();
    let (start, end) = (samples[0], samples[samples.len() - 1]);
    result.actual = format!(
        "{cases} cases per iteration, fingerprint {}",
        first.unwrap_or_default()
    );
    result.cleanup = format!(
        "footprint {} to {} KiB (peak {} KiB, slope {:.1} KiB/iteration), threads {} to {}, \
         descriptors {} to {}{}",
        start.footprint >> 10,
        end.footprint >> 10,
        end.peak_footprint >> 10,
        slope(&footprint) / 1024.0,
        start.threads,
        end.threads,
        start.descriptors,
        end.descriptors,
        match (metal.first(), metal.last()) {
            (Some(a), Some(b)) => format!(", Metal allocated {} to {} KiB", a >> 10, b >> 10),
            _ => String::new(),
        }
    );
    let leak = |detail: String| Some(Failure::new(FailureClass::Leak, detail));
    result.failure = if let Some(detail) = leaking(&footprint) {
        leak(format!("footprint {detail}"))
    } else if let Some(detail) = leaking(&metal) {
        leak(format!("Metal allocation {detail}"))
    } else if end.threads > start.threads + thread_slack(gpu) {
        leak(format!(
            "{} host threads, was {}",
            end.threads, start.threads
        ))
    } else if end.descriptors > start.descriptors {
        leak(format!(
            "{} descriptors, was {}",
            end.descriptors, start.descriptors
        ))
    } else {
        None
    };
    result
}

/// Soak each of `workloads` for `iterations`.
pub fn run_v7(workloads: &[Workload], iterations: usize) -> Vec<Record> {
    workloads
        .iter()
        .map(|w| soak(w.name, w.gpu, iterations, w.run))
        .collect()
}
