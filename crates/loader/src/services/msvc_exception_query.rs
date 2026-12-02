// SPDX-License-Identifier: GPL-3.0-or-later
//! Idle per-thread VCRUNTIME exception-state slots. Active EH dispatch and
//! catch/unwind accounting are explicit boundaries pending EH integration.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
fn idle(memory: &GuestMemory, teb: u64) -> bool {
    let range = (teb, 0)..=(teb, u64::MAX);
    memory
        .exception_frames
        .range(range.clone())
        .next()
        .is_none()
        && memory.scope_frames.range(range.clone()).next().is_none()
        && memory.eh3_frames.range(range.clone()).next().is_none()
        && memory.eh3_catches.range(range).next().is_none()
}

pub(super) fn register(registry: &mut ImportRegistry) {
    let slots = Arc::new(Mutex::new(BTreeMap::<u64, u64>::new()));
    for (symbol, offset) in [
        ("__current_exception", 0u64),
        ("__current_exception_context", 8),
    ] {
        let slots = Arc::clone(&slots);
        registry.register_with_status(
            "vcruntime140.dll",
            symbol,
            ServiceStatus::Partial,
            move |_, cpu, memory| {
                if !idle(memory, cpu.gs_base) {
                    return Err(LIMIT);
                }
                let mut slots = slots.lock().expect("exception slots");
                let address = if let Some(address) = slots.get(&cpu.gs_base) {
                    *address
                } else {
                    if slots.len() >= 256 {
                        return Err(LIMIT);
                    }
                    let address = memory
                        .map_heap_allocation(PROCESS_HEAP, 16)
                        .map_err(ExitReason::MemoryFault)?;
                    if let Err(error) = memory.write_bytes(address, &[0; 16]) {
                        memory.release_heap_allocation(PROCESS_HEAP, address);
                        return Err(ExitReason::MemoryFault(error));
                    }
                    slots.insert(cpu.gs_base, address);
                    address
                };
                Ok(address + offset)
            },
        );
    }
    registry.register_with_status(
        "msvcp140.dll",
        "?uncaught_exception@std@@YA_NXZ",
        ServiceStatus::Partial,
        move |_, cpu, memory| {
            if !idle(memory, cpu.gs_base) {
                return Err(LIMIT);
            }
            if let Some(address) = slots.lock().expect("exception slots").get(&cpu.gs_base) {
                if memory.read_u64(*address).map_err(ExitReason::MemoryFault)? != 0
                    || memory
                        .read_u64(*address + 8)
                        .map_err(ExitReason::MemoryFault)?
                        != 0
                {
                    return Err(LIMIT);
                }
            }
            Ok(0)
        },
    );
}
