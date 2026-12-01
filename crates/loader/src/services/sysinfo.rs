// SPDX-License-Identifier: GPL-3.0-or-later

//! System information, calendar time and sleeping.
//!
//! The guest sees a simulated machine described by [`GuestSystemProfile`].
//! [`HostCapabilities`] reports what the Mac actually has. The two are kept
//! separate so detected host hardware is never presented to the guest as its
//! own, and guest-visible values do not change from one Mac to another.

use super::{ERROR_INVALID_PARAMETER, KERNEL32, ServicesState};
use crate::cpu::{CPUID_CMPXCHG16B, CPUID_CX8, CPUID_TSC, ExitReason};

use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{ALLOCATION_GRANULARITY, DYNAMIC_BUDGET, GuestMemory, MemoryError};
use std::sync::Arc;

const SYSINFO_API: &str = "api-ms-win-core-sysinfo-l1-1-0.dll";
const SYSINFO_API_2: &str = "api-ms-win-core-sysinfo-l1-2-0.dll";
const TIMEZONE_API: &str = "api-ms-win-core-timezone-l1-1-0.dll";
const SYNCH_API: &str = "api-ms-win-core-synch-l1-1-0.dll";
const SYNCH_API_2: &str = "api-ms-win-core-synch-l1-2-0.dll";
const REALTIME_API: &str = "api-ms-win-core-realtime-l1-1-0.dll";
const PROCESS_THREADS_API_1: &str = "api-ms-win-core-processthreads-l1-1-1.dll";

const PROCESSOR_ARCHITECTURE_AMD64: u16 = 9;
const PROCESSOR_AMD_X8664: u32 = 8664;
const GUEST_PAGE_SIZE: u32 = 4096;
/// The x64 Windows user address range.
const MINIMUM_APPLICATION_ADDRESS: u64 = 0x1_0000;
const MAXIMUM_APPLICATION_ADDRESS: u64 = 0x7fff_fffe_ffff;
const MEMORYSTATUSEX_SIZE: u32 = 64;

const INFINITE: u32 = u32::MAX;
/// Longest sleep the runtime performs. A single guest thread sleeping longer
/// is reported rather than silently shortened.
const MAX_SLEEP_MILLIS: u32 = 10_000;

const TICKS_PER_MILLI: u64 = 10_000;
const MILLIS_PER_DAY: u64 = 86_400_000;
/// Days from 1601-01-01 to 1970-01-01.
const DAYS_1601_TO_1970: i64 = 134_774;
/// FILETIME values at or above this are rejected by FileTimeToSystemTime.
const MAX_FILETIME: u64 = 0x8000_0000_0000_0000;

/// What the guest is told about the machine it runs on.
#[derive(Clone, Debug)]
pub struct GuestSystemProfile {
    /// Reported processors. One, because guest code runs on one thread at a time.
    pub processors: u32,
}

impl Default for GuestSystemProfile {
    fn default() -> Self {
        Self { processors: 1 }
    }
}

/// Hardware detected on the host Mac. Never reported to the guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCapabilities {
    pub logical_processors: Option<u64>,
    pub physical_memory: Option<u64>,
    pub page_size: Option<u64>,
}

impl HostCapabilities {
    pub fn detect() -> Self {
        let logical_processors = std::thread::available_parallelism()
            .ok()
            .map(|count| count.get() as u64);
        // SAFETY: sysconf takes no pointers.
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Self {
            logical_processors,
            physical_memory: physical_memory(),
            page_size: u64::try_from(page_size).ok().filter(|&size| size > 0),
        }
    }
}

#[cfg(target_os = "macos")]
fn physical_memory() -> Option<u64> {
    let mut bytes = 0u64;
    let mut size = std::mem::size_of::<u64>();
    // SAFETY: the name is NUL-terminated and the output buffer is a u64 whose
    // size is passed in `size`; no new value is written.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size == std::mem::size_of::<u64>()).then_some(bytes)
}

#[cfg(not(target_os = "macos"))]
fn physical_memory() -> Option<u64> {
    None
}

/// A Windows `SYSTEMTIME`, in field order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

impl SystemTime {
    fn to_bytes(self) -> [u8; 16] {
        let fields = [
            self.year,
            self.month,
            self.day_of_week,
            self.day,
            self.hour,
            self.minute,
            self.second,
            self.milliseconds,
        ];
        let mut bytes = [0; 16];
        for (chunk, field) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(fields) {
            *chunk = field.to_le_bytes();
        }
        bytes
    }

    fn from_bytes(bytes: [u8; 16]) -> Self {
        let field = |index: usize| u16::from_le_bytes([bytes[2 * index], bytes[2 * index + 1]]);
        Self {
            year: field(0),
            month: field(1),
            day_of_week: field(2),
            day: field(3),
            hour: field(4),
            minute: field(5),
            second: field(6),
            milliseconds: field(7),
        }
    }
}

