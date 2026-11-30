// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded en-US date and time formatting through the guest import table.
//!
//! `GetDateFormatEx` and `GetTimeFormatEx` format a caller-supplied
//! `SYSTEMTIME` with either Xenora's numeric short-date/long-time pictures or
//! an explicit picture built from numeric fields, quoted literals and escapes.
//! Field names that need locale data Xenora does not model (month and weekday
//! names, eras, calendars) are refused with `ERROR_INVALID_PARAMETER` rather
//! than rendered with a fabricated string. The modelled locale is en-US; any
//! other locale name is refused in the same way.
//!
//! Layouts, flags and return values come from the public `GetDateFormatEx` and
//! `GetTimeFormatEx` documentation and `datetimeapi.h`. The results are guest
//! formatting behaviour, not a claim about Xbox or Microsoft binary parity.

use std::sync::Arc;

use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::services::ServicesState;

const DATE_API: &str = "api-ms-win-core-datetime-l1-1-1.dll";
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const LOCALE_NOUSEROVERRIDE: u32 = 0x8000_0000;
const DATE_SHORTDATE: u32 = 0x0000_0001;
const DATE_LONGDATE: u32 = 0x0000_0002;
const DATE_USE_ALT_CALENDAR: u32 = 0x0000_0004;
const TIME_NOSECONDS: u32 = 0x0000_0002;
const TIME_NOTIMEMARKER: u32 = 0x0000_0004;
const TIME_FORCE24HOURFORMAT: u32 = 0x0000_0008;
const QUOTE: u16 = b'\'' as u16;
const BACKSLASH: u16 = b'\\' as u16;

/// A little-endian `SYSTEMTIME`: year, month, day of week, day, hour, minute,
/// second and millisecond.
type SystemTime = [u16; 8];

