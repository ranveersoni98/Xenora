// SPDX-License-Identifier: GPL-3.0-or-later

//! Original PE32+ witness for the guest DirectStorage COM subset.
//!
//! The same authored image runs on the ARM64 dynamic binary translator and on
//! the x86-64 interpreter. It creates memory- and file-backed queues, decodes
//! uncompressed and compressed payloads into guest memory, completes status
//! entries, signals real guest events, exercises cancellation, error records,
//! a full queue and a released-object tombstone, and confirms that an absolute
//! path cannot leave the synthetic guest drive.

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup_interpreted_scheduled, run_synthetic_startup_scheduled,
};

const GUEST: &[u8] = include_bytes!("../../../fixtures/pe/dstorage-com.exe");
const KERNEL32: &str = "kernel32.dll";
const DSTORAGE: &str = "dstorage.dll";
const CORE: &str = "dstoragecore.dll";
const INSTRUCTION_LIMIT: usize = 2_000_000;

fn layout() -> StartupLayout {
    StartupLayout {
        image_base: 0x1_4000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    }
}

fn new_state() -> (Arc<ServicesState>, ImportRegistry) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    (state, registry)
}

#[test]
fn dstorage_com_witness_runs_on_the_arm64_dbt() {
    let probe = probe_pe_bytes(GUEST, &ProbeConfig::default()).expect("inspect the original PE");
    assert_eq!(probe.import_error, None);
    for (module, symbol, expected) in [
        (DSTORAGE, "DStorageGetFactory", ServiceStatus::Partial),
        (DSTORAGE, "DStorageSetConfiguration", ServiceStatus::Partial),
        (CORE, "DStorageGetFactory", ServiceStatus::Partial),
        ("xcrdapi.dll", "DStorageGetFactory", ServiceStatus::Stub),
    ] {
        let name = xenora_loader::import_table::ImportName::Name(symbol.to_owned());
        let import = probe
            .imports
            .iter()
            .find(|import| import.dll.eq_ignore_ascii_case(module) && import.import_name == name);
        if let Some(import) = import {
            assert_eq!(import.service_status, Some(expected), "{module}!{symbol}");
        }
    }

    let (state, registry) = new_state();
    let result = run_synthetic_startup_scheduled(
        GUEST,
        layout(),
        registry,
        Arc::clone(&state),
        INSTRUCTION_LIMIT,
        64,
        |_| {},
    )
    .expect("start the original DirectStorage COM witness");
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));
    assert_eq!(state.open_handle_count(), 0);
    assert!(result.dbt_metrics.dbt_dispatches > 0);
}

#[test]
fn dstorage_com_witness_runs_on_the_interpreter() {
    let (state, registry) = new_state();
    let result = run_synthetic_startup_interpreted_scheduled(
        GUEST,
        layout(),
        registry,
        Arc::clone(&state),
        INSTRUCTION_LIMIT,
        64,
        |_| {},
    )
    .expect("interpret the original DirectStorage COM witness");
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));
    assert_eq!(state.open_handle_count(), 0);
}

#[test]
fn dstorage_core_aliases_the_public_exports() {
    let (_state, registry) = new_state();
    for symbol in ["DStorageGetFactory", "DStorageSetConfiguration"] {
        let canonical = registry
            .binding(DSTORAGE, symbol)
            .unwrap_or_else(|| panic!("missing {DSTORAGE}!{symbol}"));
        let alias = registry
            .binding(CORE, symbol)
            .unwrap_or_else(|| panic!("missing {CORE}!{symbol}"));
        assert!(std::ptr::eq(canonical, alias), "{CORE}!{symbol}");
        assert_eq!(canonical.status, ServiceStatus::Partial);
    }
    let console = registry
        .binding("xcrdapi.dll", "DStorageGetFactory")
        .expect("bounded console stub");
    assert_eq!(console.status, ServiceStatus::Stub);
    assert_ne!(KERNEL32, DSTORAGE);
}
