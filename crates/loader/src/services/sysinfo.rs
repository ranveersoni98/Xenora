// SPDX-License-Identifier: GPL-3.0-or-later

//! System information, calendar time and sleeping.
//!
//! The guest sees a simulated machine described by [`GuestSystemProfile`].
//! [`HostCapabilities`] reports what the Mac actually has for diagnostics.
//! Every guest processor query derives from the one profile on
//! `ServicesState`, so the count and masks a guest reads always agree with
//! each other on a run. The profile's default count follows the host's
//! parallelism capped at eight (see [`GuestSystemProfile::default`]), so
//! that default can differ between Macs even though the queries agree.

use super::{ERROR_INVALID_PARAMETER, ServicesState};
use crate::cpu::{CPUID_CMPXCHG16B, CPUID_CX8, CPUID_TSC, ExitReason};

use crate::memory::{ALLOCATION_GRANULARITY, DYNAMIC_BUDGET, GuestMemory, MemoryError};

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
    /// Reported processors. Every processor query in this module derives
    /// its count and affinity masks from this one field.
    pub processors: u32,
}

/// Cap on the host-derived default processor count. Explicit profiles may
/// request up to one group of 64; the cap only bounds the default so work
/// a guest sizes from the count does not grow without limit on large hosts.
const DEFAULT_PROCESSOR_CAP: u32 = 8;
const MAX_GUEST_PROCESSORS: u32 = 64;

fn default_guest_processors() -> u32 {
    std::thread::available_parallelism().map_or(1, |count| {
        count.get().min(DEFAULT_PROCESSOR_CAP as usize) as u32
    })
}

/// The profile count as reported to the guest, clamped to one group.
fn guest_processors(profile: &GuestSystemProfile) -> u32 {
    profile.processors.clamp(1, MAX_GUEST_PROCESSORS)
}

/// Affinity mask of every reported processor.
fn guest_processor_mask(profile: &GuestSystemProfile) -> u64 {
    u64::MAX >> (64 - guest_processors(profile))
}