/// Proleptic Gregorian date for a day count relative to 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u16, u16) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month as u16, day as u16)
}

fn days_from_civil(year: i64, month: u16, day: u16) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (i64::from(month) + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn is_leap(year: u16) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn days_in_month(year: u16, month: u16) -> u16 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn filetime_to_system_time(filetime: u64) -> Option<SystemTime> {
    if filetime >= MAX_FILETIME {
        return None;
    }
    let millis = filetime / TICKS_PER_MILLI;
    let days = (millis / MILLIS_PER_DAY) as i64;
    let of_day = millis % MILLIS_PER_DAY;
    let (year, month, day) = civil_from_days(days - DAYS_1601_TO_1970);
    Some(SystemTime {
        year: year as u16,
        month,
        // 1601-01-01 was a Monday, and Sunday is zero.
        day_of_week: ((days + 1) % 7) as u16,
        day,
        hour: (of_day / 3_600_000) as u16,
        minute: (of_day / 60_000 % 60) as u16,
        second: (of_day / 1000 % 60) as u16,
        milliseconds: (of_day % 1000) as u16,
    })
}

/// The day of week is ignored, as documented for SystemTimeToFileTime.
fn system_time_to_filetime(time: SystemTime) -> Option<u64> {
    let valid = (1601..=30827).contains(&time.year)
        && (1..=12).contains(&time.month)
        && (1..=days_in_month(time.year, time.month)).contains(&time.day)
        && time.hour < 24
        && time.minute < 60
        && time.second < 60
        && time.milliseconds < 1000;
    if !valid {
        return None;
    }
    let days = days_from_civil(i64::from(time.year), time.month, time.day) + DAYS_1601_TO_1970;
    let millis = days as u64 * MILLIS_PER_DAY
        + u64::from(time.hour) * 3_600_000
        + u64::from(time.minute) * 60_000
        + u64::from(time.second) * 1000
        + u64::from(time.milliseconds);
    Some(millis * TICKS_PER_MILLI)
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

fn write_system_info(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
) -> Result<(), ExitReason> {
    let processors = state.guest_profile.processors.clamp(1, 64);
    let mask = u64::MAX >> (64 - processors);
    let mut info = [0u8; 48];
    info[0..2].copy_from_slice(&PROCESSOR_ARCHITECTURE_AMD64.to_le_bytes());
    info[4..8].copy_from_slice(&GUEST_PAGE_SIZE.to_le_bytes());
    info[8..16].copy_from_slice(&MINIMUM_APPLICATION_ADDRESS.to_le_bytes());
    info[16..24].copy_from_slice(&MAXIMUM_APPLICATION_ADDRESS.to_le_bytes());
    info[24..32].copy_from_slice(&mask.to_le_bytes());
    info[32..36].copy_from_slice(&processors.to_le_bytes());
    info[36..40].copy_from_slice(&PROCESSOR_AMD_X8664.to_le_bytes());
    info[40..44].copy_from_slice(&(ALLOCATION_GRANULARITY as u32).to_le_bytes());
    // wProcessorLevel and wProcessorRevision stay zero: no CPU model is simulated.
    memory.write_bytes(address, &info).map_err(fault)
}

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_BUFFER_OVERFLOW: u32 = 111;
const ERROR_INVALID_HANDLE: u32 = 6;
const ALL_PROCESSOR_GROUPS: u32 = 0xffff;
const RELATION_PROCESSOR_CORE: u32 = 0;
const RELATION_NUMA_NODE: u32 = 1;
const RELATION_PROCESSOR_PACKAGE: u32 = 3;
const RELATION_ALL: u32 = 0xffff;
const VERSION_API: &str = "api-ms-win-core-version-l1-1-0.dll";
const WIN32_NT_PLATFORM: u32 = 2;
// SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX with a PROCESSOR_RELATIONSHIP
// body of one group affinity: 8 bytes of head, then flags, efficiency
// class, 20 reserved bytes, the group count and one 16-byte affinity.
const PROCESSOR_ENTRY_SIZE: u64 = 48;
// SYSTEM_LOGICAL_PROCESSOR_INFORMATION on x64: the 8-byte processor mask,
// 4-byte relationship, then the 16-byte union that begins on an eight-byte
// boundary (CACHE_DESCRIPTOR is its largest member).
const LEGACY_PROCESSOR_ENTRY_SIZE: u64 = 32;

fn write_directory(
    mem: &mut GuestMemory,
    buffer: u64,
    capacity: u64,
    text: &str,
) -> Result<u64, crate::memory::MemoryError> {
    // GetWindowsDirectory and GetSystemDirectory count no terminator in
    // their success return, but count it in the size they answer for a
    // small buffer.
    let bytes = text.as_bytes();
    let needed = bytes.len() as u64 + 1;
    if capacity < needed {
        return Ok(needed);
    }
    mem.write_bytes(buffer, bytes)?;
    mem.write_u8(buffer + bytes.len() as u64, 0)?;
    Ok(bytes.len() as u64)
}

// ---- typed time services, one per catalog handler ----

/// FileTimeToSystemTime decomposes the file time into the system-time
/// fields, failing with ERROR_INVALID_PARAMETER for a value out of range
/// exactly as documented.
pub(super) fn filetime_to_system_time_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    filetime_address: u64,
    system_time_address: u64,
) -> Result<u64, ExitReason> {
    let filetime = memory
        .read_u64(filetime_address)
        .map_err(ExitReason::MemoryFault)?;
    let Some(time) = filetime_to_system_time(filetime) else {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    };
    memory
        .write_bytes(system_time_address, &time.to_bytes())
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

/// SystemTimeToFileTime composes the file time from the system-time fields,
/// failing with ERROR_INVALID_PARAMETER for fields out of range exactly as
/// documented.
pub(super) fn system_time_to_filetime_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    system_time_address: u64,
    filetime_address: u64,
) -> Result<u64, ExitReason> {
    let mut bytes = [0; 16];
    memory
        .read_bytes(system_time_address, &mut bytes)
        .map_err(ExitReason::MemoryFault)?;
    let Some(filetime) = system_time_to_filetime(SystemTime::from_bytes(bytes)) else {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    };
    memory
        .write_u64(filetime_address, filetime)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

/// QueryUnbiasedInterruptTime answers the elapsed unbiased interrupt time in
/// 100-nanosecond units exactly as documented.
pub(super) fn query_unbiased_interrupt_time_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    out: u64,
) -> Result<u64, ExitReason> {
    let elapsed = state
        .clock
        .performance_count()
        .saturating_sub(state.clock_origin);
    memory
        .write_u64(out, elapsed)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for symbol in ["GetSystemInfo", "GetNativeSystemInfo"] {
        let s = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, _, mem| {
            write_system_info(&s, mem, args.rcx)?;
            Ok(0)
        });
    }

    let s = Arc::clone(state);
    registry.register(KERNEL32, "GlobalMemoryStatusEx", move |args, cpu, mem| {
        let address = args.rcx;
        if mem.read_u32(address).map_err(fault)? != MEMORYSTATUSEX_SIZE {
            return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
        }
        let (mapped, virtual_bytes, heap_bytes) = mem.usage();
        // Guest physical memory is the virtual-allocation and heap budgets;
        // there is no paging file.
        let total = 2 * DYNAMIC_BUDGET;
        let used = (virtual_bytes + heap_bytes).min(total);
        let total_virtual = MAXIMUM_APPLICATION_ADDRESS - MINIMUM_APPLICATION_ADDRESS + 1;
        let mut status = [0u8; 64];
        status[0..4].copy_from_slice(&MEMORYSTATUSEX_SIZE.to_le_bytes());
        status[4..8].copy_from_slice(&((used * 100 / total) as u32).to_le_bytes());
        for (offset, value) in [
            (8, total),
            (16, total - used),
            (24, total),
            (32, total - used),
            (40, total_virtual),
            (48, total_virtual.saturating_sub(mapped)),
        ] {
            status[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        mem.write_bytes(address, &status).map_err(fault)?;
        Ok(1)
    });

    // The guest time zone is UTC, so local time equals system time.
    for symbol in ["GetSystemTime", "GetLocalTime"] {
        let s = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, _, mem| {
            let time = filetime_to_system_time(s.clock.now_filetime())
                .ok_or(ExitReason::IllegalInstruction(0xFE))?;
            mem.write_bytes(args.rcx, &time.to_bytes()).map_err(fault)?;
            Ok(0)
        });
    }

    let s = Arc::clone(state);
    registry.register(
        KERNEL32,
        "GetSystemTimePreciseAsFileTime",
        move |args, _, mem| {
            mem.write_u64(args.rcx, s.clock.now_filetime())
                .map_err(fault)?;
            Ok(0)
        },
    );

    // No APCs can be queued, so an alertable SleepEx always runs to completion
    // and returns zero rather than WAIT_IO_COMPLETION.
    for symbol in ["Sleep", "SleepEx"] {
        let s = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, _| {
            let millis = args.rcx as u32;
            let attached = s.hooks.is_attached();
            if attached {
                return s.sleep_thread(cpu.gs_base, millis);
            }
            if millis == INFINITE || millis > MAX_SLEEP_MILLIS {
                return Err(ExitReason::IllegalInstruction(0xFE));
            }
            s.clock.sleep(u64::from(millis) * TICKS_PER_MILLI);
            Ok(0)
        });
    }

    // The directories of the simulated installation, coherent with the
    // synthetic drive's one-root layout, documented in docs/interfaces.md.
    for (symbol, path) in [
        ("GetWindowsDirectoryA", "c:\\windows"),
        ("GetSystemDirectoryA", "c:\\windows\\system32"),
    ] {
        registry.register(KERNEL32, symbol, move |args, _, mem| {
            let fault = ExitReason::MemoryFault;
            let buffer = args.get(0, mem).map_err(fault)?;
            let capacity = args.get(1, mem).map_err(fault)?;
            if buffer == 0 {
                return Ok(0);
            }
            write_directory(mem, buffer, capacity, path).map_err(fault)
        });
    }

    // GetVersionEx describes the machine the guest is told it runs on: a
    // Windows 10 era NT system, coherent with the GDK-era programs the
    // runtime hosts. It is simulated, not measured, and documented.
    for (symbol, wide) in [("GetVersionExW", true), ("GetVersionExA", false)] {
        let s = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, mem| {
            let fault = ExitReason::MemoryFault;
            let address = args.rcx;
            let declared = mem.read_u32(address).map_err(fault)?;
            let unit = if wide { 2u32 } else { 1 };
            let core_size = 20 + 128 * unit;
            let ex_size = core_size + 8;
            if declared != core_size && declared != ex_size {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            mem.write_u32(address + 4, 10).map_err(fault)?;
            mem.write_u32(address + 8, 0).map_err(fault)?;
            mem.write_u32(address + 12, 19041).map_err(fault)?;
            mem.write_u32(address + 16, WIN32_NT_PLATFORM)
                .map_err(fault)?;
            // No service pack: the string is empty throughout.
            let pack = address + 20;
            for index in 0..128u64 {
                if wide {
                    mem.write_u16(pack + 2 * index, 0).map_err(fault)?;
                } else {
                    mem.write_u8(pack + index, 0).map_err(fault)?;
                }
            }
            if declared == ex_size {
                let ex = address + u64::from(core_size);
                mem.write_u16(ex, 0).map_err(fault)?;
                mem.write_u16(ex + 2, 0).map_err(fault)?;
                mem.write_u16(ex + 4, 0).map_err(fault)?;
                // VER_NT_WORKSTATION: a client system.
                mem.write_u8(ex + 6, 1).map_err(fault)?;
                mem.write_u8(ex + 7, 0).map_err(fault)?;
            }
            Ok(1)
        });
    }

    // The computer name of the simulated machine.
    for (symbol, wide) in [("GetComputerNameW", true), ("GetComputerNameA", false)] {
        let s = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, mem| {
            let fault = ExitReason::MemoryFault;
            let buffer = args.rcx;
            let size_at = args.rdx;
            if buffer == 0 || size_at == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let name = "XENORA";
            let units = name.len() as u32 + 1;
            let capacity = mem.read_u32(size_at).map_err(fault)?;
            if capacity < units {
                mem.write_u32(size_at, units).map_err(fault)?;
                return s.fail(cpu.gs_base, ERROR_BUFFER_OVERFLOW, 0);
            }
            if wide {
                for (index, unit) in name.encode_utf16().chain([0]).enumerate() {
                    mem.write_u16(buffer + 2 * index as u64, unit)
                        .map_err(fault)?;
                }
            } else {
                mem.write_bytes(buffer, name.as_bytes()).map_err(fault)?;
                mem.write_u8(buffer + name.len() as u64, 0).map_err(fault)?;
            }
            // The out count excludes the terminator.
            mem.write_u32(size_at, name.len() as u32).map_err(fault)?;
            Ok(1)
        });
    }

    // The guest scheduler assigns every runnable thread to virtual processor 0.
    registry.register(KERNEL32, "GetCurrentProcessorNumber", |_, _, _| Ok(0));
    registry.set_status(
        KERNEL32,
        "GetCurrentProcessorNumber",
        crate::imports::ServiceStatus::Partial,
    );

    // Processors and affinity: one processor in one group, coherent with
    // the count GetSystemInfo reports for the simulated machine.
    registry.register(KERNEL32, "GetActiveProcessorCount", |args, _, mem| {
        let group = args.get(0, mem).map_err(ExitReason::MemoryFault)? as u32;
        if group == 0 || group == ALL_PROCESSOR_GROUPS {
            Ok(1)
        } else {
            Ok(0)
        }
    });

    let s = Arc::clone(state);
    registry.register(KERNEL32, "GetProcessAffinityMask", move |args, cpu, mem| {
        let fault = ExitReason::MemoryFault;
        if args.rcx != u64::MAX {
            // Only the current process exists.
            return s.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0);
        }
        mem.write_u64(args.rdx, 1).map_err(fault)?;
        mem.write_u64(args.r8, 1).map_err(fault)?;
        Ok(1)
    });

    let s = Arc::clone(state);
    registry.register(KERNEL32, "SetThreadAffinityMask", move |args, cpu, _mem| {
        let mask = args.rdx;
        if mask == 0 || mask & !1 != 0 {
            // Zero is invalid, and bits outside the one processor never
            // overlap the process affinity mask.
            return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
        }
        // The previous mask is one: the only processor there is.
        Ok(1)
    });

    // IsProcessorFeaturePresent reports only what the guest CPUID table
    // advertises. It never reads the Apple host: Apple Silicon is not an
    // x86-64 processor and its features are not guest features. Constants
    // are the PF_* values in the public processthreadsapi.h documentation.
    registry.register(KERNEL32, "IsProcessorFeaturePresent", |args, _, _| {
        let present = match args.rcx as u32 {
            // PF_COMPARE_EXCHANGE_DOUBLE, PF_RDTSC and
            // PF_COMPARE_EXCHANGE128 map to CPUID leaf 1.
            2 => CPUID_CX8 != 0,
            8 => CPUID_TSC != 0,
            14 => CPUID_CMPXCHG16B != 0,
            // The synthetic CPUID deliberately withholds SSE, SSE2 and
            // every later SIMD feature, even where individual instructions
            // exist. Those features are not reported as complete.
            _ => false,
        };
        Ok(u64::from(present))
    });

    // The legacy topology query returns every relationship in one array;
    // unlike the Ex form it has no relationship selector. The simulated
    // machine has one NUMA node, one core and one package. Cache records
    // are omitted because the fixed CPUID table publishes no cache data.
    let s = Arc::clone(state);
    registry.register(
        KERNEL32,
        "GetLogicalProcessorInformation",
        move |args, cpu, mem| {
            let fault = ExitReason::MemoryFault;
            let buffer = args.rcx;
            let size_at = args.rdx;
            if size_at == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let needed = 3 * LEGACY_PROCESSOR_ENTRY_SIZE;
            let capacity = u64::from(mem.read_u32(size_at).map_err(fault)?);
            mem.write_u32(size_at, needed as u32).map_err(fault)?;
            if capacity < needed {
                return s.fail(cpu.gs_base, ERROR_INSUFFICIENT_BUFFER, 0);
            }
            for (index, relationship) in [
                RELATION_NUMA_NODE,
                RELATION_PROCESSOR_CORE,
                RELATION_PROCESSOR_PACKAGE,
            ]
            .into_iter()
            .enumerate()
            {
                let at = buffer + index as u64 * LEGACY_PROCESSOR_ENTRY_SIZE;
                mem.write_u64(at, 1).map_err(fault)?; // processor mask
                mem.write_u32(at + 8, relationship).map_err(fault)?;
                // The union's active member starts at offset 16. SMT is
                // off for the single core; the NUMA node is node zero.
                match relationship {
                    RELATION_PROCESSOR_CORE => mem.write_bytes(at + 16, &[0]).map_err(fault)?,
                    RELATION_NUMA_NODE => mem.write_u32(at + 16, 0).map_err(fault)?,
                    _ => {}
                }
            }
            Ok(1)
        },
    );

    // The processor topology: one core in one package. Numa nodes, cache
    // and group relationships are not modeled yet; asking for them alone
    // answers zero entries, documented in docs/interfaces.md.
    let s = Arc::clone(state);
    registry.register(
        KERNEL32,
        "GetLogicalProcessorInformationEx",
        move |args, cpu, mem| {
            let fault = ExitReason::MemoryFault;
            let relation = args.rcx as u32;
            let buffer = args.rdx;
            let size_at = args.r8;
            if size_at == 0 {
                return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let want_core = relation == RELATION_PROCESSOR_CORE || relation == RELATION_ALL;
            let want_package = relation == RELATION_PROCESSOR_PACKAGE || relation == RELATION_ALL;
            let count = u64::from(want_core) + u64::from(want_package);
            let needed = count * PROCESSOR_ENTRY_SIZE;
            let capacity = u64::from(mem.read_u32(size_at).map_err(fault)?);
            mem.write_u32(size_at, needed as u32).map_err(fault)?;
            if capacity < needed {
                if needed == 0 {
                    return Ok(1);
                }
                return s.fail(cpu.gs_base, ERROR_INSUFFICIENT_BUFFER, 0);
            }
            let mut at = buffer;
            for relationship in [
                want_core.then_some(RELATION_PROCESSOR_CORE),
                want_package.then_some(RELATION_PROCESSOR_PACKAGE),
            ]
            .into_iter()
            .flatten()
            {
                mem.write_u32(at, relationship).map_err(fault)?;
                mem.write_u32(at + 4, PROCESSOR_ENTRY_SIZE as u32)
                    .map_err(fault)?;
                // flags and efficiency class zero, twenty reserved bytes zero.
                mem.write_u16(at + 30, 1).map_err(fault)?; // one group affinity
                mem.write_u64(at + 32, 1).map_err(fault)?; // mask: processor 0
                mem.write_u16(at + 40, 0).map_err(fault)?; // group zero
                at += PROCESSOR_ENTRY_SIZE;
            }
            Ok(1)
        },
    );

    for (symbol, api_set) in [
        ("GetSystemInfo", SYSINFO_API),
        ("GetNativeSystemInfo", SYSINFO_API_2),
        ("GlobalMemoryStatusEx", SYSINFO_API),
        ("GetSystemTime", SYSINFO_API),
        ("GetLocalTime", SYSINFO_API),
        ("GetSystemTimePreciseAsFileTime", SYSINFO_API_2),
        ("FileTimeToSystemTime", TIMEZONE_API),
        ("SystemTimeToFileTime", TIMEZONE_API),
        ("QueryUnbiasedInterruptTime", REALTIME_API),
        ("Sleep", SYNCH_API_2),
        ("SleepEx", SYNCH_API),
        ("GetWindowsDirectoryA", SYSINFO_API),
        ("GetSystemDirectoryA", SYSINFO_API),
        ("GetVersionExW", VERSION_API),
        ("GetVersionExA", VERSION_API),
        ("GetComputerNameW", SYSINFO_API),
        ("GetComputerNameA", SYSINFO_API),
        ("GetActiveProcessorCount", SYSINFO_API),
        ("GetProcessAffinityMask", SYSINFO_API),
        ("SetThreadAffinityMask", SYSINFO_API),
        ("GetLogicalProcessorInformation", SYSINFO_API),
        ("GetLogicalProcessorInformationEx", SYSINFO_API),
        ("IsProcessorFeaturePresent", PROCESS_THREADS_API_1),
    ] {
        registry.alias(api_set, KERNEL32, symbol);
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }
}

