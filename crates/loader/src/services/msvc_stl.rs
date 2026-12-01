// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft STL `ios_base::Init` reference-count services.
//!
//! The public Microsoft STL `stl/src/iostream.cpp` at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` defines the count and
//! operations. The final destructor flushes the bounded synthetic `std::cout`
//! and `std::clog` objects when present.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::sync::{Arc, Mutex};

const MODULE: &str = "msvcp140.dll";
const COUT: &str = "?cout@std@@3V?$basic_ostream@DU?$char_traits@D@std@@@1@A";
const CLOG: &str = "?clog@std@@3V?$basic_ostream@DU?$char_traits@D@std@@@1@A";
const STANDARD_OSTREAMS: [(u32, &str); 2] = [(1, COUT), (2, CLOG)];
type StandardOstreamSlots = Mutex<[Option<u64>; STANDARD_OSTREAMS.len()]>;
/// A guest object large enough for the documented x64 `ios_base` fields this
/// slice reads. It is not a Microsoft STL object layout.
const STANDARD_OSTREAM_BYTES: usize = 128;
/// Matches the CRT transfer bound used by the host stream services.
const MAX_STANDARD_OSTREAM_TRANSFER: u64 = 1 << 20;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

fn count_address(slot: &mut Option<u64>, memory: &mut GuestMemory) -> Result<u64, ExitReason> {
    if let Some(address) = *slot {
        return Ok(address);
    }
    let address = memory
        .map_heap_allocation(PROCESS_HEAP, 4)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(address, u32::MAX)
        .map_err(ExitReason::MemoryFault)?;
    *slot = Some(address);
    Ok(address)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    registry.register_with_status(
        MODULE,
        "?_Random_device@std@@YAIXZ",
        ServiceStatus::Partial,
        |_, _, _| {
            let mut bytes = [0u8; 4];
            super::advapi::fill_random(&mut bytes)
                .map_err(|_| ExitReason::IllegalInstruction(0xFE))?;
            Ok(u64::from(u32::from_le_bytes(bytes)))
        },
    );

    let standard_ostreams = Arc::clone(&state.msvc_standard_ostreams);

    // Writable, distinct process-lifetime locale ID cells.
    // Facet construction itself is not implemented here.
    for (symbol, size) in [
        ("?id@?$codecvt@DDU_Mbstatet@@@std@@2V0locale@2@A", 8usize),
        ("?id@?$ctype@_W@std@@2V0locale@2@A", 8usize),
        ("?_Id_cnt@id@locale@std@@0HA", 4usize),
    ] {
        let address = Mutex::new(None);

        registry.register_data(MODULE, symbol, ServiceStatus::Partial, move |memory| {
            let mut slot = address.lock().expect("locale ID storage");

            if let Some(existing) = *slot {
                return Ok(existing);
            }

            let ptr = memory.map_heap_allocation(PROCESS_HEAP, size)?;

            memory.write_bytes(ptr, &vec![0u8; size])?;
            *slot = Some(ptr);

            Ok(ptr)
        });
    }

    // Supported subset of Windows-to-generic error mappings.
    registry.register_with_status(
        MODULE,
        "?_Winerror_map@std@@YAHH@Z",
        ServiceStatus::Partial,
        |args, _, _| {
            let error = match args.rcx as u32 {
                0 => 0,
                2 | 3 => 2,
                4 => 24,
                5 => 13,
                6 => 22,
                _ => return Err(LIMIT),
            };

            Ok(error)
        },
    );

    // Stable guest pointers for supported generic error messages.
    // Unknown codes remain outside this partial implementation.
    let error_strings = Mutex::new(std::collections::BTreeMap::<u32, u64>::new());

    registry.register_with_status(
        MODULE,
        "?_Syserror_map@std@@YAPEBDH@Z",
        ServiceStatus::Partial,
        move |args, _, memory| {
            let code = args.rcx as u32;

            if !matches!(code, 2 | 9 | 12 | 13 | 22 | 24 | 28) {
                return Err(LIMIT);
            }

            let mut cache = error_strings.lock().expect("MSVC error strings");

            if let Some(&ptr) = cache.get(&code) {
                return Ok(ptr);
            }

            let mut bytes = super::crt_files::error_text(code)
                .to_ascii_lowercase()
                .into_bytes();

            bytes.push(0);

            let ptr = memory
                .map_heap_allocation(PROCESS_HEAP, bytes.len())
                .map_err(ExitReason::MemoryFault)?;

            memory
                .write_bytes(ptr, &bytes)
                .map_err(ExitReason::MemoryFault)?;

            cache.insert(code, ptr);

            Ok(ptr)
        },
    );

    // Microsoft x64 locale::facet has a 32-bit reference count at offset 8.
    // Both calls share a lock so their guest-memory update is indivisible.
    let facet_lock = Arc::new(Mutex::new(()));
    for (symbol, increment) in [
        ("?_Incref@facet@locale@std@@UEAAXXZ", true),
        ("?_Decref@facet@locale@std@@UEAAPEAV_Facet_base@3@XZ", false),
    ] {
        let lock = Arc::clone(&facet_lock);
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, _, memory| {
                let _guard = lock.lock().expect("Microsoft facet reference count");
                let address = field(args.rcx, 8)?;
                let previous = memory.read_u32(address).map_err(ExitReason::MemoryFault)?;
                let next = if increment {
                    previous.wrapping_add(1)
                } else {
                    previous.wrapping_sub(1)
                };
                memory
                    .write_u32(address, next)
                    .map_err(ExitReason::MemoryFault)?;
                Ok(if !increment && next == 0 { args.rcx } else { 0 })
            },
        );
    }
    registry.register_with_status(
        MODULE,
        "?do_widen@?$ctype@D@std@@MEBADD@Z",
        ServiceStatus::Partial,
        |args, _, _| Ok(args.rdx & 0xff),
    );
    register_ostream_flush(registry, state, Arc::clone(&standard_ostreams));
    register_ostream_write(registry, state, Arc::clone(&standard_ostreams));
    register_ostream_put(registry);
    register_istream_input(registry);
    register_wave9_streams(registry);
    register_wave10_widen(registry);
    register_wave11_streams(registry);
    register_stream_state(registry);
    // x64 ios_base stores its iostate after the vptr and _Stdstr. These
    // accessors inspect only that field; construction remains unsupported.
    for (symbol, mask, raw) in [
        ("?rdstate@ios_base@std@@QEBAHXZ", 0_u32, true),
        ("?good@ios_base@std@@QEBA_NXZ", 0, false),
        ("?eof@ios_base@std@@QEBA_NXZ", 1, false),
        ("?fail@ios_base@std@@QEBA_NXZ", 6, false),
        ("?bad@ios_base@std@@QEBA_NXZ", 4, false),
    ] {
        registry.register_with_status(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, _, memory| {
                let address = args
                    .rcx
                    .checked_add(16)
                    .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
                let state = memory.read_u32(address).map_err(ExitReason::MemoryFault)?;
                Ok(if raw {
                    u64::from(state)
                } else if mask == 0 {
                    u64::from(state == 0)
                } else {
                    u64::from(state & mask != 0)
                })
            },
        );
    }
}

/// Resolve a synthesized guest ostream to its CRT standard file index.
fn standard_ostream_file(streams: &StandardOstreamSlots, object: u64) -> Option<u32> {
    let slots = streams.lock().expect("Microsoft standard ostream objects");
    STANDARD_OSTREAMS
        .into_iter()
        .zip(slots.iter())
        .find_map(|((file, _), address)| (*address == Some(object)).then_some(file))
}

