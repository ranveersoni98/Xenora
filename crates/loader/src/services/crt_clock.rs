// SPDX-License-Identifier: GPL-3.0-or-later

//! The C time services of package 5 of #459.
//!
//! The arithmetic is exact: the civil calendar conversions are Howard
//! Hinnant's `days_from_civil` and `civil_from_days`, which are public
//! domain, re-derived here from his paper "chrono-Compatible Low-Level
//! Date Algorithms" rather than copied from any emulator.
//!
//! The one honest clock the emulator has is the injected [`Clock`], and
//! it reads UTC. What zone the machine stands in is not something Xenora
//! can answer, so every local-time service is the UTC one, and the docs
//! say so. `tm_isdst` is always 0, and `mktime` composes what `gmtime`
//! breaks down.

use super::crt::set_errno;
use super::crt_files::EINVAL;
use super::crt_streams::{c_string, fault};
use super::threads::MAX_THREADS;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::collections::BTreeMap;

/// Seconds in a day; the conversions count in days.
const SECONDS_PER_DAY: i64 = 86_400;

/// The last second `_gmtime64` accepts: 23:59:59, December 31, 3000 UTC,
/// per the Microsoft page.
const MAX_CRT_TIME: i64 = 32_535_215_999;

/// Upper conversion bound used by the Windows SDK 10.0.22621 UCRT for
/// 64-bit secure local time: 07:59:59, January 19, 3001 UTC. The public
/// SDK comment records the intended January 18 boundary and its historical
/// eight-hour PST error; `_time64` uses the same cutoff.
pub(super) const MAX_UCRT_TIME64: i64 = 32_536_799_999;

/// `_gmtime64_s` has to accept the slightly wider interval that a local-time
/// conversion can produce after applying the documented extreme zone and DST
/// adjustments: twelve hours before the epoch through fourteen hours after
/// the 64-bit bound. These are validation bounds for that secure export, not
/// a change to the non-secure `_gmtime64` contract above.
const MIN_SECURE_GMTIME: i64 = -12 * 3600;
const MAX_SECURE_GMTIME: i64 = MAX_UCRT_TIME64 + 14 * 3600;

/// The main TEB plus the scheduler's fixed pool of 2 * MAX_THREADS worker TEBs.
/// Worker slots reuse their TEB addresses, so this bounds retained storage
/// over the lifetime of the process, not just for simultaneously live threads.
const MAX_TM_BUFFERS: usize = 1 + 2 * MAX_THREADS;

/// Bound the amount of guest format text processed by either entry point.
const MAX_TIME_FORMAT_UNITS: u64 = 65_536;

/// The nine fields of `struct tm`, in the order the CRT lays them out.
#[derive(Clone, Copy, Default)]
struct Tm {
    sec: i32,
    min: i32,
    hour: i32,
    mday: i32,
    mon: i32,
    year: i32,
    wday: i32,
    yday: i32,
    isdst: i32,
}

impl Tm {
    /// The secure CRT's failure sentinel: all nine fields are -1.
    fn invalid() -> Self {
        Self {
            sec: -1,
            min: -1,
            hour: -1,
            mday: -1,
            mon: -1,
            year: -1,
            wday: -1,
            yday: -1,
            isdst: -1,
        }
    }

    fn read(memory: &GuestMemory, address: u64) -> Result<Self, crate::memory::MemoryError> {
        // One 36-byte read resolves the region once for all nine fields;
        // the per-field reads repeated that resolution nine times.
        let mut raw = [0u8; 36];
        memory.read_bytes(address, &mut raw)?;
        Ok(Self {
            sec: tm_field(&raw, 0),
            min: tm_field(&raw, 1),
            hour: tm_field(&raw, 2),
            mday: tm_field(&raw, 3),
            mon: tm_field(&raw, 4),
            year: tm_field(&raw, 5),
            wday: tm_field(&raw, 6),
            yday: tm_field(&raw, 7),
            isdst: tm_field(&raw, 8),
        })
    }

