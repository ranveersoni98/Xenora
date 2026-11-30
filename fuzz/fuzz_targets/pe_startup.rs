// SPDX-License-Identifier: GPL-3.0-or-later
#![no_main]

//! Starts arbitrary bytes as a PE executable the way `xenora run` starts a
//! user-supplied file: map, rebase, bind imports against the standard
//! services, register exception tables, run TLS callbacks and then the entry
//! point under the cooperative scheduler, with a small instruction budget.
//!
//! `pe_parse` stops after section mapping. This target covers what follows.
//! Any `Err` or guest exit is an acceptable outcome; only a host panic,
//! abort, hang or runaway allocation is a finding.
//!
//! Seed the corpus with `fixtures/pe/*.exe` (`scripts/fuzz.sh` does).

use libfuzzer_sys::fuzz_target;
use std::sync::Arc;
use xenora_loader::scheduler::DEFAULT_QUANTUM;
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled_with_budget};
use xenora_loader::{ImportRegistry, MockClock, ServicesState, register_standard_services};

// The addresses `xenora run` uses (`crates/cli/src/runner.rs`).
const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_5000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};
// Enough to enter the entry point after TLS callbacks; guest instruction
// semantics are `cpu_engines`' job.
const ENTRY_BUDGET: usize = 2_000;
// Below the 256 MiB default so `-rss_limit_mb=2048` flags real leaks rather
// than one large but permitted image.
const MAPPED_IMAGE_BUDGET: u64 = 64 * 1024 * 1024;

fuzz_target!(|data: &[u8]| {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let _ = run_synthetic_startup_scheduled_with_budget(
        data,
        LAYOUT,
        imports,
        state,
        ENTRY_BUDGET,
        DEFAULT_QUANTUM,
        MAPPED_IMAGE_BUDGET,
        |_| {},
    );
});
