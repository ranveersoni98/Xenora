// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration conformance for the legacy CRT console key input.
//!
//! `_getch` and `_getche` read one console key. The machine's console input
//! buffer is empty — no keyboard exists — so a read would block the one
//! executor forever. The documented honest behavior: a program that merely
//! imports the forms binds undisturbed, while actually calling one stops the
//! guest rather than pretending a key arrived.

use std::sync::Arc;

use xenora_loader::cpu::{CpuState, ExitReason};
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::GuestMemory;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

#[test]
fn console_keys_bind_and_stop_the_guest_when_called() {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, state);
    let mut memory = GuestMemory::new();
    for symbol in ["_getch", "_getche"] {
        // The legacy CRT binds the import: a program that never reads a key
        // runs undisturbed.
        let service = registry
            .resolve("msvcrt.dll", &ImportName::Name(symbol.to_owned()))
            .unwrap_or_else(|| panic!("{symbol} resolves through the legacy CRT"));
        // Actually reading a key stops the guest honestly: the empty console
        // input would block the one executor forever.
        let result = (service.handler)(
            &Win64Args::new(&CpuState::default()),
            &mut CpuState::default(),
            &mut memory,
        );
        assert!(
            matches!(result, Err(ExitReason::IllegalInstruction(0xFE))),
            "{symbol} stops the guest rather than blocking forever"
        );
    }
}
