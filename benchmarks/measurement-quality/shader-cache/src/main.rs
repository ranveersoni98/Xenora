// SPDX-License-Identifier: GPL-3.0-or-later
//
// Concurrent behaviour of the shader `TranslationCache`
// (crates/shader/src/lib.rs). The cache takes its mutex only to look up and to
// insert; `compile()` runs after the lookup guard is dropped, and there is no
// in-flight registry, so K threads that miss the same key all translate it and
// the last insert wins. This program:
//   * same     - K threads compile one key through a barrier; asserts every
//                result is byte-identical, and reports process CPU time
//   * distinct - K threads compile K different keys; the control
//   * single   - one compile, for the per-translation cost
// Run each mode in a fresh process (the cache is process-global), several
// times, and compare the CPU-time distributions. Without single-flight
// same ~= distinct ~= K * single; with it same ~= single.
use std::sync::{Arc, Barrier};
use std::time::Instant;

use xenora_shader::{Architecture, CompileOptions, CompiledShader, compile_with};

const FIXTURE: &[u8] = include_bytes!("../../../../fixtures/rdna2/add.bin");

fn options(index: usize) -> CompileOptions {
    CompileOptions {
        fold_constants: index & 1 != 0,
        eliminate_common_subexpressions: index & 2 != 0,
    }
}

fn cpu_ns() -> u128 {
    // SAFETY: getrusage fills a caller-owned struct; RUSAGE_SELF is valid.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    assert_eq!(rc, 0, "getrusage failed");
    let secs = usage.ru_utime.tv_sec as u128 + usage.ru_stime.tv_sec as u128;
    let micros = usage.ru_utime.tv_usec as u128 + usage.ru_stime.tv_usec as u128;
    secs * 1_000_000_000 + micros * 1_000
}

fn same(shader: Arc<CompiledShader>, index: usize) -> usize {
    shader.msl.len() + shader.ir.len() + shader.disassembly.len() + index
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "single".into());
    let key_count: usize = match mode.as_str() {
        "same" | "distinct" => 4,
        "single" => 1,
        other => panic!("unknown mode {other}"),
    };

    let barrier = Arc::new(Barrier::new(key_count));
    let before = cpu_ns();
    let wall = Instant::now();
    let handles: Vec<_> = (0..key_count)
        .map(|index| {
            let barrier = Arc::clone(&barrier);
            // In "same" every thread uses the same options; in "distinct"
            // each thread gets a different key.
            let options = options(if mode == "distinct" { index } else { 0 });
            std::thread::spawn(move || {
                barrier.wait();
                let compiled = compile_with(Architecture::Gfx1030, FIXTURE, options)
                    .expect("fixture compiles");
                (index, compiled)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let cpu = cpu_ns() - before;
    let wall = wall.elapsed();

    if mode == "same" {
        let first = &results[0].1;
        for (index, other) in &results[1..] {
            assert_eq!(
                first.msl.as_ref(),
                other.msl.as_ref(),
                "MSL differs for thread {index}"
            );
            assert_eq!(first.ir.as_ref(), other.ir.as_ref(), "IR differs");
            assert_eq!(
                first.disassembly.as_ref(),
                other.disassembly.as_ref(),
                "disassembly differs"
            );
        }
    }
    let sink: usize = results.iter().map(|(i, s)| same(Arc::new(s.clone()), *i)).sum();

    println!(
        "mode={mode} threads={key_count} cpu_ns={cpu} wall_ns={} sink={sink}",
        wall.as_nanos()
    );
}