    fn write(
        &self,
        memory: &mut GuestMemory,
        address: u64,
    ) -> Result<(), crate::memory::MemoryError> {
        let fields = [
            self.sec, self.min, self.hour, self.mday, self.mon, self.year, self.wday, self.yday,
            self.isdst,
        ];
        let mut raw = [0u8; 36];
        for (index, field) in fields.iter().enumerate() {
            raw[4 * index..4 * index + 4].copy_from_slice(&field.to_le_bytes());
        }
        memory.write_bytes(address, &raw)
    }

    fn can_format(&self) -> bool {
        (0..=59).contains(&self.sec)
            && (0..=59).contains(&self.min)
            && (0..=23).contains(&self.hour)
            && (1..=31).contains(&self.mday)
            && (0..=11).contains(&self.mon)
            && (0..=6).contains(&self.wday)
            && (0..=365).contains(&self.yday)
    }

    /// Seconds since the epoch, the inverse of `break_down`. Fields outside
    /// their usual range are meaningful: the CRT normalizes them, and the
    /// arithmetic below does too, because the month count is folded into
    /// the year before the days are counted.
    fn compose(&self) -> i64 {
        let year = i64::from(self.year) + 1900 + i64::from(self.mon).div_euclid(12);
        let month = i64::from(self.mon).rem_euclid(12) + 1;
        let days = days_from_civil(year, month, i64::from(self.mday));
        days * SECONDS_PER_DAY
            + i64::from(self.hour) * 3600
            + i64::from(self.min) * 60
            + i64::from(self.sec)
    }
}

/// One `int` field of a serialized `struct tm`.
fn tm_field(raw: &[u8; 36], index: usize) -> i32 {
    i32::from_le_bytes(
        raw[4 * index..4 * index + 4]
            .try_into()
            .expect("four-byte tm field"),
    )
}

/// Days since 1970-01-01 of `year-month-day` in the proleptic Gregorian
/// calendar. `month` counts from 1. Hinnant's `days_from_civil`.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// `(year, month, day)`, the inverse of `days_from_civil`. `month` counts
/// from 1. Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // The year counts from March: the month index is 0 for March.
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