/// Validate and flush one synthesized standard ostream. Writes go through
/// immediately, so the CRT flush has no pending bytes.
fn flush_standard_ostream(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    file: u32,
) -> Result<(), ExitReason> {
    // The state word must still belong to the live object.
    memory
        .read_u32(field(object, 16)?)
        .map_err(ExitReason::MemoryFault)?;
    let file = state.crt_streams().file(memory, file)?;
    let result = state.crt_streams().flush(file)?;
    if result != 0 {
        return Err(LIMIT);
    }
    Ok(())
}

/// Write through a synthesized ostream to its associated CRT stream. A short
/// or failed transfer sets badbit. Oversized requests and exceptions stop.
fn write_standard_ostream(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    file: u32,
    input: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    if count > MAX_STANDARD_OSTREAM_TRANSFER {
        return Err(LIMIT);
    }
    let flags = field(object, 16)?;
    let state_bits = memory.read_u32(flags).map_err(ExitReason::MemoryFault)?;
    let exceptions = memory
        .read_u32(field(object, 20)?)
        .map_err(ExitReason::MemoryFault)?;
    if state_bits & exceptions != 0 {
        return Err(LIMIT);
    }
    if state_bits != 0 || count == 0 {
        return Ok(object);
    }
    let file = state.crt_streams().file(memory, file)?;
    let mut objects = state.objects.lock().expect("guest object state");
    let answer = state
        .crt_streams()
        .write_items(memory, &mut objects, input, 1, count, file)?;
    let written = answer.unwrap_or_default();
    if written != count {
        let next = state_bits | 4;
        memory
            .write_u32(flags, next)
            .map_err(ExitReason::MemoryFault)?;
        if next & exceptions != 0 {
            return Err(LIMIT);
        }
    }
    Ok(object)
}

/// VCRUNTIME exports these same C memory contracts. The existing services
/// retain their guest bounds and fault handling; no host pointers are exposed.
pub(super) fn register_vcruntime_memory(registry: &mut ImportRegistry) {
    for symbol in ["memcpy", "memmove", "memset", "memcmp", "memchr"] {
        registry.alias("vcruntime140.dll", "ucrtbase.dll", symbol);
    }
}

/// Microsoft STL atomic-wait deadline arithmetic, using the same guest clock
/// as GetTickCount64. This does not implement atomic waiting or notification.
pub(super) fn register_atomic_deadlines(
    registry: &mut ImportRegistry,
    state: &Arc<super::ServicesState>,
) {
    const ATOMIC: &str = "msvcp140_atomic_wait.dll";
    let clock = Arc::clone(state);
    registry.register_with_status(
        ATOMIC,
        "__std_atomic_wait_get_deadline",
        ServiceStatus::Partial,
        move |args, _, _| {
            Ok(if args.rcx == u64::MAX {
                u64::MAX
            } else {
                clock.uptime_millis().wrapping_add(args.rcx)
            })
        },
    );
    let clock = Arc::clone(state);
    registry.register_with_status(
        ATOMIC,
        "__std_atomic_wait_get_remaining_timeout",
        ServiceStatus::Partial,
        move |args, _, _| {
            if args.rcx == u64::MAX {
                return Ok(u64::from(u32::MAX));
            }
            Ok(args
                .rcx
                .saturating_sub(clock.uptime_millis())
                .min(864_000_000))
        },
    );
}

const OSTREAM_FLUSH: &str = "?flush@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@XZ";

// Exact signed iostate imports for the narrow stream state surface (#1561).
// The ios layout offsets are relative to the ios_base subobject, which sits
// at offset zero of narrow basic_ios: state at 16, exceptions mask at 20 and
// stream buffer pointer at 72. The public Microsoft STL xiosbase and ios
// headers at the pinned commit define the semantics: ios_base::clear replaces
// the normalized state, ios_base::setstate merges into the current state,
// basic_ios::clear merges badbit for a null buffer before delegating, and the
// exceptions setter re-clears the current state so an intersecting mask
// throws. Throwing is the explicit runtime limit pending ios_base::failure.
const IOS_BASE_CLEAR: &str = "?clear@ios_base@std@@QEAAXH@Z";
const IOS_BASE_CLEAR_RERAISE: &str = "?clear@ios_base@std@@QEAAXH_N@Z";
const IOS_BASE_SETSTATE: &str = "?setstate@ios_base@std@@QEAAXH@Z";
const IOS_BASE_SETSTATE_RERAISE: &str = "?setstate@ios_base@std@@QEAAXH_N@Z";
const IOS_BASE_EXCEPT_GET: &str = "?exceptions@ios_base@std@@QEBAHXZ";
const IOS_BASE_EXCEPT_SET: &str = "?exceptions@ios_base@std@@QEAAXH@Z";
const BASIC_IOS_CLEAR: &str = "?clear@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z";
const BASIC_IOS_SETSTATE: &str = "?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z";

fn field(base: u64, offset: u64) -> Result<u64, ExitReason> {
    base.checked_add(offset)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}

fn stream_virtual(memory: &GuestMemory, buffer: u64, index: u64) -> Result<u64, ExitReason> {
    let table = memory.read_u64(buffer).map_err(ExitReason::MemoryFault)?;
    memory
        .read_u64(field(table, index * 8)?)
        .map_err(ExitReason::MemoryFault)
}

// Equivalent to basic_ios::setstate for the supported non-throwing path.
fn merge_state(memory: &mut GuestMemory, ios: u64, bits: u32) -> Result<(), ExitReason> {
    let address = field(ios, 16)?;
    let current = memory.read_u32(address).map_err(ExitReason::MemoryFault)?;
    let buffer = memory
        .read_u64(field(ios, 72)?)
        .map_err(ExitReason::MemoryFault)?;
    let next = (current | bits | if buffer == 0 { 4 } else { 0 }) & 0x17;
    memory
        .write_u32(address, next)
        .map_err(ExitReason::MemoryFault)?;
    let exceptions = memory
        .read_u32(field(ios, 20)?)
        .map_err(ExitReason::MemoryFault)?;
    if next & exceptions != 0 {
        return Err(LIMIT);
    }
    Ok(())
}

// ios_base::clear replacement: normalize the incoming bits, write them as the
// complete state, then apply the exceptions mask. The reraise distinction is
// invisible here because both throw paths share the explicit limit.
fn replace_state(
    memory: &mut GuestMemory,
    ios: u64,
    bits: u32,
    buffer_badbit: bool,
) -> Result<(), ExitReason> {
    let mut next = bits & 0x17;
    if buffer_badbit {
        let buffer = memory
            .read_u64(field(ios, 72)?)
            .map_err(ExitReason::MemoryFault)?;
        if buffer == 0 {
            next |= 4;
        }
    }
    memory
        .write_u32(field(ios, 16)?, next)
        .map_err(ExitReason::MemoryFault)?;
    let exceptions = memory
        .read_u32(field(ios, 20)?)
        .map_err(ExitReason::MemoryFault)?;
    if next & exceptions != 0 {
        return Err(LIMIT);
    }
    Ok(())
}

fn read_state(memory: &GuestMemory, ios: u64) -> Result<u32, ExitReason> {
    memory
        .read_u32(field(ios, 16)?)
        .map_err(ExitReason::MemoryFault)
}

