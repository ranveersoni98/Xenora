//! Small legacy CRT services and the corresponding UCRT clock and random
//! exports. Each CRT owns its own random state in the guest process.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::imports::{CallbackStart, ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};

use super::ServicesState;
use super::crt::{EINVAL, set_errno};
use super::crt_callbacks::{start_invalid_parameter, start_invalid_parameter_errno};
use super::crt_clock::{MAX_UCRT_TIME64, SecureTimeResult, convert_time_s, format_wide_time};

/// The legacy CRT module that pre-UCRT mingw binaries import directly.
const MSVCRT: &str = "msvcrt.dll";
const UCRT: &str = "ucrtbase.dll";
const VCRUNTIME: &str = "vcruntime140.dll";
const UCRT_TIME_API: &str = "api-ms-win-crt-time-l1-1-0.dll";
const UCRT_UTILITY_API: &str = "api-ms-win-crt-utility-l1-1-0.dll";
/// A wide search may scan at most 1 MiB of guest memory, including the NUL.
const MAX_WIDE_SEARCH_UNITS: u64 = (1 << 20) / 2;

/// 100-nanosecond intervals between the Windows and the Unix epochs
/// (Microsoft Learn, "FILETIME").
const FILETIME_TO_UNIX: u64 = 116_444_736_000_000_000;
const TICKS_PER_SECOND: u64 = 10_000_000;

fn fault(error: MemoryError) -> crate::cpu::ExitReason {
    crate::cpu::ExitReason::MemoryFault(error)
}

/// One CRT's `rand` state. Microsoft documents the recurrence in the
/// CRT itself — `hold = hold * 214013 + 2531011` — and the result is bits 16
/// to 30 of it, as the reference sequence for seed 1 shows:
/// 41, 18467, 6334, 26500, 19169. The calling thread starts at seed 1.
#[derive(Default)]
struct RandState(Mutex<BTreeMap<u32, u32>>);

impl RandState {
    fn update(
        &self,
        state: &ServicesState,
        teb: u64,
        operation: impl FnOnce(&mut u32) -> u64,
    ) -> u64 {
        let threads = state.threads.lock().expect("guest thread table");
        // Without the scheduler, only the initial guest thread exists.
        let id = threads.id_of(teb).unwrap_or(state.thread_id);
        let mut seeds = self.0.lock().expect("CRT rand state");
        if !seeds.contains_key(&id) {
            // A worker can inherit a TEB address but never a thread ID.
            // Drop retired workers when a new caller first needs a seed.
            seeds.retain(|known, _| {
                *known == state.thread_id || threads.threads.contains_key(known)
            });
        }
        operation(seeds.entry(id).or_insert(1))
    }
}

fn store_time64(
    memory: &mut GuestMemory,
    destination: u64,
    seconds: u64,
) -> Result<u64, crate::cpu::ExitReason> {
    if destination != 0 {
        memory.write_u64(destination, seconds).map_err(fault)?;
    }
    Ok(seconds)
}

fn wide_reverse_search(
    memory: &GuestMemory,
    input: u64,
    wanted: u16,
) -> Result<u64, crate::cpu::ExitReason> {
    let mut last = 0;
    for index in 0..MAX_WIDE_SEARCH_UNITS {
        let address = input
            .checked_add(index * 2)
            .ok_or(fault(MemoryError::Overflow))?;
        let unit = memory.read_u16(address).map_err(fault)?;
        if unit == wanted {
            last = address;
        }
        if unit == 0 {
            return Ok(last);
        }
    }
    Err(crate::cpu::ExitReason::IllegalInstruction(0xFE))
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    super::crt_math::register_math_primitives(registry);
    super::msvc_math::register(registry, state);

    // The VCRUNTIME byte-string exports use the UCRT search contracts.
    // These aliases are installed after the CRT utility registrations.
    for symbol in ["strchr", "strrchr", "strstr"] {
        registry.alias(VCRUNTIME, UCRT, symbol);
    }

    // The secure conversions write a caller-owned `tm` rather than the
    // non-secure functions' thread-local buffer. Null arguments need a guest
    // callback, so these stay out of the typed service table. They are
    // Partial because Xenora's documented local-time policy is UTC rather
    // than the host machine's real zone and DST rules.
    for (symbol, local_time) in [("_gmtime64_s", false), ("_localtime64_s", true)] {
        let clock_state = Arc::clone(state);
        registry.register_callback_task(
            UCRT,
            symbol,
            ServiceStatus::Partial,
            move |args, teb, memory, scratch| match convert_time_s(
                memory, teb, args.rcx, args.rdx, local_time,
            )? {
                SecureTimeResult::Return(value) => Ok(CallbackStart::Return(value)),
                SecureTimeResult::InvalidParameter => {
                    start_invalid_parameter_errno(&clock_state, memory, scratch, EINVAL)
                }
            },
        );
        registry.alias(UCRT_TIME_API, UCRT, symbol);
    }

    let clock_state = Arc::clone(state);
    registry.register_callback_task(
        UCRT,
        "_ftime64",
        ServiceStatus::Partial,
        move |args, teb, memory, scratch| {
            if args.rcx == 0 {
                let callback = start_invalid_parameter(&clock_state, memory, scratch, false)?;
                set_errno(memory, teb, EINVAL)?;
                return Ok(callback);
            }

            // Win64 __timeb64 has four fields and two bytes of trailing
            // padding. The guest clock and its timezone model are UTC.
            let ticks = clock_state.clock.now_filetime();
            let elapsed = i128::from(ticks) - i128::from(FILETIME_TO_UNIX);
            let seconds = (elapsed / i128::from(TICKS_PER_SECOND)) as i64;
            let millis = (ticks % TICKS_PER_SECOND / (TICKS_PER_SECOND / 1000)) as u16;
            let mut fields = [0; 14];
            fields[..8].copy_from_slice(&seconds.to_le_bytes());
            fields[8..10].copy_from_slice(&millis.to_le_bytes());
            memory.write_bytes(args.rcx, &fields).map_err(fault)?;
            Ok(CallbackStart::Return(0))
        },
    );
    registry.alias(UCRT_TIME_API, UCRT, "_ftime64");

    let clock_state = Arc::clone(state);
    registry.register_callback_task(
        UCRT,
        "wcsftime",
        ServiceStatus::Partial,
        move |args, teb, memory, scratch| {
            if let Some(length) = format_wide_time(memory, args.rcx, args.rdx, args.r8, args.r9)? {
                return Ok(CallbackStart::Return(length));
            }
            let callback = start_invalid_parameter(&clock_state, memory, scratch, false)?;
            set_errno(memory, teb, EINVAL)?;
            Ok(callback)
        },
    );
    registry.alias(UCRT_TIME_API, UCRT, "wcsftime");

    // `_umask` sets the file creation mask and answers the previous one. The
    // hosted runtime's files carry no permission bits yet, so the mask is
    // state without effect today, which is what makes this partial.
    let umask = Arc::new(Mutex::new(0u64));
    let mask = Arc::clone(&umask);
    registry.register(MSVCRT, "_umask", move |args, _, _| {
        let mut current = mask.lock().expect("creation mask");
        Ok(std::mem::replace(&mut *current, args.rcx & 0o777))
    });

    register_random(registry, state, MSVCRT);
    register_random(registry, state, UCRT);
    for symbol in ["rand", "srand"] {
        registry.set_status(UCRT, symbol, ServiceStatus::Implemented);
        registry.alias(UCRT_UTILITY_API, UCRT, symbol);
    }
}