/// `LocaleNameToLCID`: the locale identifier of the wide-string name. Only the
/// en-US locale is modeled, as the module documentation bounds the probe;
/// a null name is the user default, which is that one locale.
pub(super) fn locale_name_to_lcid_service(
    memory: &mut crate::memory::GuestMemory,
    name: u64,
) -> Result<u32, ExitReason> {
    if name == 0 {
        return Ok(super::locale::EN_US);
    }
    let mut units = Vec::new();
    for i in 0..64u64 {
        let u = memory
            .read_u16(name + i * 2)
            .map_err(ExitReason::MemoryFault)?;
        if u == 0 {
            break;
        }
        units.push(u);
    }
    let text = String::from_utf16_lossy(&units);
    Ok(super::locale::locale_name_to_lcid(&text))
}

/// `GetUserDefaultGeoName`: the two-letter geo name of the one modeled region,
/// returning three on success or zero when the count is below three. A zero
/// count does not perform the Windows size query; last error is not set.
pub(super) fn get_user_default_geo_name(
    memory: &mut crate::memory::GuestMemory,
    buffer: u64,
    count: i32,
) -> Result<i32, ExitReason> {
    let name: Vec<u16> = "US".encode_utf16().chain([0]).collect();
    if count < name.len() as i32 {
        return Ok(0);
    }
    for (i, u) in name.iter().enumerate() {
        memory
            .write_u16(buffer + (i as u64) * 2, *u)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(name.len() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_conversion_round_trips_across_leap_and_century_boundaries() {
        for days in (-DAYS_1601_TO_1970..2_000_000).step_by(997) {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(days_from_civil(year, month, day), days);
        }
        assert!(is_leap(2000) && is_leap(2024) && !is_leap(1900) && !is_leap(2100));
    }

    #[test]
    fn host_capabilities_are_detected_on_this_mac() {
        let host = HostCapabilities::detect();
        assert!(host.logical_processors.unwrap() >= 1);
        assert!(host.page_size.unwrap() >= 4096);
        #[cfg(target_os = "macos")]
        assert!(host.physical_memory.unwrap() >= 1 << 30);
    }
}

pub(super) fn get_computer_name_w_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    buffer: u64,
    size_at: u64,
) -> Result<u64, ExitReason> {
    get_computer_name_impl(state, memory, teb, buffer, size_at, true)
}

pub(super) fn is_processor_feature_present_typed(feature: u64) -> Result<u64, ExitReason> {
    let present = match feature as u32 {
        // PF_COMPARE_EXCHANGE_DOUBLE, PF_RDTSC and
        // PF_COMPARE_EXCHANGE128 map to CPUID leaf 1.
        2 => CPUID_CX8 != 0,
        8 => CPUID_TSC != 0,
        14 => CPUID_CMPXCHG16B != 0,
        // The synthetic CPUID deliberately withholds SSE, SSE2 and
        // every later SIMD feature, even where individual instructions
        // exist. Those features are not reported as complete.
        _ => false,
    };
    Ok(u64::from(present))
}

pub(super) fn get_system_info_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    out: u64,
) -> Result<u64, ExitReason> {
    write_system_info(state, memory, out)?;
    Ok(0)
}