fn register_stream_state(registry: &mut ImportRegistry) {
    // ios_base::clear replaces; the two-parameter form only adds the reraise
    // request, which shares the explicit limit with the throw path.
    for (sym, merge, buffer_badbit) in [
        (IOS_BASE_CLEAR, false, false),
        (IOS_BASE_CLEAR_RERAISE, false, false),
        (IOS_BASE_SETSTATE, true, false),
        (IOS_BASE_SETSTATE_RERAISE, true, false),
        (BASIC_IOS_CLEAR, false, true),
        (BASIC_IOS_SETSTATE, true, true),
        (
            "?setstate@?$basic_ios@_WU?$char_traits@_W@std@@@std@@QEAAXH_N@Z",
            true,
            true,
        ),
    ] {
        registry.register_with_status(
            MODULE,
            sym,
            ServiceStatus::Partial,
            move |args, _, memory| {
                let ios = args.rcx;
                let bits = args.rdx as u32;
                let next = if merge {
                    read_state(memory, ios)? | bits
                } else {
                    bits
                };
                replace_state(memory, ios, next, buffer_badbit)?;
                Ok(0)
            },
        );
    }
    registry.register_with_status(
        MODULE,
        IOS_BASE_EXCEPT_GET,
        ServiceStatus::Partial,
        move |args, _, memory| {
            memory
                .read_u32(field(args.rcx, 20)?)
                .map(u64::from)
                .map_err(ExitReason::MemoryFault)
        },
    );
    registry.register_with_status(
        MODULE,
        IOS_BASE_EXCEPT_SET,
        ServiceStatus::Partial,
        move |args, _, memory| {
            let ios = args.rcx;
            memory
                .write_u32(field(ios, 20)?, args.rdx as u32 & 0x17)
                .map_err(ExitReason::MemoryFault)?;
            let current = read_state(memory, ios)?;
            replace_state(memory, ios, current, false)?;
            Ok(0)
        },
    );
}

enum FlushPhase {
    Locked,
    Synced,
    Unlocked,
}
struct FlushTask {
    stream: u64,
    ios: u64,
    buffer: u64,
    phase: FlushPhase,
}
impl FlushTask {
    fn unlock(&mut self, memory: &GuestMemory) -> Result<CallbackStep, ExitReason> {
        let buffer = memory
            .read_u64(field(self.ios, 72)?)
            .map_err(ExitReason::MemoryFault)?;
        if buffer == 0 {
            return Ok(CallbackStep::Return(self.stream));
        }
        self.phase = FlushPhase::Unlocked;
        Ok(CallbackStep::Call {
            entry: stream_virtual(memory, buffer, 2)?,
            args: [buffer, 0, 0, 0],
        })
    }
}
impl CallbackTask for FlushTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        match self.phase {
            FlushPhase::Locked => {
                let state = memory
                    .read_u32(field(self.ios, 16)?)
                    .map_err(ExitReason::MemoryFault)?;
                let tie = memory
                    .read_u64(field(self.ios, 80)?)
                    .map_err(ExitReason::MemoryFault)?;
                let flags = memory
                    .read_u32(field(self.ios, 24)?)
                    .map_err(ExitReason::MemoryFault)?;
                if (state == 0 && tie != 0 && tie != self.stream) || flags & 2 != 0 {
                    return Err(LIMIT);
                }
                if state == 0 {
                    self.phase = FlushPhase::Synced;
                    Ok(CallbackStep::Call {
                        entry: stream_virtual(memory, self.buffer, 13)?,
                        args: [self.buffer, 0, 0, 0],
                    })
                } else {
                    self.unlock(memory)
                }
            }
            FlushPhase::Synced => {
                merge_state(
                    memory,
                    self.ios,
                    if result as u32 == u32::MAX { 4 } else { 0 },
                )?;
                let state = memory
                    .read_u32(field(self.ios, 16)?)
                    .map_err(ExitReason::MemoryFault)?;
                let flags = memory
                    .read_u32(field(self.ios, 24)?)
                    .map_err(ExitReason::MemoryFault)?;
                if state == 0 && flags & 2 != 0 {
                    return Err(LIMIT);
                }
                self.unlock(memory)
            }
            FlushPhase::Unlocked => Ok(CallbackStep::Return(self.stream)),
        }
    }
}

fn register_ostream_flush(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    streams: Arc<StandardOstreamSlots>,
) {
    for symbol in [
        OSTREAM_FLUSH,
        "?flush@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAAEAV12@XZ",
    ] {
        let state = Arc::clone(state);
        let streams = Arc::clone(&streams);
        registry.register_callback_task(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, _, memory, _| {
                let stream = args.rcx;
                if let Some(file) = standard_ostream_file(&streams, stream) {
                    flush_standard_ostream(&state, memory, stream, file)?;
                    return Ok(CallbackStart::Return(stream));
                }
                let vbtable = memory.read_u64(stream).map_err(ExitReason::MemoryFault)?;
                let displacement = memory
                    .read_u32(field(vbtable, 4)?)
                    .map_err(ExitReason::MemoryFault)? as i32;
                let ios = stream
                    .checked_add_signed(i64::from(displacement))
                    .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
                let buffer = memory
                    .read_u64(field(ios, 72)?)
                    .map_err(ExitReason::MemoryFault)?;
                if buffer == 0 {
                    return Ok(CallbackStart::Return(stream));
                }
                let tie = memory
                    .read_u64(field(ios, 80)?)
                    .map_err(ExitReason::MemoryFault)?;
                let flags = memory
                    .read_u32(field(ios, 24)?)
                    .map_err(ExitReason::MemoryFault)?;
                // Flushing another tied stream and unit-buffered sentry teardown need
                // additional nested flush/exception semantics; stop explicitly.
                if (tie != 0 && tie != stream) || flags & 2 != 0 {
                    return Err(LIMIT);
                }
                let entry = stream_virtual(memory, buffer, 1)?;
                Ok(CallbackStart::Call {
                    task: Box::new(FlushTask {
                        stream,
                        ios,
                        buffer,
                        phase: FlushPhase::Locked,
                    }),
                    entry,
                    args: [buffer, 0, 0, 0],
                })
            },
        );
    }
}

const OSTREAM_WRITE: &str =
    "?write@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEBD_J@Z";