impl Default for GuestSystemProfile {
    /// The title path constructs its profile through this default
    /// (`ServicesState::new`), so the guest sees the host's parallelism
    /// capped at eight processors instead of a hard-coded one.
    fn default() -> Self {
        Self {
            processors: default_guest_processors(),
        }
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
    let processors = guest_processors(&state.guest_profile);
    let mask = guest_processor_mask(&state.guest_profile);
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
const RELATION_PROCESSOR_PACKAGE: u32 = 3;
const RELATION_ALL: u32 = 0xffff;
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

// ---- typed sleep services, one per catalog handler ----

/// Sleep and SleepEx suspend the calling thread for the requested
/// milliseconds. No APCs can be queued, so an alertable SleepEx always runs
/// to completion exactly as documented; a thread attached to the scheduler
/// yields through it while a detached one advances the injected clock.
pub(super) fn sleep_typed(state: &ServicesState, teb: u64, millis: u32) -> Result<u64, ExitReason> {
    if state.hooks.is_attached() {
        return state.sleep_thread(teb, millis);
    }
    if millis == INFINITE || millis > MAX_SLEEP_MILLIS {
        return Err(ExitReason::IllegalInstruction(0xFE));
    }
    state.clock.sleep(u64::from(millis) * TICKS_PER_MILLI);
    Ok(0)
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

pub(super) fn get_current_processor_number_typed(state: &ServicesState) -> Result<u64, ExitReason> {
    // Every guest thread is scheduled on virtual processor zero, so the
    // answer is zero for any profile count; zero is a member of the
    // profile mask whenever the count is valid (always, after clamping).
    let _ = guest_processors(&state.guest_profile);
    Ok(0)
}

pub(super) fn set_thread_affinity_mask_typed(
    state: &ServicesState,
    teb: u64,
    mask: u64,
) -> Result<u64, ExitReason> {
    let allowed = guest_processor_mask(&state.guest_profile);
    if mask == 0 || mask & !allowed != 0 {
        // Zero is invalid, and bits outside the profile processors never
        // overlap the process affinity mask.
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    // No per-thread mask is stored; the previous mask is modeled as the
    // full profile mask, as `GetProcessAffinityMask` reports it.
    Ok(allowed)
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
    let mask = guest_processor_mask(&state.guest_profile);
    memory.write_u64(process_mask, mask).map_err(fault)?;
    memory.write_u64(system_mask, mask).map_err(fault)?;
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

pub(super) fn get_active_processor_count_typed(
    state: &ServicesState,
    group: u64,
) -> Result<u64, ExitReason> {
    let group = group as u32;
    if group == 0 || group == ALL_PROCESSOR_GROUPS {
        // All profile processors live in group zero.
        Ok(u64::from(guest_processors(&state.guest_profile)))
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
        // Mask of every profile processor: the modeled core and package
        // together contain the whole group-zero machine.
        memory
            .write_u64(at + 32, guest_processor_mask(&state.guest_profile))
            .map_err(fault)?;
        memory.write_u16(at + 40, 0).map_err(fault)?; // group zero
        at += PROCESSOR_ENTRY_SIZE;
    }
    Ok(1)
}

/// `GetLogicalProcessorInformation`: one `RelationProcessorCore` entry per
/// modeled processor (each carrying only that processor's bit, as on a
/// one-logical-processor-per-core machine) plus one
/// `RelationProcessorPackage` entry carrying the whole profile mask.
/// A guest enumerating cores by counting `RelationProcessorCore` entries
/// and popcounting their masks (the title's topology init does exactly
/// this) must see one core per processor; describing every entry with
/// the full mask instead reported a single eight-processor core.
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
    let processors = guest_processors(&state.guest_profile);
    let needed = (u64::from(processors) + 1) * LEGACY_PROCESSOR_ENTRY_SIZE;
    let capacity = u64::from(memory.read_u32(size_at).map_err(fault)?);
    memory.write_u32(size_at, needed as u32).map_err(fault)?;
    if capacity < needed {
        return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
    }
    for index in 0..=processors {
        let at = buffer + u64::from(index) * LEGACY_PROCESSOR_ENTRY_SIZE;
        let (mask, relationship) = if index < processors {
            (1u64 << index, RELATION_PROCESSOR_CORE)
        } else {
            (
                guest_processor_mask(&state.guest_profile),
                RELATION_PROCESSOR_PACKAGE,
            )
        };
        memory.write_u64(at, mask).map_err(fault)?;
        memory.write_u32(at + 8, relationship).map_err(fault)?;
        // The union at offset 16 stays zero: SMT is off for the modeled
        // cores, and the guest buffer is not assumed pre-zeroed.
        memory.write_bytes(at + 16, &[0; 16]).map_err(fault)?;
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

    #[test]
    fn default_profile_processors_follow_host_parallelism_capped() {
        let expected = std::thread::available_parallelism().map_or(1u32, |count| {
            count.get().min(DEFAULT_PROCESSOR_CAP as usize) as u32
        });
        assert_eq!(GuestSystemProfile::default().processors, expected);
        assert!((1..=DEFAULT_PROCESSOR_CAP).contains(&expected));
    }

    /// With an explicit four-processor profile, every processor query in
    /// this module must agree: count 4, masks `0b1111`, in-range masks
    /// accepted and out-of-range masks rejected. CPUID leaf 1 EBX bits
    /// 23:16 separately encode the default-profile count the title path
    /// runs with (the CPU engine has no profile input).
    #[test]
    fn processor_queries_agree_on_the_configured_count() {
        use crate::memory::MemoryPermissions;
        use crate::services::MockClock;
        use std::sync::Arc;

        const BASE: u64 = 0x5_0000;
        const MASK: u64 = 0b1111;
        let mut state = ServicesState::new(Arc::new(MockClock::new(0)));
        state.guest_profile = GuestSystemProfile { processors: 4 };
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("map processor query outputs");

        // GetSystemInfo: count at +32, active mask at +24.
        get_system_info_typed(&state, &mut memory, BASE).expect("system info");
        assert_eq!(memory.read_u32(BASE + 32).expect("count"), 4);
        assert_eq!(memory.read_u64(BASE + 24).expect("mask"), MASK);

        // GetActiveProcessorCount: group zero and ALL_PROCESSOR_GROUPS
        // only; any other group is empty.
        assert_eq!(
            get_active_processor_count_typed(&state, 0).expect("group 0"),
            4
        );
        assert_eq!(
            get_active_processor_count_typed(&state, u64::from(ALL_PROCESSOR_GROUPS))
                .expect("all groups"),
            4
        );
        assert_eq!(
            get_active_processor_count_typed(&state, 7).expect("group 7"),
            0
        );

        // GetProcessAffinityMask: process and system masks are the profile mask.
        assert_eq!(
            get_process_affinity_mask_typed(
                &state,
                &mut memory,
                0,
                u64::MAX,
                BASE + 0x100,
                BASE + 0x108,
            )
            .expect("affinity masks"),
            1
        );
        assert_eq!(memory.read_u64(BASE + 0x100).expect("process mask"), MASK);
        assert_eq!(memory.read_u64(BASE + 0x108).expect("system mask"), MASK);

        // SetThreadAffinityMask: a subset of the profile mask succeeds and
        // reports the previous (full) mask; zero and outside bits fail.
        assert_eq!(
            set_thread_affinity_mask_typed(&state, 0, 0b0101).expect("subset mask"),
            MASK
        );
        assert_eq!(
            set_thread_affinity_mask_typed(&state, 0, MASK).expect("full mask"),
            MASK
        );
        assert_eq!(
            set_thread_affinity_mask_typed(&state, 0, 1 << 4).expect("outside"),
            0
        );
        assert_eq!(
            set_thread_affinity_mask_typed(&state, 0, 0).expect("zero"),
            0
        );

        // GetCurrentProcessorNumber: virtual processor zero, which is
        // inside the profile mask and below the active count.
        let current = get_current_processor_number_typed(&state).expect("current");
        assert_eq!(current, 0);
        assert!(current < 4 && (MASK >> current) & 1 == 1);

        // Logical-processor information: the Ex form reports one core
        // entry and one package entry, each covering all four
        // processors; the legacy form reports one core entry per
        // processor (single-bit masks) plus the package entry.
        memory.write_u32(BASE + 0x200, 96).expect("ex size");
        assert_eq!(
            get_logical_processor_information_ex_typed(
                &state,
                &mut memory,
                0,
                u64::from(RELATION_ALL),
                BASE + 0x300,
                BASE + 0x200,
            )
            .expect("logical ex"),
            1
        );
        assert_eq!(memory.read_u64(BASE + 0x300 + 32).expect("core mask"), MASK);
        assert_eq!(
            memory
                .read_u64(BASE + 0x300 + 48 + 32)
                .expect("package mask"),
            MASK
        );
        // Legacy: capacity 96 is too small now (4 cores + package needs
        // 160 bytes), so the size query answers the needed size with
        // ERROR_INSUFFICIENT_BUFFER; a full buffer then enumerates one
        // single-bit core entry per processor plus the package entry.
        memory.write_u32(BASE + 0x200, 96).expect("legacy size");
        assert_eq!(
            get_logical_processor_information_typed(
                &state,
                &mut memory,
                0,
                BASE + 0x300,
                BASE + 0x200
            )
            .expect("logical legacy too small"),
            0
        );
        assert_eq!(
            memory.read_u32(BASE + 0x200).expect("legacy needed"),
            5 * LEGACY_PROCESSOR_ENTRY_SIZE as u32
        );
        memory
            .write_u32(BASE + 0x200, 5 * LEGACY_PROCESSOR_ENTRY_SIZE as u32)
            .expect("legacy size");
        assert_eq!(
            get_logical_processor_information_typed(
                &state,
                &mut memory,
                0,
                BASE + 0x300,
                BASE + 0x200
            )
            .expect("logical legacy"),
            1
        );
        for index in 0..4u64 {
            let at = BASE + 0x300 + index * LEGACY_PROCESSOR_ENTRY_SIZE;
            assert_eq!(
                memory.read_u64(at).expect("legacy core mask"),
                1u64 << index,
                "legacy core entry {index}"
            );
            assert_eq!(
                memory.read_u32(at + 8).expect("legacy core relationship"),
                RELATION_PROCESSOR_CORE,
                "legacy core relationship {index}"
            );
        }
        let package_at = BASE + 0x300 + 4 * LEGACY_PROCESSOR_ENTRY_SIZE;
        assert_eq!(
            memory.read_u64(package_at).expect("legacy package mask"),
            MASK
        );
        assert_eq!(
            memory
                .read_u32(package_at + 8)
                .expect("legacy package relationship"),
            RELATION_PROCESSOR_PACKAGE
        );

        // CPUID leaf 1 EBX: bits 23:16 are the logical-processor count of
        // the default profile; brand/APIC fields stay zero.
        let ebx = crate::cpu::cpuid(1, 0)[1];
        assert_eq!(ebx >> 16, GuestSystemProfile::default().processors);
        assert_eq!(ebx & 0xff, 0, "EBX bits 7:0");
        assert_eq!(ebx >> 24, 0, "EBX bits 31:24 initial APIC id");
    }
}
