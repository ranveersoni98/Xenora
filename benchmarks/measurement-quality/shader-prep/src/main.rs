// SPDX-License-Identifier: GPL-3.0-or-later

//! Measurement-quality probe for shader preparation.
//!
//! Compiles every `.bin` fixture in `fixtures/rdna2` and
//! `fixtures/rdna2-preparation` through the public `xenora_shader::compile_with`
//! API. The first pass is cold (the process-global translation cache misses);
//! the second pass over the same bytes is warm (cache hits). Both passes use
//! the default compile options, run on the CPU only, and never touch a GPU.
//!
//! The point of comparison is a reference runtime's "Preparing shaders: N/N"
//! wall: how long does preparing the authored corpus take, per shader, and how
//! much of that is repeated work the cache can remove. Allocations are counted
//! with a counting global allocator so the cost is visible independently of
//! wall-clock noise.
//!
//! Usage:
//!   cargo run --release             human-readable table
//!   cargo run --release -- --json   machine-readable regression record
//!   cargo run --release -- --dir DIR
//!       compile every `.rdna` file in DIR (a guest shader capture) instead of
//!       the checked-in fixtures

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use xenora_shader::{Architecture, CompileOptions, compile_with};

// ---------------------------------------------------------------------------
// Allocation counting

struct CountingAllocator;

thread_local! {
    /// Allocations made by this thread. Const initialization allocates
    /// nothing, so recording here cannot recurse.
    static THREAD_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn record() {
    let _ = THREAD_ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
}

// SAFETY: every method forwards its arguments unchanged to the system
// allocator, which is a valid `GlobalAlloc`, and adds only a counter update
// that touches no allocation state.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn reset_allocations() {
    THREAD_ALLOCATIONS.with(|count| count.set(0));
}

fn allocations() -> usize {
    THREAD_ALLOCATIONS.with(Cell::get)
}

// ---------------------------------------------------------------------------
// Corpus

/// A fixture that compiled at least once, with the cost of each pass.
struct Sample {
    name: String,
    cold_ns: u128,
    warm_ns: u128,
    cold_allocations: usize,
    warm_allocations: usize,
}

struct Failure {
    name: String,
    reason: String,
}

fn repository_root() -> PathBuf {
    // This crate lives at benchmarks/measurement-quality/shader-prep.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("crate is three levels below the repository root")
        .to_path_buf()
}

fn fixture_paths(capture_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    match capture_dir {
        Some(directory) => {
            let entries = fs::read_dir(directory)
                .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()));
            for entry in entries {
                let path = entry.expect("directory entry").path();
                if path.extension().is_some_and(|extension| extension == "rdna") {
                    paths.push(path);
                }
            }
        }
        None => {
            let root = repository_root();
            for directory in ["fixtures/rdna2", "fixtures/rdna2-preparation"] {
                let entries = fs::read_dir(root.join(directory))
                    .unwrap_or_else(|error| panic!("read {directory}: {error}"));
                for entry in entries {
                    let path = entry.expect("directory entry").path();
                    if path.extension().is_some_and(|extension| extension == "bin") {
                        paths.push(path);
                    }
                }
            }
        }
    }
    // Directory iteration order is not specified; sort for a deterministic
    // report and reproducible regression diffs.
    paths.sort();
    paths
}

fn fixture_name(path: &Path) -> String {
    let parent = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or("fixtures");
    let file = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");
    format!("{parent}/{file}")
}

// ---------------------------------------------------------------------------
// Statistics

struct Summary {
    count: usize,
    total_ns: u128,
    p50_ns: u128,
    p95_ns: u128,
    max_ns: u128,
    allocations: usize,
}