enum WritePhase {
    Locked,
    Written,
    Unlocked,
    FlushLocked,
    FlushSynced,
    FlushUnlocked,
}
struct WriteTask {
    stream: u64,
    ios: u64,
    input: u64,
    count: u64,
    phase: WritePhase,
}
impl WriteTask {
    fn finish(&mut self, memory: &mut GuestMemory, bad: bool) -> Result<CallbackStep, ExitReason> {
        merge_state(memory, self.ios, if bad { 4 } else { 0 })?;
        let buffer = memory
            .read_u64(field(self.ios, 72)?)
            .map_err(ExitReason::MemoryFault)?;
        if buffer == 0 {
            return Ok(CallbackStep::Return(self.stream));
        }
        self.phase = WritePhase::Unlocked;
        Ok(CallbackStep::Call {
            entry: stream_virtual(memory, buffer, 2)?,
            args: [buffer, 0, 0, 0],
        })
    }
    fn after_unlock(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        // The sentry teardown has unlocked the buffer. When the stream is
        // unit-buffered and still good, the documented output-function epilogue
        // flushes the buffer: lock, sync through the virtual table, unlock.
        let state = memory
            .read_u32(field(self.ios, 16)?)
            .map_err(ExitReason::MemoryFault)?;
        let flags = memory
            .read_u32(field(self.ios, 24)?)
            .map_err(ExitReason::MemoryFault)?;
        if state != 0 || flags & 2 == 0 {
            return Ok(CallbackStep::Return(self.stream));
        }
        let buffer = memory
            .read_u64(field(self.ios, 72)?)
            .map_err(ExitReason::MemoryFault)?;
        if buffer == 0 {
            return Ok(CallbackStep::Return(self.stream));
        }
        self.phase = WritePhase::FlushLocked;
        Ok(CallbackStep::Call {
            entry: stream_virtual(memory, buffer, 1)?,
            args: [buffer, 0, 0, 0],
        })
    }
    fn after_lock(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        let state = memory
            .read_u32(field(self.ios, 16)?)
            .map_err(ExitReason::MemoryFault)?;
        let tie = memory
            .read_u64(field(self.ios, 80)?)
            .map_err(ExitReason::MemoryFault)?;
        if state == 0 && tie != 0 && tie != self.stream {
            return Err(LIMIT);
        }
        if state != 0 {
            return self.finish(memory, true);
        }
        if (self.count as i64) <= 0 {
            return self.finish(memory, false);
        }
        let buffer = memory
            .read_u64(field(self.ios, 72)?)
            .map_err(ExitReason::MemoryFault)?;
        self.phase = WritePhase::Written;
        Ok(CallbackStep::Call {
            entry: stream_virtual(memory, buffer, 9)?,
            args: [buffer, self.input, self.count, 0],
        })
    }
}
impl CallbackTask for WriteTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        match self.phase {
            WritePhase::Locked => self.after_lock(memory),
            WritePhase::Written => self.finish(memory, result != self.count),
            WritePhase::Unlocked => self.after_unlock(memory),
            WritePhase::FlushLocked => {
                let buffer = memory
                    .read_u64(field(self.ios, 72)?)
                    .map_err(ExitReason::MemoryFault)?;
                self.phase = WritePhase::FlushSynced;
                Ok(CallbackStep::Call {
                    entry: stream_virtual(memory, buffer, 13)?,
                    args: [buffer, 0, 0, 0],
                })
            }
            WritePhase::FlushSynced => {
                merge_state(
                    memory,
                    self.ios,
                    if result as u32 == u32::MAX { 4 } else { 0 },
                )?;
                let buffer = memory
                    .read_u64(field(self.ios, 72)?)
                    .map_err(ExitReason::MemoryFault)?;
                self.phase = WritePhase::FlushUnlocked;
                Ok(CallbackStep::Call {
                    entry: stream_virtual(memory, buffer, 2)?,
                    args: [buffer, 0, 0, 0],
                })
            }
            WritePhase::FlushUnlocked => Ok(CallbackStep::Return(self.stream)),
        }
    }
}

// ----- Narrow basic_istream input characters (#1500) -----
//
// Standalone narrow basic_istream layout: vbtable at 0, `_Chcount` at 8, the
// virtual basic_ios subobject at 16. The extraction services lock the buffer,
// zero `_Chcount`, peek through `sgetc` semantics before consuming, merge the
// documented state bits and unlock. Tied-stream flushing and throwing
// exception masks are explicit boundaries, matching the output path.
const ISTREAM_GCOUNTER: u64 = 8;
const EOFBIT: u32 = 1;
const FAILBIT: u32 = 2;

#[derive(PartialEq, Clone, Copy)]
enum InputMode {
    Peek,
    GetInt,
    GetRef,
}

#[derive(PartialEq)]
enum InputPhase {
    Locked,
    Peeked,
    Consumed,
    Unlocked,
}

struct InputCharTask {
    stream: u64,
    ios: u64,
    buffer: u64,
    mode: InputMode,
    target: u64,
    meta: u32,
    phase: InputPhase,
}

impl InputCharTask {
    fn unlock(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        self.phase = InputPhase::Unlocked;
        Ok(CallbackStep::Call {
            entry: stream_virtual(memory, self.buffer, 2)?,
            args: [self.buffer, 0, 0, 0],
        })
    }

    fn finish(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        if self.mode == InputMode::GetRef && self.meta != u32::MAX {
            memory
                .write_bytes(self.target, &[self.meta as u8])
                .map_err(ExitReason::MemoryFault)?;
        }
        let value = if self.mode == InputMode::GetRef {
            self.stream
        } else {
            u64::from(self.meta)
        };
        Ok(CallbackStep::Return(value))
    }

    fn after_lock(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        let state = memory
            .read_u32(field(self.ios, 16)?)
            .map_err(ExitReason::MemoryFault)?;
        // The sentry writes `_Chcount = 0` before any extraction attempt.
        memory
            .write_u64(field(self.stream, ISTREAM_GCOUNTER)?, 0)
            .map_err(ExitReason::MemoryFault)?;
        if state != 0 {
            // Sentry false: nothing is extracted, no state is merged.
            self.meta = u32::MAX;
            return self.unlock(memory);
        }
        let (cursor, count) = super::msvc_streambuf::get_area(memory, self.buffer)?;
        if cursor != 0 && count > 0 {
            let byte = memory.read_u8(cursor).map_err(ExitReason::MemoryFault)?;
            return self.after_peek(memory, u64::from(byte));
        }
        self.phase = InputPhase::Peeked;
        Ok(CallbackStep::Call {
            entry: stream_virtual(memory, self.buffer, 6)?,
            args: [self.buffer, 0, 0, 0],
        })
    }

    fn after_peek(
        &mut self,
        memory: &mut GuestMemory,
        meta: u64,
    ) -> Result<CallbackStep, ExitReason> {
        self.meta = meta as u32;
        if self.meta == u32::MAX {
            // EOF: peek merges eofbit only; get merges eofbit|failbit.
            let bits = if self.mode == InputMode::Peek {
                EOFBIT
            } else {
                EOFBIT | FAILBIT
            };
            merge_state(memory, self.ios, bits)?;
            return self.unlock(memory);
        }
        if self.mode == InputMode::Peek {
            // peek never consumes.
            return self.unlock(memory);
        }
        // get consumes what it peeked: sbumpc semantics, answer unchecked.
        let (cursor, count) = super::msvc_streambuf::get_area(memory, self.buffer)?;
        memory
            .write_u64(field(self.stream, ISTREAM_GCOUNTER)?, 1)
            .map_err(ExitReason::MemoryFault)?;
        if cursor != 0 && count > 0 {
            super::msvc_streambuf::get_area_commit(memory, self.buffer)?;
            return self.unlock(memory);
        }
        self.phase = InputPhase::Consumed;
        Ok(CallbackStep::Call {
            entry: stream_virtual(memory, self.buffer, 7)?,
            args: [self.buffer, 0, 0, 0],
        })
    }
}

impl CallbackTask for InputCharTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        match self.phase {
            InputPhase::Locked => self.after_lock(memory),
            InputPhase::Peeked => self.after_peek(memory, result),
            InputPhase::Consumed => self.unlock(memory),
            InputPhase::Unlocked => self.finish(memory),
        }
    }
}

const ISTREAM_PEEK: &str = "?peek@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAHXZ";
const ISTREAM_GET_INT: &str = "?get@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAHXZ";
const ISTREAM_GET_REF: &str = "?get@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@AEAD@Z";