/// Breaks `time` down in UTC. `tm_isdst` is 0: the clock has no daylight
/// saving, as it has no zone.
fn break_down(time: i64) -> Tm {
    let days = time.div_euclid(SECONDS_PER_DAY);
    let seconds = time.rem_euclid(SECONDS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let yday = days - days_from_civil(year, 1, 1);
    Tm {
        sec: (seconds % 60) as i32,
        min: ((seconds / 60) % 60) as i32,
        hour: (seconds / 3600) as i32,
        mday: day as i32,
        mon: (month - 1) as i32,
        year: (year - 1900) as i32,
        // 1970-01-01 was a Thursday, the fourth day counting from Sunday.
        wday: (days + 4).rem_euclid(7) as i32,
        yday: yday as i32,
        isdst: 0,
    }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAYS_LONG: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_LONG: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The fixed 25-byte body of `asctime`: 24 characters plus the newline.
/// The 26th byte of the documented buffer is the terminator.
#[derive(Default)]
struct AsciiBody {
    bytes: [u8; 25],
    len: usize,
}

impl std::fmt::Write for AsciiBody {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        let end = self.len.checked_add(text.len()).ok_or(std::fmt::Error)?;
        let destination = self.bytes.get_mut(self.len..end).ok_or(std::fmt::Error)?;
        destination.copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// The shape `asctime` writes: `Www Mmm dd hh:mm:ss yyyy` and a newline,
/// 24 characters, with the day of the month padded with a space. The
/// result is the full 26-byte documented buffer, or `None` when the text
/// (a year wider than four digits, say) does not fit it.
fn ascii_time(tm: &Tm) -> Option<[u8; 26]> {
    let weekday = usize::try_from(tm.wday).ok().filter(|day| *day < 7)?;
    let month = usize::try_from(tm.mon).ok().filter(|month| *month < 12)?;
    let mut body = AsciiBody::default();
    use std::fmt::Write as _;
    write!(
        body,
        "{} {} {:2} {:02}:{:02}:{:02} {}\n",
        WEEKDAYS[weekday],
        MONTHS[month],
        tm.mday,
        tm.hour,
        tm.min,
        tm.sec,
        tm.year + 1900,
    )
    .ok()?;
    let mut text = [0u8; 26];
    text[..body.len].copy_from_slice(&body.bytes[..body.len]);
    Some(text)
}

/// The CRT time conversion buffers. Both the broken-down time and the
/// asctime/ctime text buffer are shared by the calls within one guest thread
/// and independent between guest threads, matching the UCRT's per-thread data
/// block (`__acrt_ptd` holds `_gmtime_buffer`, `_asctime_buffer` and
/// `_wasctime_buffer`).
#[derive(Default)]
pub(crate) struct ClockServices {
    tm_by_teb: BTreeMap<u64, u64>,
    ascii_by_teb: BTreeMap<u64, u64>,
}

impl ClockServices {
    fn tm_static(&mut self, memory: &mut GuestMemory, teb: u64) -> Result<u64, MemoryError> {
        if let Some(&address) = self.tm_by_teb.get(&teb) {
            return Ok(address);
        }
        if self.tm_by_teb.len() >= MAX_TM_BUFFERS {
            return Err(MemoryError::AllocationFailed);
        }

        // The heap buffer belongs to the process and stays available when
        // the scheduler reuses a TEB. Conversion replaces all nine fields
        // before the new caller receives the address.
        let address = memory.map_heap_allocation(PROCESS_HEAP, 36)?;
        self.tm_by_teb.insert(teb, address);
        Ok(address)
    }

    fn ascii_static(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
    ) -> Result<u64, crate::memory::MemoryError> {
        if let Some(&address) = self.ascii_by_teb.get(&teb) {
            return Ok(address);
        }
        if self.ascii_by_teb.len() >= MAX_TM_BUFFERS {
            return Err(MemoryError::AllocationFailed);
        }
        let address = memory.map_heap_allocation(PROCESS_HEAP, 26)?;
        self.ascii_by_teb.insert(teb, address);
        Ok(address)
    }

    /// `_gmtime64` and `gmtime`, and `_localtime64` and `localtime`: the
    /// same arithmetic here, as the machine's local time is UTC. Null or
    /// out-of-range times are `EINVAL` with a null return.
    pub(super) fn break_time(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
        time_address: u64,
    ) -> Result<u64, ExitReason> {
        if time_address == 0 {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(0);
        }
        let time = memory.read_u64(time_address).map_err(fault)? as i64;
        if !(0..=MAX_CRT_TIME).contains(&time) {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(0);
        }
        let tm = break_down(time);
        let buffer = self.tm_static(memory, teb).map_err(fault)?;
        tm.write(memory, buffer).map_err(fault)?;
        Ok(buffer)
    }

    /// `_mktime64` and `mktime`: the inverse. Years outside the CRT's
    /// 1970-to-3000 range fail with `EINVAL` and -1.
    pub(super) fn compose_time(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
        tm_address: u64,
    ) -> Result<u64, ExitReason> {
        if tm_address == 0 {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(u64::MAX);
        }
        let tm = Tm::read(memory, tm_address).map_err(fault)?;
        let year = i64::from(tm.year) + 1900 + i64::from(tm.mon).div_euclid(12);
        if !(1970..=3000).contains(&year) {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(u64::MAX);
        }
        let time = tm.compose();
        if !(0..=MAX_CRT_TIME).contains(&time) {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(u64::MAX);
        }
        // The CRT normalizes the caller's fields and fills in the day of
        // the week and year.
        break_down(time).write(memory, tm_address).map_err(fault)?;
        Ok(time as u64)
    }

    pub(super) fn compose_time_private(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
        tm_address: u64,
    ) -> Result<u64, ExitReason> {
        if tm_address == 0 {
            let _ = super::phoenix_private_crt::set_errno(memory, teb, EINVAL);
            return Ok(u64::MAX);
        }
        let tm = Tm::read(memory, tm_address).map_err(fault)?;
        let year = i64::from(tm.year) + 1900 + i64::from(tm.mon).div_euclid(12);
        if !(1970..=3000).contains(&year) {
            let _ = super::phoenix_private_crt::set_errno(memory, teb, EINVAL);
            return Ok(u64::MAX);
        }
        let time = tm.compose();
        if !(0..=MAX_CRT_TIME).contains(&time) {
            let _ = super::phoenix_private_crt::set_errno(memory, teb, EINVAL);
            return Ok(u64::MAX);
        }
        // The CRT normalizes the caller's fields and fills in the day of
        // the week and year.
        break_down(time).write(memory, tm_address).map_err(fault)?;
        Ok(time as u64)
    }

    /// `asctime` into the calling thread's static buffer. Out-of-range fields
    /// are `EINVAL` with a null return, per the Microsoft page.
    pub(super) fn ascii_time(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
        tm_address: u64,
    ) -> Result<u64, ExitReason> {
        if tm_address == 0 {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(0);
        }
        let tm = Tm::read(memory, tm_address).map_err(fault)?;
        // The Microsoft page fails out-of-range fields; the year itself is
        // formatted as the number it is.
        let valid = (0..=59).contains(&tm.sec)
            && (0..=59).contains(&tm.min)
            && (0..=23).contains(&tm.hour)
            && (1..=31).contains(&tm.mday)
            && (0..=11).contains(&tm.mon)
            && (0..=6).contains(&tm.wday)
            && (0..=365).contains(&tm.yday);
        if !valid {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(0);
        }
        let Some(bytes) = ascii_time(&tm) else {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(0);
        };
        let buffer = self.ascii_static(memory, teb).map_err(fault)?;
        memory.write_bytes(buffer, &bytes).map_err(fault)?;
        Ok(buffer)
    }

    /// `_ctime64` and `ctime`: `asctime` of the broken-down time, in one
    /// call, sharing the same static buffer.
    pub(super) fn ascii_clock(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
        time_address: u64,
    ) -> Result<u64, ExitReason> {
        let buffer = self.break_time(memory, teb, time_address)?;
        if buffer == 0 {
            return Ok(0);
        }
        self.ascii_time(memory, teb, buffer)
    }

    /// `asctime_s`: the checked form. Errors empty the buffer's first byte
    /// and return the error number, which is also the errno.
    pub(super) fn ascii_time_s(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
        buffer: u64,
        size: u64,
        tm_address: u64,
    ) -> Result<u64, ExitReason> {
        let fail = |memory: &mut GuestMemory, teb: u64| {
            if buffer != 0 && size > 0 {
                let _ = memory.write_bytes(buffer, &[0]);
            }
            let _ = set_errno(memory, teb, EINVAL);
            u64::from(EINVAL)
        };
        if buffer == 0 || size < 26 || tm_address == 0 {
            return Ok(fail(memory, teb));
        }
        let tm = Tm::read(memory, tm_address).map_err(fault)?;
        let Some(bytes) = ascii_time(&tm) else {
            return Ok(fail(memory, teb));
        };
        memory.write_bytes(buffer, &bytes).map_err(fault)?;
        Ok(0)
    }

    /// `_ctime64_s` and `ctime_s`.
    pub(super) fn ascii_clock_s(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
        buffer: u64,
        size: u64,
        time_address: u64,
    ) -> Result<u64, ExitReason> {
        let scratch = self.break_time(memory, teb, time_address)?;
        // A null result takes the same destination-clearing path as asctime_s.
        self.ascii_time_s(memory, teb, buffer, size, scratch)
    }

    /// Formats the supported C-locale conversions and copies unknown
    /// conversions verbatim. Returns the length without the terminator, or
    /// 0 with no output write when the result does not fit.
    pub(super) fn format_time(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
        out: u64,
        size: u64,
        format: u64,
        tm_address: u64,
    ) -> Result<u64, ExitReason> {
        if out == 0 || format == 0 || tm_address == 0 {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(0);
        }
        let tm = Tm::read(memory, tm_address).map_err(fault)?;
        if !tm.can_format() {
            let _ = set_errno(memory, teb, EINVAL);
            return Ok(0);
        }
        let format_bytes = c_string(memory, format, MAX_TIME_FORMAT_UNITS).map_err(fault)?;
        let mut bytes = render_strftime(&format_bytes, &tm);
        if bytes.len() + 1 > size as usize {
            return Ok(0);
        }
        bytes.push(0);
        memory.write_bytes(out, &bytes).map_err(fault)?;
        Ok((bytes.len() - 1) as u64)
    }
}

/// The non-callback outcome of one secure time conversion.
pub(super) enum SecureTimeResult {
    /// Return this errno_t value to the caller immediately.
    Return(u64),
    /// A documented null parameter: dispatch the invalid-parameter handler,
    /// then apply the error result when that handler returns.
    InvalidParameter,
}

/// `_gmtime64_s` and `_localtime64_s`. Both write into the caller-provided
/// structure rather than the non-secure functions' thread-local buffer. A
/// rejected value clears all nine fields to -1 and sets errno without using
/// the invalid-parameter handler; a null destination or source is left for
/// the callback-aware caller. The machine's local-time policy is UTC, so the
/// local form uses the same calendar conversion and keeps `tm_isdst` zero.
pub(super) fn convert_time_s(
    memory: &mut GuestMemory,
    teb: u64,
    output: u64,
    input: u64,
    local_time: bool,
) -> Result<SecureTimeResult, ExitReason> {
    if output == 0 {
        return Ok(SecureTimeResult::InvalidParameter);
    }
    Tm::invalid().write(memory, output).map_err(fault)?;
    if input == 0 {
        return Ok(SecureTimeResult::InvalidParameter);
    }

    let time = memory.read_u64(input).map_err(fault)? as i64;
    let (minimum, maximum) = if local_time {
        (0, MAX_UCRT_TIME64)
    } else {
        (MIN_SECURE_GMTIME, MAX_SECURE_GMTIME)
    };
    if !(minimum..=maximum).contains(&time) {
        set_errno(memory, teb, EINVAL)?;
        return Ok(SecureTimeResult::Return(u64::from(EINVAL)));
    }

    break_down(time).write(memory, output).map_err(fault)?;
    Ok(SecureTimeResult::Return(0))
}

/// `wcsftime` uses the supported C-locale conversions and copies literal
/// UTF-16 code units unchanged. `None` requests the CRT invalid-parameter
/// handler. A valid result that does not fit returns `Some(0)`.
pub(super) fn format_wide_time(
    memory: &mut GuestMemory,
    out: u64,
    size: u64,
    format: u64,
    tm_address: u64,
) -> Result<Option<u64>, ExitReason> {
    if out == 0 || format == 0 || tm_address == 0 {
        return Ok(None);
    }
    let tm = Tm::read(memory, tm_address).map_err(fault)?;
    if !tm.can_format() {
        return Ok(None);
    }

    let mut units = Vec::new();
    for index in 0..=MAX_TIME_FORMAT_UNITS {
        let address = format
            .checked_add(2 * index)
            .ok_or_else(|| fault(MemoryError::Overflow))?;
        let unit = memory.read_u16(address).map_err(fault)?;
        if unit == 0 {
            break;
        }
        if index == MAX_TIME_FORMAT_UNITS {
            return Ok(None);
        }
        units.push(unit);
    }

    let mut wide = Vec::with_capacity(units.len());
    let mut units = units.into_iter();
    while let Some(unit) = units.next() {
        if unit != u16::from(b'%') {
            wide.push(unit);
            continue;
        }
        let mut conversion = units.next();
        let alternate = conversion == Some(u16::from(b'#'));
        if alternate {
            conversion = units.next();
        }
        let Some(conversion) = conversion.and_then(|unit| u8::try_from(unit).ok()) else {
            return Ok(None);
        };
        if !append_strftime_conversion(&mut WideText(&mut wide), conversion, alternate, &tm) {
            return Ok(None);
        }
    }

    let length = wide.len() as u64;
    if length >= size {
        return Ok(Some(0));
    }
    let bytes: Vec<_> = wide
        .into_iter()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    memory.write_bytes(out, &bytes).map_err(fault)?;
    Ok(Some(length))
}

/// A `fmt::Write` sink appending C-locale text to a narrow byte buffer, so
/// conversions format in place instead of through a temporary `String`.
struct ByteText<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for ByteText<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.0.extend_from_slice(text.as_bytes());
        Ok(())
    }
}

/// The wide counterpart: conversion text is ASCII, but encode it as UTF-16
/// so a future non-ASCII conversion stays correct.
struct WideText<'a>(&'a mut Vec<u16>);

