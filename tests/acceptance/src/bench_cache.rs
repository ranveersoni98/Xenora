// SPDX-License-Identifier: GPL-3.0-or-later

//! V8 measurements of the persistent translation cache (#1567).
//!
//! The cache stores only blocks with no host helper call and no link exit.
//! None of the V1 workloads produces such a block, so there is nothing to
//! reload and no warm-cache speed to report. What is measured is a new engine
//! with the cache attached: first over an empty directory, then over the same
//! directory again, with the cache's own counters recorded. The guest outputs
//! must match the V1 oracle. [`portable_control`] shows that the harness does
//! see a write and a hit when a block qualifies.

use std::path::{Path, PathBuf};
use std::time::Instant;

use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::dbt_cache::{
    CacheBenchmarkSnapshot, CacheLimits, PersistentTranslationCache, default_identity,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

use crate::bench::Metric;
use crate::{cpu, cpu_oracle};

/// Workloads measured: the call-heavy, branchy and memory-heavy ones.
const WORKLOADS: [u64; 3] = [1, 2, 3];
const BUDGET: usize = 5_000_000;
/// Tracks that workload blocks are never persisted.
pub const PERSISTENCE_ISSUE: &str = "https://github.com/ranveersoni98/Xenora/issues/1779";

/// A directory removed when dropped.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("xenora-v8-cache-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        Self(path)
    }

    fn clear(&self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.clear();
    }
}

fn engine(directory: &Path, image: &[u8]) -> Result<DbtEngine, String> {
    let mut dbt = DbtEngine::new(4 << 20).map_err(|error| error.to_string())?;
    let cache = PersistentTranslationCache::open(directory, CacheLimits::default())
        .map_err(|error| error.to_string())?;
    dbt.attach_persistent_cache(cache, default_identity(image));
    Ok(dbt)
}

fn counters(dbt: &DbtEngine) -> Result<CacheBenchmarkSnapshot, String> {
    dbt.persistent_cache_snapshot()
        .ok_or_else(|| "the cache was detached".into())
}

/// Run V1 workload `id` on a new engine attached to the cache in `directory`,
/// returning the run time in microseconds and the cache counters.
pub fn run_with_cache(id: u64, directory: &Path) -> Result<(f64, CacheBenchmarkSnapshot), String> {
    let (_, input) = cpu::input_sets()[1];
    let mut machine = cpu::Machine::new(id, &input)?;
    let mut dbt = engine(directory, cpu::GUEST)?;
    let started = Instant::now();
    let result = dbt.run(&mut machine.cpu.clone(), &mut machine.memory, BUDGET);
    let elapsed = started.elapsed().as_secs_f64() * 1e6;
    let outputs = machine.outputs().map_err(|error| error.to_string())?;
    if result.exit_reason != ExitReason::Halt || outputs != cpu_oracle::expected(id, &input) {
        return Err(format!(
            "wrong result: {:?} {:?}",
            result.exit_reason,
            dbt.persistent_cache_error()
        ));
    }
    Ok((elapsed, counters(&dbt)?))
}

/// One `mov eax, 1` run under a one-instruction budget, the shape the cache
/// does store. Returns the counters of a first and a second engine.
pub fn portable_control(
    directory: &Path,
) -> Result<(CacheBenchmarkSnapshot, CacheBenchmarkSnapshot), String> {
    const ENTRY: u64 = 0x40_0000;
    let code = [0xb8u8, 1, 0, 0, 0];
    let run = || -> Result<CacheBenchmarkSnapshot, String> {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .map_err(|error| error.to_string())?;
        let mut cpu = CpuState::new(ENTRY, 0);
        let mut dbt = engine(directory, &code)?;
        let result = dbt.run(&mut cpu, &mut memory, 1);
        if result.instructions_executed != 1 || cpu.get(Register::Rax) != 1 {
            return Err(format!("wrong result: {:?}", result.exit_reason));
        }
        counters(&dbt)
    };
    Ok((run()?, run()?))
}

fn metric(
    name: String,
    workload: String,
    quick: bool,
    mut sample: impl FnMut() -> Result<f64, String>,
) -> Metric {
    let (warmup, count) = if quick { (1, 3) } else { (5, 50) };
    let mut run = || -> Result<Vec<f64>, String> {
        for _ in 0..warmup {
            sample()?;
        }
        (0..count).map(|_| sample()).collect()
    };
    Metric {
        name,
        unit: "us",
        workload,
        warmup,
        samples: run(),
    }
}

fn describe(counters: &Result<(f64, CacheBenchmarkSnapshot), String>) -> String {
    match counters {
        Ok((_, c)) => format!("writes {}, hits {}, reads {}", c.writes, c.hits, c.reads),
        Err(error) => error.clone(),
    }
}

/// The persistent-cache group.
pub fn run(quick: bool) -> Vec<Metric> {
    let mut metrics = Vec::new();
    for id in WORKLOADS {
        let name = cpu::WORKLOADS[id as usize];
        let empty = Scratch::new(&format!("empty-{name}"));
        let first = run_with_cache(id, &empty.0);
        metrics.push(metric(
            format!("cache/{name}/first-engine"),
            format!("empty directory; {}", describe(&first)),
            quick,
            || {
                empty.clear();
                run_with_cache(id, &empty.0).map(|(time, _)| time)
            },
        ));
        let used = Scratch::new(&format!("used-{name}"));
        let _ = run_with_cache(id, &used.0);
        let second = run_with_cache(id, &used.0);
        metrics.push(metric(
            format!("cache/{name}/second-engine"),
            format!("directory a first engine used; {}", describe(&second)),
            quick,
            || run_with_cache(id, &used.0).map(|(time, _)| time),
        ));
    }
    metrics
}