fn register_istream_input(registry: &mut ImportRegistry) {
    for (sym, mode) in [
        (ISTREAM_PEEK, InputMode::Peek),
        (ISTREAM_GET_INT, InputMode::GetInt),
        (ISTREAM_GET_REF, InputMode::GetRef),
    ] {
        registry.register_callback_task(
            MODULE,
            sym,
            ServiceStatus::Partial,
            move |args, _, memory, _| {
                let stream = args.rcx;
                let vbtable = memory.read_u64(stream).map_err(ExitReason::MemoryFault)?;
                let displacement = memory
                    .read_u32(field(vbtable, 4)?)
                    .map_err(ExitReason::MemoryFault)? as i32;
                let ios = stream
                    .checked_add_signed(i64::from(displacement))
                    .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
                let buffer = memory
                    .read_u64(field(ios, 72)?)
                    .map_err(ExitReason::MemoryFault)?;
                let tie = memory
                    .read_u64(field(ios, 80)?)
                    .map_err(ExitReason::MemoryFault)?;
                let exceptions = memory
                    .read_u32(field(ios, 20)?)
                    .map_err(ExitReason::MemoryFault)?;
                if tie != 0 || exceptions != 0 {
                    return Err(LIMIT);
                }
                if buffer == 0 {
                    // No buffer to read: the documented end-of-file state.
                    memory
                        .write_u64(field(stream, ISTREAM_GCOUNTER)?, 0)
                        .map_err(ExitReason::MemoryFault)?;
                    merge_state(memory, ios, EOFBIT | FAILBIT)?;
                    let value = if mode == InputMode::GetRef {
                        stream
                    } else {
                        u64::from(u32::MAX)
                    };
                    return Ok(CallbackStart::Return(value));
                }
                let mut task = InputCharTask {
                    stream,
                    ios,
                    buffer,
                    mode,
                    target: args.rdx,
                    meta: 0,
                    phase: InputPhase::Locked,
                };
                task.phase = InputPhase::Locked;
                Ok(CallbackStart::Call {
                    task: Box::new(task),
                    entry: stream_virtual(memory, buffer, 1)?,
                    args: [buffer, 0, 0, 0],
                })
            },
        );
    }
}

// Offsets inside the narrow ios_base object used by the put path. Width and
// the fill character live in the basic_ios-derived portion.
const IOS_WIDTH: u64 = 40;
const IOS_FILL: u64 = 88;
// Widths beyond this bound are a documented explicit boundary: they would
// expand into megabytes of fill characters no conforming stream produces in
// the tested corpus.
const PUT_WIDTH_CAP: i64 = 4096;

#[derive(PartialEq)]
enum PutPhase {
    Locked,
    Writing,
    Unlocked,
    Synced,
}

/// The documented narrow `basic_ostream::put`: construct the sentry by
/// locking the stream buffer, write the character with the documented width
/// padding through the put area or the virtual `overflow`, reset the width,
/// unlock, and run the `unitbuf` flush through `sync`. Overflow answering EOF
/// merges `badbit`. Tied streams and exception masks are explicit boundaries.
struct PutTask {
    stream: u64,
    ios: u64,
    buffer: u64,
    plan: Vec<u8>,
    pos: usize,
    phase: PutPhase,
}

impl PutTask {
    fn after_lock(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        let state = memory
            .read_u32(field(self.ios, 16)?)
            .map_err(ExitReason::MemoryFault)?;
        if state != 0 {
            // The sentry evaluates false: nothing is written and failbit is merged.
            merge_state(memory, self.ios, 2)?;
            self.phase = PutPhase::Unlocked;
            return Ok(CallbackStep::Call {
                entry: stream_virtual(memory, self.buffer, 2)?,
                args: [self.buffer, 0, 0, 0],
            });
        }
        self.phase = PutPhase::Writing;
        self.pos = 0;
        self.write_next(memory)
    }

    /// Write the next planned character directly into the put area, or hand
    /// control to the guest overflow override when the area is full.
    fn write_next(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        while self.pos < self.plan.len() {
            let ch = self.plan[self.pos];
            let (cursor, count) = super::msvc_streambuf::put_area(memory, self.buffer)?;
            if cursor != 0 && count > 0 {
                super::msvc_streambuf::put_area_commit(memory, self.buffer, ch)?;
                self.pos += 1;
                continue;
            }
            return Ok(CallbackStep::Call {
                entry: stream_virtual(memory, self.buffer, 3)?,
                args: [self.buffer, u64::from(ch), 0, 0],
            });
        }
        self.finish_write(memory)
    }

    fn finish_write(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        // Formatted output resets the width after the insertion.
        memory
            .write_u64(field(self.ios, IOS_WIDTH)?, 0)
            .map_err(ExitReason::MemoryFault)?;
        self.phase = PutPhase::Unlocked;
        Ok(CallbackStep::Call {
            entry: stream_virtual(memory, self.buffer, 2)?,
            args: [self.buffer, 0, 0, 0],
        })
    }

    fn after_unlock(&mut self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        let flags = memory
            .read_u32(field(self.ios, 24)?)
            .map_err(ExitReason::MemoryFault)?;
        let state = memory
            .read_u32(field(self.ios, 16)?)
            .map_err(ExitReason::MemoryFault)?;
        if state == 0 && flags & 2 != 0 {
            // osfx: unitbuf flushes through the virtual sync after every insertion.
            self.phase = PutPhase::Synced;
            return Ok(CallbackStep::Call {
                entry: stream_virtual(memory, self.buffer, 13)?,
                args: [self.buffer, 0, 0, 0],
            });
        }
        Ok(CallbackStep::Return(self.stream))
    }
}

impl CallbackTask for PutTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        match self.phase {
            PutPhase::Locked => self.after_lock(memory),
            PutPhase::Writing => {
                if result as u32 as i32 == -1 {
                    // overflow answered EOF: the insertion fails with badbit.
                    merge_state(memory, self.ios, 4)?;
                    return self.finish_write(memory);
                }
                self.pos += 1;
                self.write_next(memory)
            }
            PutPhase::Unlocked => self.after_unlock(memory),
            PutPhase::Synced => Ok(CallbackStep::Return(self.stream)),
        }
    }
}

const OSTREAM_PUT: &str = "?put@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@D@Z";

fn register_ostream_put(registry: &mut ImportRegistry) {
    registry.register_callback_task(
        MODULE,
        OSTREAM_PUT,
        ServiceStatus::Partial,
        move |args, _, memory, _| {
            let stream = args.rcx;
            let vbtable = memory.read_u64(stream).map_err(ExitReason::MemoryFault)?;
            let displacement = memory
                .read_u32(field(vbtable, 4)?)
                .map_err(ExitReason::MemoryFault)? as i32;
            let ios = stream
                .checked_add_signed(i64::from(displacement))
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            let buffer = memory
                .read_u64(field(ios, 72)?)
                .map_err(ExitReason::MemoryFault)?;
            if buffer == 0 {
                // No buffer: the sentry fails immediately, failbit is merged.
                merge_state(memory, ios, 2)?;
                return Ok(CallbackStart::Return(stream));
            }
            let tie = memory
                .read_u64(field(ios, 80)?)
                .map_err(ExitReason::MemoryFault)?;
            let exceptions = memory
                .read_u32(field(ios, 20)?)
                .map_err(ExitReason::MemoryFault)?;
            if tie != 0 || exceptions != 0 {
                return Err(LIMIT);
            }
            let width = memory
                .read_u64(field(ios, IOS_WIDTH)?)
                .map_err(ExitReason::MemoryFault)? as i64;
            if width > PUT_WIDTH_CAP {
                return Err(LIMIT);
            }
            let flags = memory
                .read_u32(field(ios, 24)?)
                .map_err(ExitReason::MemoryFault)?;
            let fill = memory
                .read_u16(field(ios, IOS_FILL)?)
                .map_err(ExitReason::MemoryFault)? as u8;
            let ch = args.rdx as u8;
            let pads = if width > 1 { (width - 1) as usize } else { 0 };
            let mut plan = Vec::with_capacity(pads + 1);
            if flags & 0x40 != 0 {
                // left-adjusted: the character precedes the fill padding.
                plan.push(ch);
                plan.extend(std::iter::repeat_n(fill, pads));
            } else {
                plan.extend(std::iter::repeat_n(fill, pads));
                plan.push(ch);
            }
            let mut task = PutTask {
                stream,
                ios,
                buffer,
                plan,
                pos: 0,
                phase: PutPhase::Locked,
            };
            task.phase = PutPhase::Locked;
            Ok(CallbackStart::Call {
                task: Box::new(task),
                entry: stream_virtual(memory, buffer, 1)?,
                args: [buffer, 0, 0, 0],
            })
        },
    );
}

