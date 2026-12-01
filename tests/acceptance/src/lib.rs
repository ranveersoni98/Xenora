// SPDX-License-Identifier: GPL-3.0-or-later

//! Vertical acceptance for Xenora's integrated execution.
//!
//! Each milestone module runs original guest programs through production
//! crates and returns [`record::Record`]s. The integration tests assert that
//! every record passed; the `xenora-acceptance` binary writes the same records
//! as JSON lines. Both use one set of workloads, so the evidence and the gate
//! cannot drift apart.
//!
//! Expected values come from host-side oracles that never call the loader's
//! decoder or instruction semantics. Agreement between the two execution
//! engines is checked as well, and is never accepted on its own.

pub mod app;
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub mod backend;
pub mod bench;
pub mod bench_cache;
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub mod bench_metal;
pub mod concurrency;
pub mod cpu;
mod cpu_faults;
pub mod cpu_oracle;
mod cpu_oracle_vector;
pub mod interactive;
mod interactive_host;
pub mod lifecycle;
pub mod modules;
pub mod process;
pub mod raster;
pub mod record;
pub mod reliability;
pub mod scene;
pub mod seam;
pub mod stats;