/// Nearest-rank percentile over an ascending slice. Deterministic and
/// independent of interpolation choices.
fn percentile(sorted: &[u128], fraction: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (fraction * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn summarize(values: &[u128], allocations: &[usize]) -> Summary {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let total_ns: u128 = values.iter().sum();
    Summary {
        count: values.len(),
        total_ns,
        p50_ns: percentile(&sorted, 0.50),
        p95_ns: percentile(&sorted, 0.95),
        max_ns: sorted.last().copied().unwrap_or(0),
        allocations: allocations.iter().sum(),
    }
}

fn ms(ns: u128) -> f64 {
    ns as f64 / 1_000_000.0
}

// ---------------------------------------------------------------------------
// Report

fn print_table(label: &str, summary: &Summary) {
    println!(
        "{label:<6} {:>5} {:>10} {:>10} {:>9} {:>9} {:>9} {:>10} {:>9}",
        "N",
        "total ms",
        "ms/shader",
        "p50 ms",
        "p95 ms",
        "max ms",
        "allocs",
        "alloc/sh",
    );
    println!(
        "{label:<6} {:>5} {:>10.3} {:>10.4} {:>9.3} {:>9.3} {:>9.3} {:>10} {:>9.1}",
        summary.count,
        ms(summary.total_ns),
        ms(summary.total_ns) / summary.count.max(1) as f64,
        ms(summary.p50_ns),
        ms(summary.p95_ns),
        ms(summary.max_ns),
        summary.allocations,
        summary.allocations as f64 / summary.count.max(1) as f64,
    );
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control.is_control() => {
                out.push_str(&format!("\\u{:04x}", control as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn json_summary(summary: &Summary) -> String {
    format!(
        "{{\"count\":{},\"total_ms\":{:.6},\"ms_per_shader\":{:.6},\"p50_ms\":{:.6},\"p95_ms\":{:.6},\"max_ms\":{:.6},\"allocations\":{},\"allocations_per_shader\":{:.3}}}",
        summary.count,
        ms(summary.total_ns),
        ms(summary.total_ns) / summary.count.max(1) as f64,
        ms(summary.p50_ns),
        ms(summary.p95_ns),
        ms(summary.max_ns),
        summary.allocations,
        summary.allocations as f64 / summary.count.max(1) as f64,
    )
}

fn main() {
    let mut json = false;
    let mut capture_dir: Option<PathBuf> = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--json" => json = true,
            "--dir" => {
                let directory = arguments.next().expect("--dir needs a directory");
                capture_dir = Some(PathBuf::from(directory));
            }
            other => panic!("unknown argument {other:?} (expected --json or --dir DIR)"),
        }
    }

    let paths = fixture_paths(capture_dir.as_deref());
    let mut samples: Vec<Sample> = Vec::new();
    let mut failures: Vec<Failure> = Vec::new();
    // Keep the cold results alive so the warm pass measures the cache hit plus
    // a clone, as a real pipeline creation would, not a recompile.
    let mut cold_shaders = Vec::new();

    for path in &paths {
        let name = fixture_name(path);
        let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));

        reset_allocations();
        let start = Instant::now();
        let cold = compile_with(Architecture::Gfx1030, &bytes, CompileOptions::default());
        let cold_ns = start.elapsed().as_nanos();
        let cold_allocations = allocations();

        match cold {
            Ok(shader) => {
                cold_shaders.push(shader);
                samples.push(Sample {
                    name,
                    cold_ns,
                    warm_ns: 0,
                    cold_allocations,
                    warm_allocations: 0,
                });
            }
            Err(error) => failures.push(Failure {
                name,
                reason: format!("{error:?}"),
            }),
        }
    }

    // Warm pass: every successful fixture is already in the process-global
    // translation cache, and the cache is bounded far above this corpus size.
    for (sample, path) in samples.iter_mut().zip(
        paths
            .iter()
            .filter(|path| !failures.iter().any(|failure| failure.name == fixture_name(path))),
    ) {
        let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
        reset_allocations();
        let start = Instant::now();
        let warm = compile_with(Architecture::Gfx1030, &bytes, CompileOptions::default());
        sample.warm_ns = start.elapsed().as_nanos();
        sample.warm_allocations = allocations();
        std::hint::black_box(warm.expect("a cold-successful fixture stays valid"));
    }

    let cold_values: Vec<u128> = samples.iter().map(|sample| sample.cold_ns).collect();
    let warm_values: Vec<u128> = samples.iter().map(|sample| sample.warm_ns).collect();
    let cold_allocations: Vec<usize> =
        samples.iter().map(|sample| sample.cold_allocations).collect();
    let warm_allocations: Vec<usize> =
        samples.iter().map(|sample| sample.warm_allocations).collect();
    let cold = summarize(&cold_values, &cold_allocations);
    let warm = summarize(&warm_values, &warm_allocations);

    if json {
        let entries: Vec<String> = samples
            .iter()
            .map(|sample| {
                format!(
                    "{{\"fixture\":{},\"cold_ms\":{:.6},\"warm_ms\":{:.6},\"cold_allocations\":{},\"warm_allocations\":{}}}",
                    json_string(&sample.name),
                    ms(sample.cold_ns),
                    ms(sample.warm_ns),
                    sample.cold_allocations,
                    sample.warm_allocations,
                )
            })
            .collect();
        let failed: Vec<String> = failures
            .iter()
            .map(|failure| {
                format!(
                    "{{\"fixture\":{},\"reason\":{}}}",
                    json_string(&failure.name),
                    json_string(&failure.reason),
                )
            })
            .collect();
        println!(
            "{{\"corpus\":{{\"fixtures\":{},\"compiled\":{},\"failed\":{}}},\"cold\":{},\"warm\":{},\"shaders\":[{}],\"failures\":[{}]}}",
            paths.len(),
            samples.len(),
            failures.len(),
            json_summary(&cold),
            json_summary(&warm),
            entries.join(","),
            failed.join(","),
        );
        return;
    }

    println!(
        "shader-prep: {} fixtures, {} compiled, {} rejected (gfx1030, default options, CPU only)",
        paths.len(),
        samples.len(),
        failures.len(),
    );
    println!();
    print_table("cold", &cold);
    print_table("warm", &warm);
    println!();
    println!(
        "cold is a cache miss (decode, lift, emit, cache insert); warm is a cache hit plus clone."
    );
    if !failures.is_empty() {
        println!();
        println!("rejected fixtures (not included in the table):");
        let mut shown = 0;
        for failure in &failures {
            if shown == 10 {
                println!("  ... {} more", failures.len() - shown);
                break;
            }
            println!("  {}: {}", failure.name, failure.reason);
            shown += 1;
        }
    }
}