fn register_ostream_write(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    streams: Arc<StandardOstreamSlots>,
) {
    let state = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        OSTREAM_WRITE,
        ServiceStatus::Partial,
        move |args, _, memory, _| {
            let stream = args.rcx;
            if let Some(file) = standard_ostream_file(&streams, stream) {
                let object =
                    write_standard_ostream(&state, memory, stream, file, args.rdx, args.r8)?;
                return Ok(CallbackStart::Return(object));
            }
            let vbtable = memory.read_u64(stream).map_err(ExitReason::MemoryFault)?;
            let displacement = memory
                .read_u32(field(vbtable, 4)?)
                .map_err(ExitReason::MemoryFault)? as i32;
            let ios = stream
                .checked_add_signed(i64::from(displacement))
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            let buffer = memory
                .read_u64(field(ios, 72)?)
                .map_err(ExitReason::MemoryFault)?;
            let mut task = WriteTask {
                stream,
                ios,
                input: args.rdx,
                count: args.r8,
                phase: WritePhase::Locked,
            };
            let step = if buffer == 0 {
                task.after_lock(memory)?
            } else {
                CallbackStep::Call {
                    entry: stream_virtual(memory, buffer, 1)?,
                    args: [buffer, 0, 0, 0],
                }
            };
            Ok(match step {
                CallbackStep::Return(value) => CallbackStart::Return(value),
                CallbackStep::Call { entry, args } => CallbackStart::Call {
                    task: Box::new(task),
                    entry,
                    args,
                },
            })
        },
    );
}

/// Expose the standard UCRT streams' live, unbuffered pointer fields. Opened
/// file streams still use a different representation and stop explicitly.
///
/// `_get_stream_buffer_pointers`: the documented out-pointer triple for a
/// standard stream, with the null-file errno answer exactly as the
/// handwritten body did.
pub(super) fn get_stream_buffer_pointers_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    file: u64,
    out_a: u64,
    out_b: u64,
    out_c: u64,
) -> Result<u64, ExitReason> {
    if file == 0 {
        super::crt::set_errno(memory, teb, super::crt::EINVAL)?;
        return Ok(u64::from(super::crt::EINVAL));
    }
    let fields = state.crt_streams().standard_buffer_fields(file)?;
    for (out, value) in [out_a, out_b, out_c].into_iter().zip(fields) {
        if out != 0 {
            memory
                .write_u64(out, value)
                .map_err(ExitReason::MemoryFault)?;
        }
    }
    Ok(0)
}

// ---- typed implementations, one per catalog handler ----

/// The lazy initialization-count cell, allocated on first use exactly as
/// the handwritten providers allocated it.
fn init_count_cell(state: &ServicesState, memory: &mut GuestMemory) -> Result<u64, ExitReason> {
    let mut guard = state
        .ios_init_count
        .lock()
        .expect("MSVC initialization count");
    count_address(&mut guard, memory)
}

/// `?_Init_cnt@Init@ios_base@std@@0HA` data provider: the count cell's address.
pub(super) fn init_cnt_data(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
) -> Result<u64, MemoryError> {
    init_count_cell(state, memory).map_err(|_| MemoryError::UnmappedAddress(0))
}

/// `_Init_cnt_func`: the count cell's address through the function form.
pub(super) fn init_cnt_func_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    init_count_cell(state, memory)
}

/// The standard ostream object provider: a lazy zero-filled cell per stream,
/// shared with the still-handwritten flush and write operations through the
/// one slots array the services state carries.
pub(super) fn standard_ostream_data(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    index: usize,
) -> Result<u64, MemoryError> {
    {
        let slots = state
            .msvc_standard_ostreams
            .lock()
            .expect("Microsoft standard ostream objects");
        if let Some(address) = slots[index] {
            return Ok(address);
        }
    }
    let address = memory.map_heap_allocation(PROCESS_HEAP, STANDARD_OSTREAM_BYTES)?;
    for offset in (0..STANDARD_OSTREAM_BYTES as u64).step_by(8) {
        memory.write_u64(address + offset, 0)?;
    }
    state
        .msvc_standard_ostreams
        .lock()
        .expect("Microsoft standard ostream objects")[index] = Some(address);
    Ok(address)
}

/// cout's object cell.
pub(super) fn cout_data(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
) -> Result<u64, MemoryError> {
    standard_ostream_data(state, memory, 0)
}

/// clog's object cell.
pub(super) fn clog_data(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
) -> Result<u64, MemoryError> {
    standard_ostream_data(state, memory, 1)
}

/// Init constructors, both spellings: increment the initialization count,
/// a negative count meaning the first construction exactly as documented.
pub(super) fn init_ctor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    public: bool,
) -> Result<u64, ExitReason> {
    let address = init_count_cell(state, memory)?;
    let old = memory.read_u32(address).map_err(ExitReason::MemoryFault)? as i32;
    let new = if old < 0 {
        1
    } else {
        old.checked_add(1).ok_or(LIMIT)?
    };
    memory
        .write_u32(address, new as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(if public { object } else { 0 })
}

/// The public constructor form, answering the object.
pub(super) fn init_public_ctor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    init_ctor_typed(state, memory, object, true)
}

/// The static constructor form.
pub(super) fn init_static_ctor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    init_ctor_typed(state, memory, object, false)
}

/// Init destructors, both spellings: decrement the count, flushing clog
/// before cout exactly as the Microsoft STL does in the last destruction.
pub(super) fn init_dtor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let address = init_count_cell(state, memory)?;
    let old = memory.read_u32(address).map_err(ExitReason::MemoryFault)? as i32;
    let new = old.checked_sub(1).ok_or(LIMIT)?;
    memory
        .write_u32(address, new as u32)
        .map_err(ExitReason::MemoryFault)?;
    if new == 0 {
        let slots = *state
            .msvc_standard_ostreams
            .lock()
            .expect("Microsoft standard ostream objects");
        for ((file, _), object) in STANDARD_OSTREAMS.into_iter().zip(slots).rev() {
            if let Some(object) = object {
                flush_standard_ostream(state, memory, object, file)?;
            }
        }
    }
    Ok(0)
}

// Wave 9: bounded Microsoft x64 stream/facet wrappers. Guest virtual methods
// perform actual I/O; no host-side stream or fabricated successful transfer.
fn wave9_ios(memory: &GuestMemory, stream: u64) -> Result<u64, ExitReason> {
    let table = memory.read_u64(stream).map_err(ExitReason::MemoryFault)?;
    let offset = memory
        .read_u32(field(table, 4)?)
        .map_err(ExitReason::MemoryFault)? as i32;
    stream
        .checked_add_signed(i64::from(offset))
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}

struct Wave9Sync {
    ios: u64,
}
impl CallbackTask for Wave9Sync {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if result as u32 == u32::MAX {
            merge_state(memory, self.ios, 4)?;
        }
        Ok(CallbackStep::Return(0))
    }
}

struct Wave9FacetBool;
impl CallbackTask for Wave9FacetBool {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        _: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        Ok(CallbackStep::Return(u64::from(result as u8 != 0)))
    }
}

