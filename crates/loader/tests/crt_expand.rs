// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guest checking the bounded Universal CRT `_expand` service.
use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{PackageStartupLayout, run_package_startup};

const CONSUMER: &[u8] = include_bytes!("../../../fixtures/pe/crt-expand/crt-expand.exe");
const CONSUMER_NULL: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-expand/crt-expand-fault-null.exe");
const PROVIDER: &[u8] = include_bytes!("../../../fixtures/pe/crt-expand/xenora_expand.dll");

fn layout() -> PackageStartupLayout {
    PackageStartupLayout {
        arena: ModuleLayoutArena {
            base: 0x1_0000_0000,
            size: 0x1000_0000,
        },
        stack_top: 0x2_0001_0000,
        thread_tls_base: 0x3_0000_0000,
    }
}

fn registry() -> ImportRegistry {
    let mut registry = ImportRegistry::new();
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    registry
}

fn run_guest(consumer: &[u8]) -> ExitReason {
    let package = [
        PackageModule {
            file_name: "crt-expand.exe",
            bytes: consumer,
        },
        PackageModule {
            file_name: "xenora_expand.dll",
            bytes: PROVIDER,
        },
    ];
    run_package_startup(&package, layout(), 0, registry(), 2_000_000, None)
        .expect("the expand package starts")
        .execution
        .exit_reason
}

#[test]
fn expand_grows_in_place_preserves_and_dispatches_invalid_parameters() {
    assert_eq!(run_guest(CONSUMER), ExitReason::ProcessExit(0));
}

#[test]
fn expand_null_block_without_a_handler_terminates_the_process() {
    // STATUS_INVALID_CRUNTIME_PARAMETER, the documented termination fallback.
    assert_eq!(
        run_guest(CONSUMER_NULL),
        ExitReason::ProcessExit(0xC000_0417)
    );
}
