// SPDX-License-Identifier: GPL-3.0-or-later
#![no_main]

//! Starts arbitrary bytes as an executable plus DLLs the way `xenora run`
//! starts a file with companion modules: module graph, export and forwarder
//! resolution, layout, relocation, binding, TLS, `DllMain` and a short entry
//! run under the cooperative scheduler.
//!
//! The input is PE files laid end to end. A new module starts at every
//! 512-byte boundary that begins with `MZ`, so `cat app.exe a.dll b.dll` is a
//! valid seed. Module 0 is the executable. Every other module is named by the
//! first NUL-terminated `*.dll` string in its bytes, which is the export
//! directory name in the fixtures, or `module<i>.dll` if there is none. The
//! harness reads that string directly so naming does not depend on the
//! loader code under test.
//!
//! Any `Err` or guest exit is an acceptable outcome; only a host panic,
//! abort, hang or runaway allocation is a finding.

use libfuzzer_sys::fuzz_target;
use std::sync::Arc;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::scheduler::DEFAULT_QUANTUM;
use xenora_loader::{
    ImportRegistry, MockClock, PackageStartupLayout, ServicesState, register_standard_services,
    run_package_startup,
};

const SPLIT: usize = 512;
const MAX_MODULES: usize = 8;
const MAX_NAME: usize = 64;
// The addresses `xenora run` uses (`crates/cli/src/runner.rs`), with the
// same arena limit as `pe_startup`.
const IMAGE_BASE: u64 = 0x1_5000_0000;
const ARENA_SIZE: u64 = 64 * 1024 * 1024;
const ENTRY_BUDGET: usize = 2_000;

fn split_modules(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<usize> = (SPLIT..data.len())
        .step_by(SPLIT)
        .filter(|&offset| data[offset..].starts_with(b"MZ"))
        .take(MAX_MODULES - 1)
        .collect();
    starts.insert(0, 0);
    starts.push(data.len());
    starts.windows(2).map(|w| &data[w[0]..w[1]]).collect()
}

fn dll_name(bytes: &[u8], index: usize) -> String {
    bytes
        .split(|&b| b == 0)
        .filter_map(|s| std::str::from_utf8(s).ok())
        .find(|s| {
            s.len() > 4
                && s.len() <= MAX_NAME
                && s.to_ascii_lowercase().ends_with(".dll")
                && s.bytes().all(|b| b.is_ascii_graphic())
        })
        .map_or_else(|| format!("module{index}.dll"), str::to_owned)
}

fuzz_target!(|data: &[u8]| {
    let modules = split_modules(data);
    let names: Vec<String> = modules
        .iter()
        .enumerate()
        .map(|(i, bytes)| {
            if i == 0 {
                "main.exe".to_owned()
            } else {
                dll_name(bytes, i)
            }
        })
        .collect();
    let package: Vec<PackageModule<'_>> = modules
        .iter()
        .zip(&names)
        .map(|(bytes, name)| PackageModule {
            file_name: name,
            bytes,
        })
        .collect();

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let _ = run_package_startup(
        &package,
        PackageStartupLayout {
            arena: ModuleLayoutArena {
                base: IMAGE_BASE,
                size: ARENA_SIZE,
            },
            stack_top: 0x2_0001_0000,
            thread_tls_base: 0x3_0000_0000,
        },
        0,
        imports,
        ENTRY_BUDGET,
        Some((state, DEFAULT_QUANTUM)),
    );
});