pub(super) fn get_system_time_precise_as_file_time_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    out: u64,
) -> Result<u64, ExitReason> {
    memory
        .write_u64(out, state.clock.now_filetime())
        .map_err(fault)?;
    Ok(0)
}

pub(super) fn get_system_time_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    out: u64,
) -> Result<u64, ExitReason> {
    let time = filetime_to_system_time(state.clock.now_filetime())
        .ok_or(ExitReason::IllegalInstruction(0xFE))?;
    memory.write_bytes(out, &time.to_bytes()).map_err(fault)?;
    Ok(0)
}

pub(super) fn get_current_processor_number_typed() -> Result<u64, ExitReason> {
    Ok(0)
}

pub(super) fn set_thread_affinity_mask_typed(
    state: &ServicesState,
    teb: u64,
    mask: u64,
) -> Result<u64, ExitReason> {
    if mask == 0 || mask & !1 != 0 {
        // Zero is invalid, and bits outside the one processor never
        // overlap the process affinity mask.
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    // The previous mask is one: the only processor there is.
    Ok(1)
}

pub(super) fn global_memory_status_ex_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
) -> Result<u64, ExitReason> {
    if memory.read_u32(address).map_err(fault)? != MEMORYSTATUSEX_SIZE {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let (mapped, virtual_bytes, heap_bytes) = memory.usage();
    let total = 2 * DYNAMIC_BUDGET;
    let used = (virtual_bytes + heap_bytes).min(total);
    let total_virtual = MAXIMUM_APPLICATION_ADDRESS - MINIMUM_APPLICATION_ADDRESS + 1;
    let mut status = [0u8; 64];
    status[0..4].copy_from_slice(&MEMORYSTATUSEX_SIZE.to_le_bytes());
    status[4..8].copy_from_slice(&((used * 100 / total) as u32).to_le_bytes());
    for (offset, value) in [
        (8, total),
        (16, total - used),
        (24, total),
        (32, total - used),
        (40, total_virtual),
        (48, total_virtual.saturating_sub(mapped)),
    ] {
        status[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    memory.write_bytes(address, &status).map_err(fault)?;
    Ok(1)
}

pub(super) fn get_version_ex_a_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
) -> Result<u64, ExitReason> {
    get_version_ex_impl(state, memory, teb, address, false)
}

pub(super) fn get_computer_name_a_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    buffer: u64,
    size_at: u64,
) -> Result<u64, ExitReason> {
    get_computer_name_impl(state, memory, teb, buffer, size_at, false)
}

pub(super) fn get_process_affinity_mask_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    process: u64,
    process_mask: u64,
    system_mask: u64,
) -> Result<u64, ExitReason> {
    if process != u64::MAX {
        // Only the current process exists.
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    memory.write_u64(process_mask, 1).map_err(fault)?;
    memory.write_u64(system_mask, 1).map_err(fault)?;
    Ok(1)
}

pub(super) fn get_windows_directory_typed(
    memory: &mut GuestMemory,
    buffer: u64,
    capacity: u64,
    path: &str,
) -> Result<u64, ExitReason> {
    if buffer == 0 {
        return Ok(0);
    }
    write_directory(memory, buffer, capacity, path).map_err(fault)
}

pub(super) fn get_active_processor_count_typed(group: u64) -> Result<u64, ExitReason> {
    let group = group as u32;
    if group == 0 || group == ALL_PROCESSOR_GROUPS {
        Ok(1)
    } else {
        Ok(0)
    }
}

pub(super) fn get_version_ex_w_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
) -> Result<u64, ExitReason> {
    get_version_ex_impl(state, memory, teb, address, true)
}