// Typed implementations behind the generated catalog adapters. The secure
// time conversions, `rand`/`srand` and `_umask` stay handwritten: the first
// group are callback tasks and the remainder carries captured state.

pub(super) fn wcsrchr_typed(
    memory: &GuestMemory,
    input: u64,
    wanted: u32,
) -> Result<u64, crate::cpu::ExitReason> {
    wide_reverse_search(memory, input, wanted as u16)
}

/// `__iob_func` answers the legacy CRT's array of three `FILE` objects,
/// materialized in the shared streams so the legacy stream services
/// recognize the pointers: the direction flag sits at offset 24 and the
/// file descriptor at 28, as the mingw-w64 `_iobuf` header fixes them,
/// and the zero buffer fields make every stream unbuffered, exactly as
/// on Windows.
pub(super) fn iob_func_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
) -> Result<u64, crate::cpu::ExitReason> {
    state.crt_streams().materialize_legacy_files(memory)
}

/// The legacy form answers the seconds since the Unix epoch and stores them
/// through the argument when it is not null. The hosted clock is UTC, so no
/// timezone conversion applies.
pub(super) fn time64_legacy_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    destination: u64,
) -> Result<u64, crate::cpu::ExitReason> {
    let filetime = state.clock.now_filetime();
    let seconds = filetime.saturating_sub(FILETIME_TO_UNIX) / TICKS_PER_SECOND;
    store_time64(memory, destination, seconds)
}

/// The UCRT form clamps at its documented maximum instead of wrapping.
pub(super) fn time64_ucrt_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    destination: u64,
) -> Result<u64, crate::cpu::ExitReason> {
    let filetime = i128::from(state.clock.now_filetime());
    let seconds = (filetime - i128::from(FILETIME_TO_UNIX)) / i128::from(TICKS_PER_SECOND);
    let timestamp = if seconds <= i128::from(MAX_UCRT_TIME64) {
        seconds as i64
    } else {
        -1
    };
    store_time64(memory, destination, timestamp as u64)
}

pub(super) fn mkgmtime64_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    time: u64,
) -> Result<u64, crate::cpu::ExitReason> {
    state.crt_clock().compose_time(memory, teb, time)
}

/// `_tzset` computes the timezone variables from the host's rules. The
/// hosted environment is UTC — documented at the `_timezone` data import —
/// so the variables already hold their only values and there is nothing
/// to compute. The function is void: on Windows it returns nothing, so a
/// caller may use whatever RAX it happens to leave; zero is honest here.
pub(super) fn tzset_typed() -> Result<u64, crate::cpu::ExitReason> {
    Ok(0)
}

/// `_getpid` answers the same identifier as GetCurrentProcessId.
pub(super) fn getpid_typed(state: &ServicesState) -> Result<u64, crate::cpu::ExitReason> {
    Ok(u64::from(state.process_id))
}

fn register_random(registry: &mut ImportRegistry, state: &Arc<ServicesState>, library: &str) {
    let generator = Arc::new(RandState::default());
    let rand = Arc::clone(&generator);
    let rand_state = Arc::clone(state);
    registry.register(library, "rand", move |_, cpu, _| {
        Ok(rand.update(&rand_state, cpu.gs_base, |seed| {
            *seed = seed.wrapping_mul(214_013).wrapping_add(2_531_011);
            u64::from((*seed >> 16) & 0x7FFF)
        }))
    });

    let srand_state = Arc::clone(state);
    registry.register(library, "srand", move |args, cpu, _| {
        Ok(generator.update(&srand_state, cpu.gs_base, |seed| {
            *seed = args.rcx as u32;
            0
        }))
    });
}