struct Wave9Read {
    stream: u64,
    ios: u64,
    buffer: u64,
    target: u64,
    count: u64,
    phase: u8,
}
impl Wave9Read {
    fn unlock(&mut self, memory: &GuestMemory) -> Result<CallbackStep, ExitReason> {
        self.phase = 2;
        Ok(CallbackStep::Call {
            entry: stream_virtual(memory, self.buffer, 2)?,
            args: [self.buffer, 0, 0, 0],
        })
    }
}
impl CallbackTask for Wave9Read {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        match self.phase {
            0 => {
                if read_state(memory, self.ios)? != 0 {
                    merge_state(memory, self.ios, 2)?;
                    return self.unlock(memory);
                }
                if self.count == 0 {
                    return self.unlock(memory);
                }
                self.phase = 1;
                Ok(CallbackStep::Call {
                    entry: stream_virtual(memory, self.buffer, 8)?,
                    args: [self.buffer, self.target, self.count, 0],
                })
            }
            1 => {
                if result > self.count {
                    return Err(LIMIT);
                }
                memory
                    .write_u64(field(self.stream, 8)?, result)
                    .map_err(ExitReason::MemoryFault)?;
                if result != self.count {
                    merge_state(memory, self.ios, 3)?;
                }
                self.unlock(memory)
            }
            2 => Ok(CallbackStep::Return(self.stream)),
            _ => Err(LIMIT),
        }
    }
}

fn register_wave9_streams(registry: &mut ImportRegistry) {
    // _Osfx is the unitbuf epilogue, not a second sentry or flush operation.
    // The caller owns any stream-buffer lock. Exception propagation through
    // callbacks is not modeled; throwing masks are explicit boundaries.
    for symbol in [
        "?_Osfx@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ",
        "?_Osfx@?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAXXZ",
    ] {
        registry.register_callback_task(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            |args, _, memory, _| {
                let ios = wave9_ios(memory, args.rcx)?;
                let flags = memory
                    .read_u32(field(ios, 24)?)
                    .map_err(ExitReason::MemoryFault)?;
                if read_state(memory, ios)? != 0 || flags & 2 == 0 {
                    return Ok(CallbackStart::Return(0));
                }
                let mask = memory
                    .read_u32(field(ios, 20)?)
                    .map_err(ExitReason::MemoryFault)?;
                let buffer = memory
                    .read_u64(field(ios, 72)?)
                    .map_err(ExitReason::MemoryFault)?;
                if mask != 0 || buffer == 0 {
                    return Err(LIMIT);
                }
                Ok(CallbackStart::Call {
                    task: Box::new(Wave9Sync { ios }),
                    entry: stream_virtual(memory, buffer, 13)?,
                    args: [buffer, 0, 0, 0],
                })
            },
        );
    }
    // The input sentry prefix without tie flushing or locale whitespace
    // classification. Noskip and skipws-disabled callers are supported.
    registry.register_with_status(
        MODULE,
        "?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z",
        ServiceStatus::Partial,
        |args, _, memory| {
            let ios = wave9_ios(memory, args.rcx)?;
            let mask = memory
                .read_u32(field(ios, 20)?)
                .map_err(ExitReason::MemoryFault)?;
            if mask != 0 {
                return Err(LIMIT);
            }
            if read_state(memory, ios)? != 0 {
                merge_state(memory, ios, 2)?;
                return Ok(0);
            }
            let flags = memory
                .read_u32(field(ios, 24)?)
                .map_err(ExitReason::MemoryFault)?;
            let tie = memory
                .read_u64(field(ios, 80)?)
                .map_err(ExitReason::MemoryFault)?;
            let buffer = memory
                .read_u64(field(ios, 72)?)
                .map_err(ExitReason::MemoryFault)?;
            if tie != 0 || buffer == 0 || (args.rdx as u8 == 0 && flags & 1 != 0) {
                return Err(LIMIT);
            }
            Ok(1)
        },
    );
    // basic_istream::read uses the guest xsgetn virtual method. Maintain
    // gcount and EOF/fail bits, and balance the sentry's lock on normal paths.
    registry.register_callback_task(
        MODULE,
        "?read@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEAD_J@Z",
        ServiceStatus::Partial,
        |args, _, memory, _| {
            let stream = args.rcx;
            let ios = wave9_ios(memory, stream)?;
            let buffer = memory
                .read_u64(field(ios, 72)?)
                .map_err(ExitReason::MemoryFault)?;
            let tie = memory
                .read_u64(field(ios, 80)?)
                .map_err(ExitReason::MemoryFault)?;
            let mask = memory
                .read_u32(field(ios, 20)?)
                .map_err(ExitReason::MemoryFault)?;
            if tie != 0 || mask != 0 || args.r8 > (1 << 20) {
                return Err(LIMIT);
            }
            if read_state(memory, ios)? == 0 && buffer != 0 && args.r8 != 0 {
                memory
                    .validate_access(args.rdx, args.r8 as usize, "write")
                    .map_err(ExitReason::MemoryFault)?;
            }
            memory
                .write_u64(field(stream, 8)?, 0)
                .map_err(ExitReason::MemoryFault)?;
            if buffer == 0 {
                merge_state(memory, ios, 2)?;
                return Ok(CallbackStart::Return(stream));
            }
            Ok(CallbackStart::Call {
                task: Box::new(Wave9Read {
                    stream,
                    ios,
                    buffer,
                    target: args.rdx,
                    count: args.r8,
                    phase: 0,
                }),
                entry: stream_virtual(memory, buffer, 1)?,
                args: [buffer, 0, 0, 0],
            })
        },
    );
    // codecvt_base has the three inherited facet slots (deleting destructor,
    // Incref, Decref); its first new virtual method is do_always_noconv.
    // Preserve overrides by calling the guest instead of returning a constant.
    registry.register_callback_task(
        MODULE,
        "?always_noconv@codecvt_base@std@@QEBA_NXZ",
        ServiceStatus::Partial,
        |args, _, memory, _| {
            Ok(CallbackStart::Call {
                task: Box::new(Wave9FacetBool),
                entry: stream_virtual(memory, args.rcx, 3)?,
                args: [args.rcx, 0, 0, 0],
            })
        },
    );
}

// MSVC ctype<wchar_t>: three inherited facet entries, followed by eight
// classification/case conversion virtuals. Single-character do_widen is slot
// 11. Dispatch to the guest, retaining its own locale behavior.
struct Wave10Widen;
impl CallbackTask for Wave10Widen {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        _: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        Ok(CallbackStep::Return(u64::from(result as u16)))
    }
}
fn register_wave10_widen(registry: &mut ImportRegistry) {
    registry.register_callback_task(
        MODULE,
        "?widen@?$ctype@_W@std@@QEBA_WD@Z",
        ServiceStatus::Partial,
        |args, _, memory, _| {
            Ok(CallbackStart::Call {
                task: Box::new(Wave10Widen),
                entry: stream_virtual(memory, args.rcx, 11)?,
                args: [args.rcx, args.rdx & 0xff, 0, 0],
            })
        },
    );
}

// Wave 11: forward codecvt public methods to the guest's virtual methods.
// They have identical Win64 argument layouts, including stack arguments.
// A tail dispatch keeps the caller's return address and all argument slots.
fn wave11_facet_tail(
    args: &crate::imports::Win64Args,
    cpu: &mut crate::cpu::CpuState,
    memory: &mut GuestMemory,
    slot: u64,
) -> Result<(), ExitReason> {
    let target = stream_virtual(memory, args.rcx, slot)?;
    if target == 0 || target == cpu.rip {
        return Err(LIMIT);
    }
    cpu.rip = target;
    Ok(())
}