impl std::fmt::Write for WideText<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.0.extend(text.encode_utf16());
        Ok(())
    }
}

/// Renders the strftime conversions without recoding literal format bytes.
fn render_strftime(format: &[u8], tm: &Tm) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(format.len());
    let mut index = 0;
    while index < format.len() {
        if format[index] != b'%' {
            bytes.push(format[index]);
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        if index >= format.len() {
            break;
        }
        let alternate = format[index] == b'#';
        index += usize::from(alternate);
        if let Some(&conversion) = format.get(index) {
            index += 1;
            let checkpoint = bytes.len();
            if append_strftime_conversion(&mut ByteText(&mut bytes), conversion, alternate, tm) {
                continue;
            }
            // A failed conversion is copied verbatim; drop any partial text.
            bytes.truncate(checkpoint);
        }
        bytes.extend_from_slice(&format[start..index]);
    }
    bytes
}

/// Appends one of the supported synthetic C-locale calendar conversions.
fn append_strftime_conversion(
    out: &mut impl std::fmt::Write,
    conversion: u8,
    alternate: bool,
    tm: &Tm,
) -> bool {
    // The supported Microsoft # forms either drop leading padding or use
    // the ordinary representation. Long dates need a different layout.
    if alternate
        && !matches!(
            conversion,
            b'd' | b'D'
                | b'e'
                | b'F'
                | b'H'
                | b'I'
                | b'j'
                | b'm'
                | b'M'
                | b'r'
                | b'R'
                | b'S'
                | b'T'
                | b'U'
                | b'V'
                | b'W'
                | b'y'
                | b'Y'
                | b'a'
                | b'A'
                | b'b'
                | b'B'
                | b'g'
                | b'G'
                | b'h'
                | b'n'
                | b'p'
                | b't'
                | b'u'
                | b'w'
                | b'X'
                | b'z'
                | b'Z'
                | b'%'
        )
    {
        return false;
    }
    // Microsoft ignores # on the locale's ordinary time representation.
    let width = if alternate && conversion != b'X' {
        0
    } else {
        2
    };
    let day_of_year_width = if alternate { 0 } else { 3 };
    let weekday = usize::try_from(tm.wday).unwrap_or(0).min(6);
    let month = usize::try_from(tm.mon).unwrap_or(0).min(11);
    let year = i64::from(tm.year) + 1900;
    let hour_12 = match tm.hour % 12 {
        0 => 12,
        hour => hour,
    };
    let period = if tm.hour < 12 { "AM" } else { "PM" };
    match conversion {
        b'a' => out.write_str(WEEKDAYS[weekday]),
        b'A' => out.write_str(WEEKDAYS_LONG[weekday]),
        b'b' | b'h' => out.write_str(MONTHS[month]),
        b'B' => out.write_str(MONTHS_LONG[month]),
        b'C' => write!(out, "{:02}", year / 100),
        b'c' => write!(
            out,
            "{} {} {:2} {:02}:{:02}:{:02} {}",
            WEEKDAYS[weekday], MONTHS[month], tm.mday, tm.hour, tm.min, tm.sec, year
        ),
        b'd' => write!(out, "{:0width$}", tm.mday),
        b'e' => write!(out, "{:width$}", tm.mday),
        b'F' => write!(out, "{year}-{:02}-{:02}", tm.mon + 1, tm.mday),
        b'G' | b'g' | b'V' => {
            let (iso_year, iso_week) = iso_week_date(tm);
            match conversion {
                b'G' => write!(out, "{iso_year:04}"),
                b'g' => write!(out, "{:02}", iso_year.rem_euclid(100)),
                _ => write!(out, "{iso_week:0width$}"),
            }
        }
        b'H' => write!(out, "{:0width$}", tm.hour),
        b'I' => write!(out, "{hour_12:0width$}"),
        b'j' => write!(out, "{:0day_of_year_width$}", tm.yday + 1),
        b'm' => write!(out, "{:0width$}", tm.mon + 1),
        b'M' => write!(out, "{:0width$}", tm.min),
        b'p' => out.write_str(period),
        b'r' => write!(
            out,
            "{hour_12:0width$}:{:02}:{:02} {period}",
            tm.min, tm.sec
        ),
        b'R' => write!(out, "{:0width$}:{:02}", tm.hour, tm.min),
        b'S' => write!(out, "{:0width$}", tm.sec),
        b'U' => write!(out, "{:0width$}", week_of_year(tm, 0)),
        b'u' => write!(out, "{}", iso_weekday(tm)),
        b'w' => write!(out, "{weekday}"),
        b'W' => write!(out, "{:0width$}", week_of_year(tm, 1)),
        b'D' | b'x' => write!(
            out,
            "{:0width$}/{:02}/{:02}",
            tm.mon + 1,
            tm.mday,
            year % 100
        ),
        b'T' | b'X' => write!(out, "{:0width$}:{:02}:{:02}", tm.hour, tm.min, tm.sec),
        b'y' => write!(out, "{:0width$}", year % 100),
        b'Y' => write!(out, "{year}"),
        b'z' => out.write_str("+0000"),
        b'Z' => out.write_str("UTC"),
        b'n' => out.write_char('\n'),
        b't' => out.write_char('\t'),
        b'%' => out.write_char('%'),
        _ => return false,
    }
    .is_ok()
}

