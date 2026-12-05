// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded I/O completion ports.
//!
//! Documented (Microsoft Learn, "CreateIoCompletionPort",
//! "PostQueuedCompletionStatus" and "GetQueuedCompletionStatus"): a completion
//! port owns a queue of completion packets, a post supplies an opaque completion
//! key and overlapped pointer, and retrieval returns queued packets in FIFO
//! order. A port can also be permanently associated with one overlapped
//! synthetic-file handle; successfully completed overlapped file operations
//! queue packets on the same bounded FIFO. Pending operations, cancellation
//! and event signaling remain explicit boundaries.

use super::{
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS, ERROR_NOT_ENOUGH_MEMORY,
    ERROR_NOT_SUPPORTED, GuestObject, KERNEL32, ServicesState, files,
};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

const IO_API: &str = "api-ms-win-core-io-l1-1-0.dll";
const OVERLAPPED_ENTRY_SIZE: u64 = 32;
const INVALID_HANDLE_VALUE_FILE: u64 = u64::MAX;
const ERROR_WAIT_TIMEOUT: u32 = 258;
const ERROR_NOT_FOUND: u32 = 1168;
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
    error: u32,
}

#[derive(Clone, Copy)]
struct CompletionOutput {
    bytes: u64,
    key: u64,
    overlapped: u64,
}

/// The permanent association of one open overlapped file instance with one
/// completion port. The port reference keeps the port alive after its last
/// directly held handle closes, as the associated file handle does on Windows.
#[derive(Clone)]
pub(super) struct FileCompletion {
    pub(super) port: Arc<Mutex<CompletionPort>>,
    pub(super) key: u64,
}

/// FIFO packets and the guest TEBs parked for one.
pub(super) struct CompletionPort {
    packets: VecDeque<CompletionPacket>,
    /// Slots reserved by pending socket operations. The reservation is
    /// consumed only when that operation publishes its completion packet.
    reserved: usize,
    /// TEB to clock deadline; `None` is an infinite wait. The waiter is stored
    /// here rather than in the generic object-wait table because retrieval pops
    /// the packet as part of completing the same import call.
    waiters: BTreeMap<u64, Option<u64>>,
}

impl CompletionPort {
    fn new() -> Self {
        Self {
            packets: VecDeque::new(),
            reserved: 0,
            waiters: BTreeMap::new(),
        }
    }
}

/// Whether one more completion packet fits in the bounded queue.
pub(super) fn completion_has_capacity(port: &Arc<Mutex<CompletionPort>>) -> bool {
    let port = port.lock().expect("completion port");
    port.packets.len() + port.reserved < MAX_PACKETS
}

/// Reserve one future completion slot for a pending socket operation.
pub(super) fn reserve_completion_packet(port: &Arc<Mutex<CompletionPort>>) -> bool {
    let mut port = port.lock().expect("completion port");
    if port.packets.len() + port.reserved == MAX_PACKETS {
        return false;
    }
    port.reserved += 1;
    true
}

/// Release a reservation whose operation is being destroyed without a
/// completion publication. This is used only for process teardown paths that
/// have no guest-memory access; normal close and cancellation complete the
/// operation and consume the reservation instead.
pub(super) fn release_completion_packet(port: &Arc<Mutex<CompletionPort>>) {
    let mut port = port.lock().expect("completion port");
    port.reserved = port.reserved.saturating_sub(1);
}

/// Queue one successful file completion. The caller validates capacity before
/// starting the transfer; the deterministic import call cannot be interrupted
/// between that validation and this queueing, so a full queue here is a logic
/// error rather than a guest-visible race.
pub(super) fn queue_file_completion(
    state: &Arc<ServicesState>,
    port: &Arc<Mutex<CompletionPort>>,
    bytes: u32,
    key: u64,
    overlapped: u64,
) {
    let queued = {
        let mut port = port.lock().expect("completion port");
        if port.packets.len() + port.reserved < MAX_PACKETS {
            port.packets.push_back(CompletionPacket {
                bytes,
                key,
                overlapped,
                error: 0,
            });
            true
        } else {
            false
        }
    };
    assert!(
        queued,
        "completion capacity was validated before the transfer"
    );
    state.hooks.signal();
}

/// Queue one socket completion. Unlike the file path, socket completion can
/// become ready after the initiating call, so capacity is reported rather
/// than asserted.
pub(super) fn queue_socket_completion(
    state: &Arc<ServicesState>,
    port: &Arc<Mutex<CompletionPort>>,
    bytes: u32,
    key: u64,
    overlapped: u64,
    error: u32,
) -> bool {
    let queued = {
        let mut port = port.lock().expect("completion port");
        if port.packets.len() + port.reserved < MAX_PACKETS {
            port.packets.push_back(CompletionPacket {
                bytes,
                key,
                overlapped,
                error,
            });
            true
        } else {
            false
        }
    };
    if queued {
        state.hooks.signal();
    }
    queued
}