pub(super) fn get_logical_processor_information_ex_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    relation: u64,
    buffer: u64,
    size_at: u64,
) -> Result<u64, ExitReason> {
    let relation = relation as u32;
    if size_at == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let want_core = relation == RELATION_PROCESSOR_CORE || relation == RELATION_ALL;
    let want_package = relation == RELATION_PROCESSOR_PACKAGE || relation == RELATION_ALL;
    let count = u64::from(want_core) + u64::from(want_package);
    let needed = count * PROCESSOR_ENTRY_SIZE;
    let capacity = u64::from(memory.read_u32(size_at).map_err(fault)?);
    memory.write_u32(size_at, needed as u32).map_err(fault)?;
    if capacity < needed {
        if needed == 0 {
            return Ok(1);
        }
        return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
    }
    let mut at = buffer;
    for relationship in [
        want_core.then_some(RELATION_PROCESSOR_CORE),
        want_package.then_some(RELATION_PROCESSOR_PACKAGE),
    ]
    .into_iter()
    .flatten()
    {
        memory.write_u32(at, relationship).map_err(fault)?;
        memory
            .write_u32(at + 4, PROCESSOR_ENTRY_SIZE as u32)
            .map_err(fault)?;
        // flags and efficiency class zero, twenty reserved bytes zero.
        memory.write_u16(at + 30, 1).map_err(fault)?; // one group affinity
        memory.write_u64(at + 32, 1).map_err(fault)?; // mask: processor 0
        memory.write_u16(at + 40, 0).map_err(fault)?; // group zero
        at += PROCESSOR_ENTRY_SIZE;
    }
    Ok(1)
}