fn iso_weekday(tm: &Tm) -> i64 {
    if tm.wday == 0 { 7 } else { i64::from(tm.wday) }
}

fn iso_week_date(tm: &Tm) -> (i64, i64) {
    let year = i64::from(tm.year) + 1900;
    let day = days_from_civil(year, 1, 1) + i64::from(tm.yday);
    // The week's Thursday belongs to the year that owns the week.
    let thursday = day + 4 - iso_weekday(tm);
    let (iso_year, _, _) = civil_from_days(thursday);
    let week = (thursday - days_from_civil(iso_year, 1, 1)) / 7 + 1;
    (iso_year, week)
}

/// The week number for `%U` (first Sunday starts week 1) or `%W` (first
/// Monday). `first` is the weekday that starts a week: 0 or 1.
fn week_of_year(tm: &Tm, first: i32) -> i32 {
    // Days before the first `first`-weekday of the year count as week 0.
    let offset = (tm.wday - tm.yday).rem_euclid(7);
    let first_of_year = if first == 0 {
        // Days up to and including the first Sunday.
        (7 - offset) % 7
    } else {
        (8 - offset) % 7
    };
    if tm.yday < first_of_year {
        0
    } else {
        1 + (tm.yday - first_of_year) / 7
    }
}

impl crate::services::ServicesState {
    pub(crate) fn crt_clock(&self) -> std::sync::MutexGuard<'_, ClockServices> {
        self.crt_clock.lock().expect("CRT clock state")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_tm(memory: &mut GuestMemory, second: i32) -> u64 {
        let address = memory
            .map_heap_allocation(PROCESS_HEAP, 36)
            .expect("tm allocation");
        Tm {
            sec: second,
            min: 0,
            hour: 0,
            mday: 1,
            mon: 0,
            year: 100,
            wday: 6,
            yday: 0,
            isdst: 0,
        }
        .write(memory, address)
        .expect("tm write");
        address
    }