/// Queue a completion whose slot was reserved when the socket operation
/// became pending. Returns false only if the internal reservation invariant
/// was broken; the caller still publishes the operation result in overlapped
/// memory so the guest is never left without a completion state.
pub(super) fn queue_reserved_socket_completion(
    state: &Arc<ServicesState>,
    port: &Arc<Mutex<CompletionPort>>,
    bytes: u32,
    key: u64,
    overlapped: u64,
    error: u32,
) -> bool {
    let queued = {
        let mut port = port.lock().expect("completion port");
        if port.reserved == 0 {
            false
        } else {
            port.reserved -= 1;
            port.packets.push_back(CompletionPacket {
                bytes,
                key,
                overlapped,
                error,
            });
            true
        }
    };
    if queued {
        state.hooks.signal();
    }
    queued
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
    if file == INVALID_HANDLE_VALUE_FILE && existing != 0 {
        // The documentation permits INVALID_HANDLE_VALUE only when no existing
        // port is supplied: there would be no file to associate otherwise.
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    // The concurrency hint does not change the deterministic scheduler.
    let mut objects = state.objects.lock().expect("guest object state");
    let existing_port = if existing == 0 {
        None
    } else {
        match objects.handles.get(&existing) {
            Some(GuestObject::CompletionPort(port)) => Some(Arc::clone(port)),
            _ => return state.fail(teb, ERROR_INVALID_HANDLE, 0),
        }
    };
    if file == INVALID_HANDLE_VALUE_FILE {
        let Some(handle) = objects.next_handle() else {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        objects.insert_handle(
            handle,
            GuestObject::CompletionPort(Arc::new(Mutex::new(CompletionPort::new()))),
        );
        return Ok(handle);
    }

    let new_handle = if existing == 0 {
        let Some(handle) = objects.next_handle() else {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        Some(handle)
    } else {
        None
    };
    drop(objects);

    // Winsock endpoints are synthetic socket handles rather than kernel
    // object-table entries. Their association state therefore lives in the
    // Winsock table, but uses the same completion-port object and the same
    // one-association rule as an overlapped file.
    let is_socket = state
        .winsock
        .lock()
        .expect("guest Winsock state")
        .is_socket(file);
    if is_socket {
        let port = existing_port.unwrap_or_else(|| Arc::new(Mutex::new(CompletionPort::new())));
        let result = state
            .winsock
            .lock()
            .expect("guest Winsock state")
            .associate_completion(file, Arc::clone(&port), args.r8);
        if let Err(error) = result {
            return state.fail(teb, error, 0);
        }
        if let Some(handle) = new_handle {
            let mut objects = state.objects.lock().expect("guest object state");
            objects.insert_handle(handle, GuestObject::CompletionPort(port));
            return Ok(handle);
        }
        return Ok(existing);
    }

    let mut objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(open)) = objects.handles.get_mut(&file) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if !open.overlapped || open.completion.is_some() {
        // Win32 maps the NT one-association rule to ERROR_INVALID_PARAMETER.
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if open.directory || open.reparse || files::is_nul_path(&open.path) {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let port = existing_port.unwrap_or_else(|| Arc::new(Mutex::new(CompletionPort::new())));
    open.completion = Some(FileCompletion {
        port: Arc::clone(&port),
        key: args.r8,
    });
    if let Some(handle) = new_handle {
        objects.insert_handle(handle, GuestObject::CompletionPort(port));
        Ok(handle)
    } else {
        Ok(existing)
    }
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
        if port.packets.len() + port.reserved == MAX_PACKETS {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        port.packets.push_back(CompletionPacket {
            bytes: bytes as u32,
            key,
            overlapped,
            error: 0,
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
            drop(port);
            let _ = memory.write_u64(output.overlapped, 0);
            return state.fail(teb, ERROR_WAIT_TIMEOUT, 0);
        }
    } else if port.packets.is_empty() {
        if timeout == 0 {
            drop(port);
            let _ = memory.write_u64(output.overlapped, 0);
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
    if packet.error != 0 {
        return state.fail(teb, packet.error, 0);
    }
    Ok(1)
}

fn batch_output_valid(memory: &GuestMemory, entries: u64, count: u32, removed: u64) -> bool {
    if entries == 0 || removed == 0 || count == 0 {
        return false;
    }
    let Some(bytes) = u64::from(count).checked_mul(OVERLAPPED_ENTRY_SIZE) else {
        return false;
    };
    memory.check_write(entries, bytes as usize).is_ok() && memory.check_write(removed, 4).is_ok()
}

/// `GetQueuedCompletionStatusEx` for the manual queue. Retrieval stops at the
/// packets already queued, as the API returns once at least one packet is
/// available rather than waiting to fill the caller's array. Manual packets
/// have no overlapped I/O status, so their `Internal` field is zero.
#[allow(clippy::too_many_arguments)]
fn get_packets_ex(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    entries: u64,
    count: u32,
    removed: u64,
    timeout: u32,
    alertable: u64,
) -> Result<u64, ExitReason> {
    let Some(port) = port_for(state, handle) else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if count == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if !batch_output_valid(memory, entries, count, removed) {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }

    let mut port = port.lock().expect("completion port");
    if let Some(&deadline) = port.waiters.get(&teb) {
        if deadline.is_some_and(|deadline| state.clock.performance_count() >= deadline) {
            port.waiters.remove(&teb);
            drop(port);
            memory
                .write_u32(removed, 0)
                .map_err(ExitReason::MemoryFault)?;
            return state.fail(teb, ERROR_WAIT_TIMEOUT, 0);
        }
    } else if port.packets.is_empty() {
        if timeout == 0 {
            drop(port);
            memory
                .write_u32(removed, 0)
                .map_err(ExitReason::MemoryFault)?;
            return state.fail(teb, ERROR_WAIT_TIMEOUT, 0);
        }
        if alertable != 0 || !state.hooks.is_attached() {
            return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        if port.waiters.len() == MAX_WAITERS {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        port.waiters.insert(teb, state.deadline(timeout));
        return Err(ExitReason::GuestBlocked);
    }

    if port.packets.is_empty() {
        return Err(ExitReason::GuestBlocked);
    }
    let available = port.packets.len().min(count as usize);
    let mut packets = Vec::with_capacity(available);
    for _ in 0..available {
        packets.push(port.packets.pop_front().expect("available packet"));
    }
    port.waiters.remove(&teb);
    drop(port);

    for (index, packet) in packets.iter().enumerate() {
        let at = entries
            .checked_add(index as u64 * OVERLAPPED_ENTRY_SIZE)
            .ok_or(ExitReason::MemoryFault(
                crate::memory::MemoryError::Overflow,
            ))?;
        memory
            .write_u64(at, packet.key)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(at + 8, packet.overlapped)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(at + 16, u64::from(packet.error))
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(at + 24, packet.bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    memory
        .write_u32(removed, packets.len() as u32)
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
    let get_ex = Arc::clone(state);
    registry.register(
        KERNEL32,
        "GetQueuedCompletionStatusEx",
        move |args, cpu, memory| {
            get_packets_ex(
                &get_ex,
                memory,
                cpu.gs_base,
                args.rcx,
                args.rdx,
                args.r8 as u32,
                args.r9,
                args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32,
                args.get(5, memory).map_err(ExitReason::MemoryFault)?,
            )
        },
    );
    let modes = Arc::clone(state);
    registry.register(
        KERNEL32,
        "SetFileCompletionNotificationModes",
        move |args, cpu, _memory| {
            let flags = args.rdx as u32;
            if flags & !1 != 0 {
                return modes.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            let mut net = modes.winsock.lock().expect("guest Winsock state");
            if !net.is_socket(args.rcx) {
                return modes.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
            }
            match net.set_skip_completion_port_on_success(args.rcx, flags & 1 != 0) {
                Ok(()) => Ok(1),
                Err(error) => modes.fail(cpu.gs_base, error, 0),
            }
        },
    );

    let cancel = Arc::clone(state);
    registry.register(KERNEL32, "CancelIo", move |args, cpu, memory| {
        let handle = args.rcx;
        let is_socket = cancel
            .winsock
            .lock()
            .expect("guest Winsock state")
            .is_socket(handle);
        if is_socket {
            let result = cancel
                .winsock
                .lock()
                .expect("guest Winsock state")
                .cancel_overlapped(&cancel, memory, handle, None, Some(cpu.gs_base))
                .map(|_| 1);
            return match result {
                Ok(value) => Ok(value),
                Err(error) => cancel.fail(cpu.gs_base, error, 0),
            };
        }
        let is_file = matches!(
            cancel
                .objects
                .lock()
                .expect("guest object state")
                .handles
                .get(&handle),
            Some(GuestObject::File(_))
        );
        if is_file {
            // File transfers in this machine finish inside their initiating
            // call, so there is never a pending file operation left to cancel.
            Ok(1)
        } else {
            cancel.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0)
        }
    });
    let cancel_ex = Arc::clone(state);
    registry.register(KERNEL32, "CancelIoEx", move |args, cpu, memory| {
        let handle = args.rcx;
        let requested = (args.rdx != 0).then_some(args.rdx);
        let is_socket = cancel_ex
            .winsock
            .lock()
            .expect("guest Winsock state")
            .is_socket(handle);
        if is_socket {
            let result = cancel_ex
                .winsock
                .lock()
                .expect("guest Winsock state")
                .cancel_overlapped(&cancel_ex, memory, handle, requested, None)
                .and_then(|count| {
                    if count == 0 {
                        Err(ERROR_NOT_FOUND)
                    } else {
                        Ok(1)
                    }
                });
            return match result {
                Ok(value) => Ok(value),
                Err(error) => cancel_ex.fail(cpu.gs_base, error, 0),
            };
        }
        let is_file = matches!(
            cancel_ex
                .objects
                .lock()
                .expect("guest object state")
                .handles
                .get(&handle),
            Some(GuestObject::File(_))
        );
        if is_file {
            Ok(1)
        } else {
            cancel_ex.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0)
        }
    });

    for symbol in [
        "CreateIoCompletionPort",
        "PostQueuedCompletionStatus",
        "GetQueuedCompletionStatus",
        "GetQueuedCompletionStatusEx",
    ] {
        registry.alias(IO_API, KERNEL32, symbol);
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }
    for symbol in [
        "CancelIo",
        "CancelIoEx",
        "SetFileCompletionNotificationModes",
    ] {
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

    fn get_ex(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        port: u64,
        count: u32,
        timeout: u32,
        alertable: u64,
    ) -> Result<u64, ExitReason> {
        get_packets_ex(
            state,
            memory,
            TEB,
            port,
            OUT + 0x100,
            count,
            OUT,
            timeout,
            alertable,
        )
    }

    fn attached() -> (Arc<ServicesState>, Arc<MockClock>, GuestMemory, u64) {
        let clock = Arc::new(MockClock::new(0));
        let state = Arc::new(ServicesState::new(
            Arc::clone(&clock) as Arc<dyn crate::services::Clock>
        ));
        let mut cpu = CpuState::new(0, 0);
        cpu.gs_base = TEB;
        let mut memory = GuestMemory::default();
        state.attach_scheduler(&cpu, &memory).unwrap();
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
    fn registration_exposes_the_batch_api_and_its_api_set_alias() {
        let (state, _clock, _memory, _port) = attached();
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let keys: Vec<_> = registry.iter_resolution_keys().collect();
        assert!(keys.iter().any(|(module, _, service)| {
            *module == KERNEL32 && service.symbol == "GetQueuedCompletionStatusEx"
        }));
        assert!(keys.iter().any(|(module, _, service)| {
            *module == IO_API && service.symbol == "GetQueuedCompletionStatusEx"
        }));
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

    #[test]
    fn batch_retrieval_preserves_fifo_order_and_partial_counts() {
        let (state, _clock, mut memory, port) = attached();
        for (bytes, key, overlapped) in [(4, 0x11, 0x21), (8, 0x12, 0x22), (12, 0x13, 0x23)] {
            assert_eq!(
                post_packet(&state, TEB, port, bytes, key, overlapped),
                Ok(1)
            );
        }

        assert_eq!(get_ex(&state, &mut memory, port, 2, 0, 0), Ok(1));
        assert_eq!(memory.read_u32(OUT), Ok(2));
        for (index, (bytes, key, overlapped)) in
            [(4, 0x11, 0x21), (8, 0x12, 0x22)].iter().enumerate()
        {
            let at = OUT + 0x100 + index as u64 * OVERLAPPED_ENTRY_SIZE;
            assert_eq!(memory.read_u64(at), Ok(*key));
            assert_eq!(memory.read_u64(at + 8), Ok(*overlapped));
            assert_eq!(memory.read_u32(at + 24), Ok(*bytes));
            assert_eq!(memory.read_u64(at + 16), Ok(0));
        }

        assert_eq!(get_ex(&state, &mut memory, port, 2, 0, 0), Ok(1));
        assert_eq!(memory.read_u32(OUT), Ok(1));
        assert_eq!(memory.read_u64(OUT + 0x100), Ok(0x13));
        assert_eq!(memory.read_u64(OUT + 0x108), Ok(0x23));
        assert_eq!(memory.read_u32(OUT + 0x118), Ok(12));
    }

    #[test]
    fn batch_retrieval_validates_outputs_before_consuming_or_parking() {
        let (state, _clock, mut memory, port) = attached();
        assert_eq!(post_packet(&state, TEB, port, 7, 0x33, 0x44), Ok(1));
        assert_eq!(get_ex(&state, &mut memory, port, 0, 0, 0), Ok(0));
        assert_eq!(state.last_error(TEB), ERROR_INVALID_PARAMETER);

        assert_eq!(
            get_packets_ex(&state, &mut memory, TEB, port, 0, 1, OUT, 0, 0),
            Ok(0)
        );
        assert_eq!(state.last_error(TEB), ERROR_NOACCESS);
        assert_eq!(
            get_packets_ex(&state, &mut memory, TEB, port, OUT + 0x100, 1024, OUT, 0, 0),
            Ok(0)
        );
        assert_eq!(state.last_error(TEB), ERROR_NOACCESS);

        // The failed calls did not consume the packet or park the thread.
        assert_eq!(get_ex(&state, &mut memory, port, 1, 0, 0), Ok(1));
        assert_eq!(memory.read_u32(OUT), Ok(1));
        assert_eq!(memory.read_u32(OUT + 0x118), Ok(7));
    }

    #[test]
    fn batch_timeout_reports_zero_entries_and_alertable_blocking_is_refused() {
        let (state, clock, mut memory, port) = attached();
        assert_eq!(get_ex(&state, &mut memory, port, 4, 0, 0), Ok(0));
        assert_eq!(state.last_error(TEB), ERROR_WAIT_TIMEOUT);
        assert_eq!(memory.read_u32(OUT), Ok(0));

        assert_eq!(get_ex(&state, &mut memory, port, 4, 1, 1), Ok(0));
        assert_eq!(state.last_error(TEB), ERROR_NOT_SUPPORTED);

        assert!(matches!(
            get_ex(&state, &mut memory, port, 4, 1, 0),
            Err(ExitReason::GuestBlocked)
        ));
        clock.advance(10_000);
        assert_eq!(get_ex(&state, &mut memory, port, 4, 1, 0), Ok(0));
        assert_eq!(state.last_error(TEB), ERROR_WAIT_TIMEOUT);
        assert_eq!(memory.read_u32(OUT), Ok(0));
    }

    #[test]
    fn parked_batch_retrieval_resumes_with_every_available_packet() {
        let (state, _clock, mut memory, port) = attached();
        assert!(matches!(
            get_ex(&state, &mut memory, port, 4, u32::MAX, 0),
            Err(ExitReason::GuestBlocked)
        ));
        assert_eq!(post_packet(&state, TEB, port, 1, 0x31, 0x41), Ok(1));
        assert_eq!(post_packet(&state, TEB, port, 2, 0x32, 0x42), Ok(1));
        assert_eq!(get_ex(&state, &mut memory, port, 4, u32::MAX, 0), Ok(1));
        assert_eq!(memory.read_u32(OUT), Ok(2));
        assert_eq!(memory.read_u32(OUT + 0x118), Ok(1));
        assert_eq!(memory.read_u32(OUT + 0x138), Ok(2));

        // An already available packet can be retrieved by an alertable call:
        // no wait, alertable or otherwise, is needed.
        assert_eq!(post_packet(&state, TEB, port, 3, 0x33, 0x43), Ok(1));
        assert_eq!(get_ex(&state, &mut memory, port, 4, 0, 1), Ok(1));
        assert_eq!(memory.read_u32(OUT), Ok(1));
    }
    #[test]
    fn socket_completion_reservations_are_not_consumed_by_unreserved_packets() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let port = Arc::new(Mutex::new(CompletionPort::new()));
        assert!(reserve_completion_packet(&port));
        {
            let mut inner = port.lock().expect("completion port");
            for index in 0..MAX_PACKETS - 1 {
                inner.packets.push_back(CompletionPacket {
                    bytes: index as u32,
                    key: 0,
                    overlapped: 0,
                    error: 0,
                });
            }
        }
        assert!(!completion_has_capacity(&port));
        assert!(!queue_socket_completion(&state, &port, 1, 2, 3, 0));
        assert!(queue_reserved_socket_completion(&state, &port, 1, 2, 3, 0));
        let inner = port.lock().expect("completion port");
        assert_eq!(inner.packets.len(), MAX_PACKETS);
        assert_eq!(inner.reserved, 0);
        drop(inner);

        let port = Arc::new(Mutex::new(CompletionPort::new()));
        assert!(reserve_completion_packet(&port));
        release_completion_packet(&port);
        let inner = port.lock().expect("completion port");
        assert_eq!(inner.reserved, 0);
    }
}