pub(super) fn get_logical_processor_information_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    buffer: u64,
    size_at: u64,
) -> Result<u64, ExitReason> {
    if size_at == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let needed = 3 * LEGACY_PROCESSOR_ENTRY_SIZE;
    let capacity = u64::from(memory.read_u32(size_at).map_err(fault)?);
    memory.write_u32(size_at, needed as u32).map_err(fault)?;
    if capacity < needed {
        return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
    }
    for (index, relationship) in [
        RELATION_NUMA_NODE,
        RELATION_PROCESSOR_CORE,
        RELATION_PROCESSOR_PACKAGE,
    ]
    .into_iter()
    .enumerate()
    {
        let at = buffer + index as u64 * LEGACY_PROCESSOR_ENTRY_SIZE;
        memory.write_u64(at, 1).map_err(fault)?; // processor mask
        memory.write_u32(at + 8, relationship).map_err(fault)?;
        // The union's active member starts at offset 16. SMT is
        // off for the single core; the NUMA node is node zero.
        match relationship {
            RELATION_PROCESSOR_CORE => memory.write_bytes(at + 16, &[0]).map_err(fault)?,
            RELATION_NUMA_NODE => memory.write_u32(at + 16, 0).map_err(fault)?,
            _ => {}
        }
    }
    Ok(1)
}

