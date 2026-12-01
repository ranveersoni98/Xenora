// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded I/O completion ports.
//!
//! Documented (Microsoft Learn, "CreateIoCompletionPort",
//! "PostQueuedCompletionStatus" and "GetQueuedCompletionStatus"): a completion
//! port owns a queue of completion packets, a post supplies an opaque completion
//! key and overlapped pointer, and retrieval returns queued packets in FIFO
//! order. This first slice implements exactly that manual queue for an
//! unassociated port. Associating file handles and completing overlapped file
//! operations is not implemented and is refused explicitly.

use super::{
    ERROR_INVALID_HANDLE, ERROR_NOACCESS, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED,
    GuestObject, KERNEL32, ServicesState,
};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

const IO_API: &str = "api-ms-win-core-io-l1-1-0.dll";
const INVALID_HANDLE_VALUE_FILE: u64 = u64::MAX;
const ERROR_WAIT_TIMEOUT: u32 = 258;
/// A completion port is a synchronization object with no documented fixed
/// queue bound. Xenora bounds host memory while leaving ample room for manual
/// completion traffic.
const MAX_PACKETS: usize = 4096;
/// The scheduler itself bounds guest threads to 64.
const MAX_WAITERS: usize = 64;

#[derive(Clone, Copy)]
struct CompletionPacket {
    bytes: u32,
    key: u64,
    overlapped: u64,
}

#[derive(Clone, Copy)]
struct CompletionOutput {
    bytes: u64,
    key: u64,
    overlapped: u64,
}

/// FIFO packets and the guest TEBs parked for one.
pub(super) struct CompletionPort {
    packets: VecDeque<CompletionPacket>,
    /// TEB to clock deadline; `None` is an infinite wait. The waiter is stored
    /// here rather than in the generic object-wait table because retrieval pops
    /// the packet as part of completing the same import call.
    waiters: BTreeMap<u64, Option<u64>>,
}

impl CompletionPort {
    fn new() -> Self {
        Self {
            packets: VecDeque::new(),
            waiters: BTreeMap::new(),
        }
    }
}

fn port_for(state: &Arc<ServicesState>, handle: u64) -> Option<Arc<Mutex<CompletionPort>>> {
    let objects = state.objects.lock().expect("guest object state");
    match objects.handles.get(&handle) {
        Some(GuestObject::CompletionPort(port)) => Some(Arc::clone(port)),
        _ => None,
    }
}