fn read_time(memory: &crate::memory::GuestMemory, address: u64) -> Result<SystemTime, ExitReason> {
    let mut fields = [0u16; 8];
    for (index, field) in fields.iter_mut().enumerate() {
        *field = memory
            .read_u16(address + index as u64 * 2)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(fields)
}

/// Reads a NUL-terminated locale or format picture. A missing pointer means
/// "use Xenora's en-US defaults" for callers that document it as optional.
fn read_wide(memory: &crate::memory::GuestMemory, address: u64) -> Result<Vec<u16>, ExitReason> {
    if address == 0 {
        return Ok(Vec::new());
    }
    let mut units = Vec::new();
    for index in 0..256u64 {
        let unit = memory
            .read_u16(address + index * 2)
            .map_err(ExitReason::MemoryFault)?;
        if unit == 0 {
            return Ok(units);
        }
        units.push(unit);
    }
    Err(ExitReason::MemoryFault(
        crate::memory::MemoryError::UnmappedAddress(address),
    ))
}

fn locale_is_supported(
    memory: &crate::memory::GuestMemory,
    address: u64,
) -> Result<bool, ExitReason> {
    let name = read_wide(memory, address)?;
    if name.is_empty() {
        return Ok(true);
    }
    let ascii: Vec<u8> = name.iter().map(|unit| *unit as u8).collect();
    Ok(ascii.eq_ignore_ascii_case(b"en-us"))
}

fn is_leap_year(year: u16) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn date_is_valid(fields: SystemTime) -> bool {
    let [year, month, _, day, ..] = fields;
    if year == 0 || year > 9999 || !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let days = match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    day <= days
}

fn time_is_valid(fields: SystemTime) -> bool {
    let [_, _, _, _, hour, minute, second, millis] = fields;
    hour <= 23 && minute <= 59 && second <= 59 && millis <= 999
}

fn push_number(output: &mut Vec<u16>, value: u16, width: usize) {
    let digits = value.to_string();
    let padding = width.saturating_sub(digits.len());
    output.extend(std::iter::repeat_n(u16::from(b'0'), padding));
    output.extend(digits.bytes().map(u16::from));
}

/// Appends a numeric date field. Counts of three or more need month/day names
/// and are refused, as are counts the numeric fields cannot satisfy.
fn push_date_field(
    output: &mut Vec<u16>,
    field: u8,
    count: usize,
    fields: SystemTime,
) -> Result<(), ()> {
    let [year, month, _, day, ..] = fields;
    match field {
        b'y' => match count {
            1 => push_number(output, year, 1),
            2 => push_number(output, year % 100, 2),
            3 | 4 => push_number(output, year, 4),
            _ => return Err(()),
        },
        b'M' => match count {
            1 => push_number(output, month, 1),
            2 => push_number(output, month, 2),
            _ => return Err(()),
        },
        b'd' => match count {
            1 => push_number(output, day, 1),
            2 => push_number(output, day, 2),
            _ => return Err(()),
        },
        _ => return Err(()),
    }
    Ok(())
}

/// Appends a numeric time field or the en-US AM/PM marker. Fields that need
/// names beyond those two markers are refused.
fn push_time_field(
    output: &mut Vec<u16>,
    field: u8,
    count: usize,
    fields: SystemTime,
) -> Result<(), ()> {
    let [_, _, _, _, hour, minute, second, _] = fields;
    match field {
        b'H' | b'h' if count <= 2 => {
            let value = if field == b'H' {
                hour
            } else {
                match hour % 12 {
                    0 => 12,
                    value => value,
                }
            };
            push_number(output, value, count);
        }
        b'm' if count <= 2 => push_number(output, minute, count),
        b's' if count <= 2 => push_number(output, second, count),
        b't' if count <= 2 => {
            let marker: &[u8] = if hour < 12 { b"AM" } else { b"PM" };
            let marker = if count == 1 { &marker[..1] } else { marker };
            output.extend(marker.iter().map(|byte| u16::from(*byte)));
        }
        _ => return Err(()),
    }
    Ok(())
}

/// Walks a format picture. Repeated field letters set the field width;
/// single quotes quote a literal, `''` is one quote and a backslash escapes
/// the next character. Any other alphanumeric letter is an unsupported field
/// and fails the picture explicitly.
fn render(
    picture: &[u16],
    fields: SystemTime,
    field: impl Fn(&mut Vec<u16>, u8, usize, SystemTime) -> Result<(), ()>,
) -> Result<Vec<u16>, ()> {
    let mut output = Vec::new();
    let mut index = 0;
    while index < picture.len() {
        let unit = picture[index];
        match unit {
            QUOTE => {
                index += 1;
                loop {
                    if index >= picture.len() {
                        return Err(());
                    }
                    if picture[index] == QUOTE {
                        if picture.get(index + 1) == Some(&QUOTE) {
                            output.push(QUOTE);
                            index += 2;
                            continue;
                        }
                        index += 1;
                        break;
                    }
                    output.push(picture[index]);
                    index += 1;
                }
            }
            BACKSLASH => {
                index += 1;
                if index >= picture.len() {
                    return Err(());
                }
                output.push(picture[index]);
                index += 1;
            }
            _ if unit <= u16::from(u8::MAX) && (unit as u8).is_ascii_alphabetic() => {
                let letter = unit as u8;
                let start = index;
                while picture.get(index) == Some(&unit) {
                    index += 1;
                }
                field(&mut output, letter, index - start, fields)?;
            }
            _ => {
                output.push(unit);
                index += 1;
            }
        }
    }
    Ok(output)
}

fn write_result(
    state: &ServicesState,
    teb: u64,
    memory: &mut crate::memory::GuestMemory,
    buffer: u64,
    capacity: usize,
    text: Vec<u16>,
) -> Result<u64, ExitReason> {
    let required = text.len() + 1;
    if buffer == 0 || capacity == 0 {
        return Ok(required as u64);
    }
    if capacity < required {
        return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
    }
    for (index, unit) in text.into_iter().chain(std::iter::once(0)).enumerate() {
        memory
            .write_u16(buffer + index as u64 * 2, unit)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(required as u64)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let date_state = Arc::clone(state);
    registry.register_with_status(
        DATE_API,
        "GetDateFormatEx",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let locale = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
            let flags = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
            let time = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
            let picture = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
            let buffer = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
            let capacity = args.get(5, memory).map_err(ExitReason::MemoryFault)? as usize;

            if flags
                & !(LOCALE_NOUSEROVERRIDE | DATE_SHORTDATE | DATE_LONGDATE | DATE_USE_ALT_CALENDAR)
                != 0
                || flags & DATE_LONGDATE != 0
                || flags & DATE_USE_ALT_CALENDAR != 0
                || !locale_is_supported(memory, locale)?
            {
                return date_state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let fields = read_time(memory, time)?;
            if !date_is_valid(fields) {
                return date_state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let picture = read_wide(memory, picture)?;
            let default = "M/d/yyyy".encode_utf16().collect::<Vec<_>>();
            let picture = if picture.is_empty() {
                &default[..]
            } else {
                &picture[..]
            };
            let text = match render(picture, fields, push_date_field) {
                Ok(text) => text,
                Err(()) => return date_state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0),
            };
            write_result(&date_state, cpu.gs_base, memory, buffer, capacity, text)
        },
    );

    let time_state = Arc::clone(state);
    registry.register_with_status(
        DATE_API,
        "GetTimeFormatEx",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let locale = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
            let flags = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
            let time = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
            let picture = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
            let buffer = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
            let capacity = args.get(5, memory).map_err(ExitReason::MemoryFault)? as usize;

            if flags
                & !(LOCALE_NOUSEROVERRIDE
                    | TIME_NOSECONDS
                    | TIME_NOTIMEMARKER
                    | TIME_FORCE24HOURFORMAT)
                != 0
                || !locale_is_supported(memory, locale)?
            {
                return time_state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let fields = read_time(memory, time)?;
            if !time_is_valid(fields) {
                return time_state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
            }
            let picture = read_wide(memory, picture)?;
            let mut default = if flags & TIME_FORCE24HOURFORMAT != 0 {
                "HH:mm:ss"
            } else {
                "h:mm:ss tt"
            }
            .encode_utf16()
            .collect::<Vec<_>>();
            if flags & TIME_NOSECONDS != 0 {
                default = if flags & TIME_FORCE24HOURFORMAT != 0 {
                    "HH:mm".encode_utf16().collect()
                } else {
                    "h:mm tt".encode_utf16().collect()
                };
            }
            if flags & TIME_NOTIMEMARKER != 0
                && let Some(index) = default.iter().position(|unit| *unit == u16::from(b't'))
            {
                default.truncate(index);
                while default.last() == Some(&u16::from(b' ')) {
                    default.pop();
                }
            }
            let picture = if picture.is_empty() {
                &default[..]
            } else {
                if flags & !(LOCALE_NOUSEROVERRIDE) != 0 {
                    return time_state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
                }
                &picture[..]
            };
            let text = match render(picture, fields, push_time_field) {
                Ok(text) => text,
                Err(()) => return time_state.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0),
            };
            write_result(&time_state, cpu.gs_base, memory, buffer, capacity, text)
        },
    );
}