    fn text(memory: &GuestMemory, address: u64) -> String {
        let mut bytes = [0u8; 25];
        memory.read_bytes(address, &mut bytes).expect("asctime text");
        String::from_utf8(bytes.to_vec()).expect("ascii")
    }

    #[test]
    fn asctime_buffer_is_independent_per_guest_thread() {
        let mut memory = GuestMemory::new();
        let mut clock = ClockServices::default();
        let first_tm = write_tm(&mut memory, 1);
        let second_tm = write_tm(&mut memory, 2);

        let first = clock.ascii_time(&mut memory, 0x1000, first_tm).unwrap();
        let second = clock.ascii_time(&mut memory, 0x2000, second_tm).unwrap();
        assert_ne!(first, second, "two guest threads must not share one buffer");
        assert!(text(&memory, first).contains("00:00:01"));
        assert!(text(&memory, second).contains("00:00:02"));

        // A later conversion on one thread keeps its own buffer and leaves
        // the other thread's text untouched.
        let first_again_tm = write_tm(&mut memory, 3);
        assert_eq!(
            clock.ascii_time(&mut memory, 0x1000, first_again_tm).unwrap(),
            first
        );
        assert!(text(&memory, first).contains("00:00:03"));
        assert!(text(&memory, second).contains("00:00:02"));
    }
}