// The public fpos<mbstate_t> result has two 64-bit offsets followed by state.
// The returned streamoff is the sum of the two offsets.
fn wave11_failed_position(memory: &mut GuestMemory, result: u64) -> Result<(), ExitReason> {
    memory
        .validate_access(result, 24, "write")
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(result, u64::MAX)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(field(result, 8)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(field(result, 16)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(())
}

struct Wave11Position {
    stream: u64,
    ios: u64,
    buffer: u64,
    result: u64,
    position_copy: u64,
    offset: u64,
    way: u64,
    which: u64,
    scratch: u64,
    tell: bool,
    phase: u8,
    failed: bool,
}
impl CallbackTask for Wave11Position {
    fn resume(
        &mut self,
        value: u64,
        _: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        match self.phase {
            0 => {
                self.phase = 1;
                if self.position_copy != 0 {
                    Ok(CallbackStep::Call {
                        entry: stream_virtual(memory, self.buffer, 11)?,
                        args: [self.buffer, self.result, self.position_copy, self.which],
                    })
                } else {
                    // The callback task's scratch begins at RSP+40, the
                    // Win64 fifth argument slot. Populate it after locking,
                    // immediately before dispatching seekoff.
                    memory
                        .write_u64(self.scratch, self.which)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(CallbackStep::Call {
                        entry: stream_virtual(memory, self.buffer, 10)?,
                        args: [self.buffer, self.result, self.offset, self.way],
                    })
                }
            }
            1 => {
                if value != self.result {
                    return Err(LIMIT);
                }
                let a = memory
                    .read_u64(self.result)
                    .map_err(ExitReason::MemoryFault)?;
                let b = memory
                    .read_u64(field(self.result, 8)?)
                    .map_err(ExitReason::MemoryFault)?;
                self.failed = a.wrapping_add(b) == u64::MAX;
                self.phase = 2;
                Ok(CallbackStep::Call {
                    entry: stream_virtual(memory, self.buffer, 2)?,
                    args: [self.buffer, 0, 0, 0],
                })
            }
            2 => {
                if self.tell {
                    return Ok(CallbackStep::Return(self.result));
                }
                if self.position_copy != 0
                    && !memory.release_heap_allocation(PROCESS_HEAP, self.position_copy)
                {
                    return Err(LIMIT);
                }
                if !memory.release_heap_allocation(PROCESS_HEAP, self.result) {
                    return Err(LIMIT);
                }
                if self.failed {
                    merge_state(memory, self.ios, 2)?;
                }
                Ok(CallbackStep::Return(self.stream))
            }
            _ => Err(LIMIT),
        }
    }
}

fn register_wave11_streams(registry: &mut ImportRegistry) {
    // codecvt_base contributes three virtuals after the three facet slots;
    // codecvt contributes do_in, do_out, do_unshift, then do_length.
    registry.register_context_service(
        MODULE,
        "?in@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z",
        ServiceStatus::Partial,
        |a, c, m| wave11_facet_tail(a, c, m, 6),
    );
    registry.register_context_service(
        MODULE,
        "?out@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEBD1AEAPEBDPEAD3AEAPEAD@Z",
        ServiceStatus::Partial,
        |a, c, m| wave11_facet_tail(a, c, m, 7),
    );
    registry.register_context_service(
        MODULE,
        "?unshift@?$codecvt@DDU_Mbstatet@@@std@@QEBAHAEAU_Mbstatet@@PEAD1AEAPEAD@Z",
        ServiceStatus::Partial,
        |a, c, m| wave11_facet_tail(a, c, m, 8),
    );
    for (symbol, tell, by_pos, which) in [
        (
            "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@V?$fpos@U_Mbstatet@@@2@@Z",
            false,
            true,
            1u64,
        ),
        (
            "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@_JH@Z",
            false,
            false,
            1,
        ),
        (
            "?tellg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ",
            true,
            false,
            1,
        ),
        (
            "?tellp@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@U_Mbstatet@@@2@XZ",
            true,
            false,
            2,
        ),
    ] {
        registry.register_callback_task(
            MODULE,
            symbol,
            ServiceStatus::Partial,
            move |args, _, memory, scratch| {
                let stream = args.rcx;
                let ios = wave9_ios(memory, stream)?;
                let buffer = memory
                    .read_u64(field(ios, 72)?)
                    .map_err(ExitReason::MemoryFault)?;
                let tie = memory
                    .read_u64(field(ios, 80)?)
                    .map_err(ExitReason::MemoryFault)?;
                let mask = memory
                    .read_u32(field(ios, 20)?)
                    .map_err(ExitReason::MemoryFault)?;
                let flags = memory
                    .read_u32(field(ios, 24)?)
                    .map_err(ExitReason::MemoryFault)?;
                let state = read_state(memory, ios)?;
                // Tied streams, throwing masks and unitbuf epilogues require
                // more callbacks; don't claim those paths are supported.
                if tie != 0 || mask != 0 || (which == 2 && flags & 2 != 0) {
                    return Err(LIMIT);
                }
                if tell && (state & 6 != 0 || buffer == 0) {
                    wave11_failed_position(memory, args.rdx)?;
                    return Ok(CallbackStart::Return(args.rdx));
                }
                if !tell && state & 6 != 0 {
                    memory
                        .write_u32(field(ios, 16)?, state & !1)
                        .map_err(ExitReason::MemoryFault)?;
                    return Ok(CallbackStart::Return(stream));
                }
                if buffer == 0 || (tell && state != 0) || (!tell && state & !1 != 0) {
                    return Err(LIMIT);
                }
                let way = if tell {
                    1
                } else if by_pos {
                    0
                } else {
                    args.r8 as u32 as u64
                };
                if way > 2 {
                    return Err(LIMIT);
                }
                let lock = stream_virtual(memory, buffer, 1)?;
                let mut copy = [0u8; 24];
                if by_pos {
                    memory
                        .read_bytes(args.rdx, &mut copy)
                        .map_err(ExitReason::MemoryFault)?;
                }
                if tell {
                    memory
                        .validate_access(args.rdx, 24, "write")
                        .map_err(ExitReason::MemoryFault)?;
                }
                let result = if tell {
                    args.rdx
                } else {
                    memory
                        .map_heap_allocation(PROCESS_HEAP, 24)
                        .map_err(ExitReason::MemoryFault)?
                };
                let position_copy = if by_pos {
                    match memory.map_heap_allocation(PROCESS_HEAP, 24) {
                        Ok(p) => {
                            memory
                                .write_bytes(p, &copy)
                                .map_err(ExitReason::MemoryFault)?;
                            p
                        }
                        Err(e) => {
                            memory.release_heap_allocation(PROCESS_HEAP, result);
                            return Err(ExitReason::MemoryFault(e));
                        }
                    }
                } else {
                    0
                };
                if !tell {
                    memory
                        .write_u32(field(ios, 16)?, state & !1)
                        .map_err(ExitReason::MemoryFault)?;
                }
                Ok(CallbackStart::Call {
                    task: Box::new(Wave11Position {
                        stream,
                        ios,
                        buffer,
                        result,
                        position_copy,
                        offset: if tell { 0 } else { args.rdx },
                        way,
                        which,
                        scratch,
                        tell,
                        phase: 0,
                        failed: false,
                    }),
                    entry: lock,
                    args: [buffer, 0, 0, 0],
                })
            },
        );
    }
}