fn create_port(
    state: &Arc<ServicesState>,
    args: &crate::imports::Win64Args,
    teb: u64,
) -> Result<u64, ExitReason> {
    let (file, existing) = (args.rcx, args.rdx);
    if file != INVALID_HANDLE_VALUE_FILE || existing != 0 {
        // File association and overlapped file completion are the follow-up
        // slice, not silent no-ops.
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    // The concurrency hint does not change the deterministic scheduler.
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(handle) = objects.next_handle() else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    objects.insert_handle(
        handle,
        GuestObject::CompletionPort(Arc::new(Mutex::new(CompletionPort::new()))),
    );
    Ok(handle)
}

fn post_packet(
    state: &Arc<ServicesState>,
    teb: u64,
    handle: u64,
    bytes: u64,
    key: u64,
    overlapped: u64,
) -> Result<u64, ExitReason> {
    let Some(port) = port_for(state, handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    {
        let mut port = port.lock().expect("completion port");
        if port.packets.len() == MAX_PACKETS {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        port.packets.push_back(CompletionPacket {
            bytes: bytes as u32,
            key,
            overlapped,
        });
    }
    state.hooks.signal();
    Ok(1)
}

fn output_valid(memory: &GuestMemory, output: CompletionOutput) -> bool {
    output.bytes != 0
        && output.key != 0
        && output.overlapped != 0
        && memory.check_write(output.bytes, 4).is_ok()
        && memory.check_write(output.key, 8).is_ok()
        && memory.check_write(output.overlapped, 8).is_ok()
}

fn get_packet(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    output: CompletionOutput,
    timeout: u32,
) -> Result<u64, ExitReason> {
    let Some(port) = port_for(state, handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    // Validate every output before deciding whether the call can block. No
    // output is written on timeout or failure.
    if !output_valid(memory, output) {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }

    let mut port = port.lock().expect("completion port");
    if let Some(&deadline) = port.waiters.get(&teb) {
        if deadline.is_some_and(|deadline| state.clock.performance_count() >= deadline) {
            port.waiters.remove(&teb);
            return state.fail(teb, ERROR_WAIT_TIMEOUT, 0);
        }
    } else if port.packets.is_empty() {
        if timeout == 0 {
            return state.fail(teb, ERROR_WAIT_TIMEOUT, 0);
        }
        if !state.hooks.is_attached() {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        if port.waiters.len() == MAX_WAITERS {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        port.waiters.insert(teb, state.deadline(timeout));
        return Err(ExitReason::GuestBlocked);
    }

    let Some(packet) = port.packets.pop_front() else {
        return Err(ExitReason::GuestBlocked);
    };
    port.waiters.remove(&teb);
    drop(port);
    memory
        .write_u32(output.bytes, packet.bytes)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(output.key, packet.key)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(output.overlapped, packet.overlapped)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let create = Arc::clone(state);
    registry.register(
        KERNEL32,
        "CreateIoCompletionPort",
        move |args, cpu, _memory| create_port(&create, args, cpu.gs_base),
    );
    let post = Arc::clone(state);
    registry.register(
        KERNEL32,
        "PostQueuedCompletionStatus",
        move |args, cpu, _memory| {
            post_packet(&post, cpu.gs_base, args.rcx, args.rdx, args.r8, args.r9)
        },
    );
    let get = Arc::clone(state);
    registry.register(
        KERNEL32,
        "GetQueuedCompletionStatus",
        move |args, cpu, memory| {
            get_packet(
                &get,
                memory,
                cpu.gs_base,
                args.rcx,
                CompletionOutput {
                    bytes: args.rdx,
                    key: args.r8,
                    overlapped: args.r9,
                },
                args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32,
            )
        },
    );
    for symbol in [
        "CreateIoCompletionPort",
        "PostQueuedCompletionStatus",
        "GetQueuedCompletionStatus",
    ] {
        registry.alias(IO_API, KERNEL32, symbol);
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    const TEB: u64 = 0x70000;
    const OUT: u64 = 0x50000;

    fn output() -> CompletionOutput {
        CompletionOutput {
            bytes: OUT,
            key: OUT + 8,
            overlapped: OUT + 16,
        }
    }

    fn get(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        port: u64,
        timeout: u32,
    ) -> Result<u64, ExitReason> {
        get_packet(state, memory, TEB, port, output(), timeout)
    }

    fn attached() -> (Arc<ServicesState>, Arc<MockClock>, GuestMemory, u64) {
        let clock = Arc::new(MockClock::new(0));
        let state = Arc::new(ServicesState::new(
            Arc::clone(&clock) as Arc<dyn crate::services::Clock>
        ));
        let mut cpu = CpuState::new(0, 0);
        cpu.gs_base = TEB;
        state.attach_scheduler(&cpu).unwrap();
        let mut memory = GuestMemory::default();
        memory
            .map_region(OUT, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let port = create_port(
            &state,
            &crate::imports::Win64Args {
                rcx: u64::MAX,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0,
            },
            TEB,
        )
        .unwrap();
        (state, clock, memory, port)
    }

    #[test]
    fn parked_retrieval_resumes_and_pops_the_posted_packet() {
        let (state, _clock, mut memory, port) = attached();
        assert!(matches!(
            get(&state, &mut memory, port, u32::MAX),
            Err(ExitReason::GuestBlocked)
        ));
        assert_eq!(post_packet(&state, TEB, port, 7, 0x33, 0x44), Ok(1));
        assert_eq!(get(&state, &mut memory, port, u32::MAX), Ok(1));
        assert_eq!(memory.read_u32(OUT), Ok(7));
        assert_eq!(memory.read_u64(OUT + 8), Ok(0x33));
        assert_eq!(memory.read_u64(OUT + 16), Ok(0x44));
    }

    #[test]
    fn parked_retrieval_times_out_without_consuming_a_late_packet() {
        let (state, clock, mut memory, port) = attached();
        assert!(matches!(
            get(&state, &mut memory, port, 1),
            Err(ExitReason::GuestBlocked)
        ));
        clock.advance(10_000);
        assert_eq!(get(&state, &mut memory, port, 1), Ok(0));
        assert_eq!(state.last_error(TEB), ERROR_WAIT_TIMEOUT);
    }
}