fn get_computer_name_impl(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    buffer: u64,
    size_at: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    if buffer == 0 || size_at == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let name = "XENORA";
    let units = name.len() as u32 + 1;
    let capacity = memory.read_u32(size_at).map_err(fault)?;
    if capacity < units {
        memory.write_u32(size_at, units).map_err(fault)?;
        return state.fail(teb, ERROR_BUFFER_OVERFLOW, 0);
    }
    if wide {
        for (index, unit) in name.encode_utf16().chain([0]).enumerate() {
            memory
                .write_u16(buffer + 2 * index as u64, unit)
                .map_err(fault)?;
        }
    } else {
        memory.write_bytes(buffer, name.as_bytes()).map_err(fault)?;
        memory
            .write_u8(buffer + name.len() as u64, 0)
            .map_err(fault)?;
    }
    // The out count excludes the terminator.
    memory
        .write_u32(size_at, name.len() as u32)
        .map_err(fault)?;
    Ok(1)
}

fn get_version_ex_impl(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let declared = memory.read_u32(address).map_err(fault)?;
    let unit = if wide { 2u32 } else { 1 };
    let core_size = 20 + 128 * unit;
    let ex_size = core_size + 8;
    if declared != core_size && declared != ex_size {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    memory.write_u32(address + 4, 10).map_err(fault)?;
    memory.write_u32(address + 8, 0).map_err(fault)?;
    memory.write_u32(address + 12, 19041).map_err(fault)?;
    memory
        .write_u32(address + 16, WIN32_NT_PLATFORM)
        .map_err(fault)?;
    // No service pack: the string is empty throughout.
    let pack = address + 20;
    for index in 0..128u64 {
        if wide {
            memory.write_u16(pack + 2 * index, 0).map_err(fault)?;
        } else {
            memory.write_u8(pack + index, 0).map_err(fault)?;
        }
    }
    if declared == ex_size {
        let ex = address + u64::from(core_size);
        memory.write_u16(ex, 0).map_err(fault)?;
        memory.write_u16(ex + 2, 0).map_err(fault)?;
        memory.write_u16(ex + 4, 0).map_err(fault)?;
        // VER_NT_WORKSTATION: a client system.
        memory.write_u8(ex + 6, 1).map_err(fault)?;
        memory.write_u8(ex + 7, 0).map_err(fault)?;
    }
    Ok(1)
}
