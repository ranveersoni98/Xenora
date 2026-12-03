// SPDX-License-Identifier: GPL-3.0-or-later

//! C runtime services that operate on checked guest memory.

use crate::cpu::ExitReason;
#[cfg(test)]
use crate::imports::Win64Args;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use crate::runtime::ServiceContext;

use std::sync::Arc;

use super::ServicesState;

use super::crt_callbacks::start_invalid_parameter_null;
use super::crt_files;
use super::crt_streams::{Failed, Outcome};

const SCAN_BUDGET: u64 = 1_048_576;

/// The honest refusal for a runtime service the machine cannot perform:
/// the guest stops explicitly rather than running on invented behaviour.
const RUNTIME_LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
pub(super) const UCRT: &str = "ucrtbase.dll";
const CRT_STRING_API: &str = "api-ms-win-crt-string-l1-1-0.dll";
/// The legacy CRT module that pre-UCRT mingw binaries import directly.
const MSVCRT: &str = "msvcrt.dll";

#[derive(Clone, Copy)]
enum StringUnit {
    Byte,
    Wide,
}

impl StringUnit {
    fn width(self) -> u64 {
        match self {
            Self::Byte => 1,
            Self::Wide => 2,
        }
    }

    fn read(self, memory: &GuestMemory, base: u64, offset: u64) -> Result<u16, ExitReason> {
        if base == 0 {
            return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(0)));
        }
        let address = base
            .checked_add(offset * self.width())
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        match self {
            Self::Byte => memory.read_u8(address).map(u16::from),
            Self::Wide => memory.read_u16(address),
        }
        .map_err(ExitReason::MemoryFault)
    }
}

fn string_length(
    memory: &GuestMemory,
    address: u64,
    limit: u64,
    unit: StringUnit,
) -> Result<u64, ExitReason> {
    const BLOCK: u64 = 256;
    let budget = SCAN_BUDGET / unit.width();
    let scan = limit.min(budget);
    let mut buffer = [0u8; 2 * BLOCK as usize];
    let mut offset = 0;
    while offset < scan {
        let count = BLOCK.min(scan - offset);
        let bytes = &mut buffer[..(count * unit.width()) as usize];
        // A block that crosses into unmapped or unreadable memory is scanned
        // one unit at a time, so a terminator before the boundary still ends
        // the scan and the fault reports the first inaccessible unit.
        let block = address
            .checked_add(offset * unit.width())
            .filter(|_| address != 0)
            .is_some_and(|start| memory.read_bytes(start, bytes).is_ok());
        for index in 0..count {
            let value = if block {
                match unit {
                    StringUnit::Byte => u16::from(bytes[index as usize]),
                    StringUnit::Wide => {
                        let at = 2 * index as usize;
                        u16::from_le_bytes([bytes[at], bytes[at + 1]])
                    }
                }
            } else {
                unit.read(memory, address, offset + index)?
            };
            if value == 0 {
                return Ok(offset + index);
            }
        }
        offset += count;
    }
    if limit <= budget {
        return Ok(limit);
    }
    Err(ExitReason::IllegalInstruction(0xFE))
}

fn compare_strings(
    memory: &GuestMemory,
    left: u64,
    right: u64,
    limit: u64,
    unit: StringUnit,
) -> Result<u64, ExitReason> {
    let budget = SCAN_BUDGET / unit.width();
    for offset in 0..limit.min(budget) {
        let a = unit.read(memory, left, offset)?;
        let b = unit.read(memory, right, offset)?;
        if a != b || a == 0 {
            return Ok(u64::from((i32::from(a) - i32::from(b)) as u32));
        }
    }
    if limit <= budget {
        return Ok(0);
    }
    Err(ExitReason::IllegalInstruction(0xFE))
}

fn transfer_buffer(count: u64, fill: u8) -> Result<Vec<u8>, ExitReason> {
    if count > SCAN_BUDGET {
        return Err(ExitReason::IllegalInstruction(0xFE));
    }
    let count = count as usize;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(count)
        .map_err(|_| ExitReason::MemoryFault(MemoryError::AllocationFailed))?;
    buffer.resize(count, fill);
    Ok(buffer)
}

/// The C-locale collation transformation is the identity copy. The answer
/// is always the untruncated length; when the destination cannot hold the
/// terminator, no more than `count` characters may be written.
fn transform_collated_string(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
    unit: StringUnit,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, source, u64::MAX, unit)?;
    let copy_units = if count > length { length + 1 } else { count };
    if copy_units != 0 {
        let byte_count = copy_units
            .checked_mul(unit.width())
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let mut bytes = transfer_buffer(byte_count, 0)?;
        memory
            .read_bytes(source, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(dest, &bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(length)
}

// ---- typed implementations, one per catalog handler ----

/// memset fills the destination with the low byte of the value and answers
/// the destination, exactly as documented.
pub(super) fn crt_memset(
    memory: &mut GuestMemory,
    dest: u64,
    value: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    if std::env::var_os("XENORA_MEMORY_TRACE").is_some() {
        eprintln!(
            "[memset] dest={:#x} byte={:#x} count={:#x}",
            dest, value as u8, count
        );
    }

    if count != 0 {
        if count > SCAN_BUDGET || memory.is_sparse_fill_span(dest, count) {
            memory.wave51_fill_bytes(dest, count, value as u8)
                .map_err(ExitReason::MemoryFault)?;
        } else {
            let buffer = transfer_buffer(count, value as u8)?;
            memory
                .write_bytes(dest, &buffer)
                .map_err(ExitReason::MemoryFault)?;
        }
    }
    Ok(dest)
}

/// memcpy and memmove copy through a bounce buffer, so overlap resolves as
/// memmove requires, and answer the destination.
pub(super) fn crt_memcpy(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    if count != 0 {
        let mut buffer = transfer_buffer(count, 0)?;
        memory
            .read_bytes(source, &mut buffer)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(dest, &buffer)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(dest)
}

/// memcmp compares byte-wise and answers the zero-extended difference of the
/// first mismatching pair.
pub(super) fn crt_memcmp(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    if count == 0 {
        return Ok(0);
    }
    let mut left_bytes = transfer_buffer(count, 0)?;
    let mut right_bytes = transfer_buffer(count, 0)?;
    memory
        .read_bytes(left, &mut left_bytes)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .read_bytes(right, &mut right_bytes)
        .map_err(ExitReason::MemoryFault)?;
    let result = left_bytes
        .iter()
        .zip(right_bytes)
        .find_map(|(&a, b)| (a != b).then_some(i32::from(a) - i32::from(b)))
        .unwrap_or(0);
    Ok(u64::from(result as u32))
}

/// strlen measures the narrow string.
pub(super) fn crt_strlen(memory: &mut GuestMemory, text: u64) -> Result<u64, ExitReason> {
    string_length(memory, text, u64::MAX, StringUnit::Byte)
}

/// strnlen measures the narrow string up to the bound.
pub(super) fn crt_strnlen(
    memory: &mut GuestMemory,
    text: u64,
    bound: u64,
) -> Result<u64, ExitReason> {
    string_length(memory, text, bound, StringUnit::Byte)
}

/// strcmp orders the narrow strings byte-wise.
pub(super) fn crt_strcmp(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
) -> Result<u64, ExitReason> {
    compare_strings(memory, left, right, u64::MAX, StringUnit::Byte)
}

/// strncmp orders the narrow strings up to the bound.
pub(super) fn crt_strncmp(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
    bound: u64,
) -> Result<u64, ExitReason> {
    compare_strings(memory, left, right, bound, StringUnit::Byte)
}

/// wcslen measures the wide string in 16-bit units.
pub(super) fn crt_wcslen(memory: &mut GuestMemory, text: u64) -> Result<u64, ExitReason> {
    string_length(memory, text, u64::MAX, StringUnit::Wide)
}

/// wcsnlen measures the wide string up to the bound.
pub(super) fn crt_wcsnlen(
    memory: &mut GuestMemory,
    text: u64,
    bound: u64,
) -> Result<u64, ExitReason> {
    string_length(memory, text, bound, StringUnit::Wide)
}

/// wcscmp orders the wide strings unit-wise.
pub(super) fn crt_wcscmp(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
) -> Result<u64, ExitReason> {
    compare_strings(memory, left, right, u64::MAX, StringUnit::Wide)
}

/// wcsncmp orders the wide strings up to the bound.
pub(super) fn crt_wcsncmp(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
    bound: u64,
) -> Result<u64, ExitReason> {
    compare_strings(memory, left, right, bound, StringUnit::Wide)
}

const ENOMEM: u32 = 12;
pub(super) const EINVAL: u32 = 22;

pub(super) fn set_errno(memory: &mut GuestMemory, teb: u64, error: u32) -> Result<(), ExitReason> {
    let address = memory
        .crt_errno_address(teb)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(address, error)
        .map_err(ExitReason::MemoryFault)
}

fn allocation_result(
    memory: &mut GuestMemory,
    teb: u64,
    result: Result<u64, MemoryError>,
) -> Result<u64, ExitReason> {
    match result {
        Ok(address) => Ok(address),
        Err(_) => {
            set_errno(memory, teb, ENOMEM)?;
            Ok(0)
        }
    }
}

const ERANGE: u32 = 34;

#[allow(clippy::too_many_arguments)]
fn parse_integer(
    memory: &mut GuestMemory,
    address: u64,
    end: u64,
    mut radix: u32,
    teb: u64,
    signed: bool,
    wide_result: bool,
    unit: StringUnit,
    errno_sink: fn(
        &mut GuestMemory, u64, u32
    ) -> Result<(), ExitReason>,
) -> Result<u64, ExitReason> {
    if address == 0 || (radix != 0 && !(2..=36).contains(&radix)) {
        if end != 0 {
            memory
                .write_u64(end, address)
                .map_err(ExitReason::MemoryFault)?;
        }
        errno_sink(memory, teb, EINVAL)?;
        return Ok(0);
    }

    let read = |index| {
        if index >= SCAN_BUDGET / unit.width() {
            return Err(ExitReason::IllegalInstruction(0xFE));
        }
        unit.read(memory, address, index)
            .map(|value| char::from_u32(u32::from(value)).unwrap_or(char::REPLACEMENT_CHARACTER))
    };
    let mut index = 0;
    let mut next = read(index)?;
    while matches!(next, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') {
        index += 1;
        next = read(index)?;
    }
    let negative = next == '-';
    if matches!(next, '+' | '-') {
        index += 1;
        next = read(index)?;
    }
    if next == '0'
        && matches!(radix, 0 | 16)
        && matches!(read(index + 1)?, 'x' | 'X')
        && read(index + 2)?.is_ascii_hexdigit()
    {
        radix = 16;
        index += 2;
        next = read(index)?;
    }
    if radix == 0 {
        radix = if next == '0' { 8 } else { 10 };
    }

    let limit = match (wide_result, signed) {
        (false, false) => u64::from(u32::MAX),
        (false, true) => i32::MAX as u64 + u64::from(negative),
        (true, false) => u64::MAX,
        (true, true) => i64::MAX as u64 + u64::from(negative),
    };
    let start = index;
    let mut value = 0u64;
    let mut overflow = false;
    while let Some(digit) = next.to_digit(radix) {
        match value
            .checked_mul(u64::from(radix))
            .and_then(|v| v.checked_add(u64::from(digit)))
        {
            Some(v) if v <= limit => value = v,
            _ => overflow = true,
        }
        index += 1;
        next = read(index)?;
    }
    let consumed = if start == index { 0 } else { index };
    if end != 0 {
        let pointer = address
            .checked_add(consumed * unit.width())
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        memory
            .write_u64(end, pointer)
            .map_err(ExitReason::MemoryFault)?;
    }
    if overflow {
        errno_sink(memory, teb, ERANGE)?;
        value = limit;
    }
    if negative && (!overflow || signed) {
        value = value.wrapping_neg();
    }
    Ok(if wide_result {
        value
    } else {
        u64::from(value as u32)
    })
}

// ---- typed integer conversions, one per catalog handler ----

macro_rules! integer_conversion {
    ($name:ident, $signed:expr, $wide_result:expr, $unit:expr) => {
        /// The integer parse reads the text, reports the end pointer and the
        /// conversion errors through errno exactly as documented.
        pub(super) fn $name(
            memory: &mut GuestMemory,
            teb: u64,
            text: u64,
            end: u64,
            radix: u64,
        ) -> Result<u64, ExitReason> {
            parse_integer(
                memory,
                text,
                end,
                radix as u32,
                teb,
                $signed,
                $wide_result,
                $unit,
                set_errno,
            )
        }
    };
}

integer_conversion!(crt_strtol, true, false, StringUnit::Byte);
integer_conversion!(crt_strtoul, false, false, StringUnit::Byte);
integer_conversion!(crt_wcstol, true, false, StringUnit::Wide);
integer_conversion!(crt_wcstoul, false, false, StringUnit::Wide);
integer_conversion!(crt_strtoll, true, true, StringUnit::Byte);
integer_conversion!(crt_strtoull, false, true, StringUnit::Byte);
integer_conversion!(crt_wcstoll, true, true, StringUnit::Wide);
integer_conversion!(crt_wcstoull, false, true, StringUnit::Wide);
integer_conversion!(crt_strtoi64, true, true, StringUnit::Byte);
integer_conversion!(crt_strtoui64, false, true, StringUnit::Byte);
integer_conversion!(crt_wcstoi64, true, true, StringUnit::Wide);
integer_conversion!(crt_wcstoui64, false, true, StringUnit::Wide);

/// `_P_WAIT`: the parent suspends until the child exits, and the spawn
/// returns the child's exit status. The other modes - nowait, overlay,
/// detach - are process topologies the machine does not have, so they keep
/// the honest ENOSYS refusal.
const P_WAIT: u64 = 0;

/// `_P_NOWAIT`: the spawn answers a process handle instead of the exit
/// status, and `_cwait`/`waitpid` collect the child later. The machine runs
/// the child to completion inside the spawn either way - process
/// concurrency does not exist - which is exact for the spawn-then-wait
/// pattern shells use, and documented in the PR as the limit for programs
/// that truly overlap parent and child.
const P_NOWAIT: u64 = 1;

/// The child runs with a generous but finite step budget: enough for real
/// applet work, bounded so a runaway child cannot hang the suspended parent
/// forever. Measured busybox applets take millions of steps, not billions.
const CHILD_STEP_BUDGET: usize = 1 << 28;

/// Read one NUL-terminated string, narrow or wide, with the scan budget the
/// other CRT string services use.
fn spawn_string(memory: &GuestMemory, address: u64, wide: bool) -> Result<Vec<u8>, ExitReason> {
    if address == 0 {
        return Err(RUNTIME_LIMIT);
    }
    let unit = if wide {
        StringUnit::Wide
    } else {
        StringUnit::Byte
    };
    let len = string_length(memory, address, 4096, unit)?;
    if len >= 4096 {
        return Err(RUNTIME_LIMIT);
    }
    let mut bytes = vec![0u8; (len * unit.width()) as usize];
    memory
        .read_bytes(address, &mut bytes)
        .map_err(ExitReason::MemoryFault)?;
    if wide {
        let mut narrow = Vec::with_capacity(len as usize);
        for index in 0..len as usize {
            let at = 2 * index;
            let unit = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            if unit > 0xFF {
                // The synthetic narrow world is UTF-8 bytes; a wide argument
                // outside Latin-1 has no faithful narrow form.
                return Err(RUNTIME_LIMIT);
            }
            narrow.push(unit as u8);
        }
        return Ok(narrow);
    }
    Ok(bytes)
}

/// Read a `char *const *` vector: a NUL-terminated array of pointers to
/// NUL-terminated strings. Capped the way the CRT caps argument vectors.
fn spawn_string_vector(
    memory: &GuestMemory,
    address: u64,
    wide: bool,
) -> Result<Vec<Vec<u8>>, ExitReason> {
    let mut entries = Vec::new();
    for index in 0..256u64 {
        let pointer = memory
            .read_u64(address + index * 8)
            .map_err(ExitReason::MemoryFault)?;
        if pointer == 0 {
            return Ok(entries);
        }
        entries.push(spawn_string(memory, pointer, wide)?);
    }
    Err(RUNTIME_LIMIT)
}

/// Flatten argv into the command line the CRT builds for the child, the
/// exact inverse of the parse every Windows process runs on startup:
/// arguments that carry whitespace or quotes - or are empty - quote, and
/// inside quotes a backslash run before a quote doubles while the quote
/// itself escapes.
/// Flatten argv into the command line the CRT hands the child process.
/// The CRT of the spawn family joins the vector verbatim - quoting is the
/// caller's contract, the documented reason arguments with spaces break
/// for guests that do not quote them, and the reason busybox-w32 escapes
/// and quotes every argument itself in `quote_arg`. The child's CRT
/// startup then parses the line back, consuming exactly the caller's
/// quote layer.
fn flatten_command_line(argv: &[String]) -> String {
    argv.join(" ")
}

#[allow(clippy::too_many_arguments)] // the four spawn arguments plus the typed dispatch context
pub(super) fn spawnve(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    mode: i32,
    path: u64,
    argv: u64,
    envp: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    const ENOENT: u32 = 2;
    const EINVAL: u32 = 22;
    if mode != P_WAIT as i32 && mode != P_NOWAIT as i32 {
        set_errno(memory, teb, 40)?;
        return Ok(u64::MAX);
    }
    let image = match state.spawn_image() {
        Some(image) => image,
        None => {
            // No image was kept: there is nothing a child could run.
            set_errno(memory, teb, ENOENT)?;
            return Ok(u64::MAX);
        }
    };
    let command = spawn_string(memory, path, wide)?;
    let expected = state.spawn_image_name();
    let trailing = command
        .rsplit(|byte| *byte == b'\\' || *byte == b'/')
        .next()
        .unwrap_or(&command);
    if !trailing.eq_ignore_ascii_case(expected.as_bytes()) {
        // Only the program's own image can run today: the machine keeps no
        // other executable, so any other path is honestly not found.
        set_errno(memory, teb, ENOENT)?;
        return Ok(u64::MAX);
    }
    let argv_bytes = spawn_string_vector(memory, argv, wide)?;
    let mut verbatim = Vec::with_capacity(argv_bytes.len());
    for entry in &argv_bytes {
        match std::str::from_utf8(entry) {
            Ok(text) => verbatim.push(text.to_owned()),
            Err(_) => {
                set_errno(memory, teb, EINVAL)?;
                return Ok(u64::MAX);
            }
        }
    }
    // The child's argv is not the parent's vector verbatim: the CRT
    // flattens the vector into one command line, and the child's CRT
    // startup parses it back. Guests rely on the round-trip eating the
    // quotes they add for the flattening - busybox-w32 passes the shell's
    // `-c` argument pre-quoted, and only the reparse makes it one word.
    let argv = super::process::parse_command_line(&flatten_command_line(&verbatim));

    let child = state.child_for_spawn();
    // The environment vector is the child's whole environment, as the CRT
    // contracts it: the parent's kernel32 block - which `child_for_spawn`
    // copies as a starting point - is not part of a spawn that carries
    // an explicit vector. Entries are the same pointer-array encoding as
    // argv, `NAME=value` strings split at the first '='.
    if envp != 0 {
        let envp_bytes = spawn_string_vector(memory, envp, wide)?;
        let mut entries = Vec::with_capacity(envp_bytes.len());
        for entry in &envp_bytes {
            match std::str::from_utf8(entry) {
                Ok(text) => {
                    if let Some((name, value)) = text.split_once('=') {
                        entries.push((name.to_owned(), value.to_owned()));
                    }
                }
                Err(_) => {
                    set_errno(memory, teb, EINVAL)?;
                    return Ok(u64::MAX);
                }
            }
        }
        *child.environment.lock().expect("guest environment") = entries;
    } else {
        // A null environment vector inherits the parent's CRT environment,
        // as the CRT contracts the spawn it performs: the copy `_putenv`
        // maintains, not the kernel32 block `child_for_spawn` cloned - the
        // shell shapes that count on this update the CRT copy right before
        // spawning. The CRT-owned strings are read back out of the parent's
        // memory and become the child's whole environment block, which the
        // child's CRT startup snapshots in turn.
        let mut entries = Vec::new();
        let inherited: Vec<u64> = state
            .crt_environment
            .lock()
            .expect("crt environment")
            .iter()
            .map(|(_, pointer)| *pointer)
            .collect();
        for pointer in inherited {
            let bytes = spawn_string(memory, pointer, false)?;
            match std::str::from_utf8(&bytes) {
                Ok(text) => {
                    if let Some((name, value)) = text.split_once('=') {
                        entries.push((name.to_owned(), value.to_owned()));
                    }
                }
                Err(_) => {
                    set_errno(memory, teb, EINVAL)?;
                    return Ok(u64::MAX);
                }
            }
        }
        *child.environment.lock().expect("guest environment") = entries;
    }
    {
        // The descriptors the child inherited are references of its own,
        // as Windows handle inheritance adds to the kernel object's count.
        let child_streams = child.crt_streams();
        let mut drive = child.objects.lock().expect("guest object state");
        child_streams.count_inherited_pipe_references(&mut drive, &[]);
    }
    {
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        if child.set_program_arguments(&refs).is_err() {
            set_errno(memory, teb, EINVAL)?;
            return Ok(u64::MAX);
        }
    }
    let mut imports = ImportRegistry::new();
    crate::services::register_standard_services(&mut imports, Arc::clone(&child));
    // Shared-memory hand-off: the suspended parent's writes live in its own
    // views, so they copy out to the backing stores before the child maps
    // them, and the views the child leaves behind drop with its memory.
    super::file_mapping::sync_views_to_backings(state, memory);
    let parent_views = super::file_mapping::live_view_addresses(state);
    let run = crate::startup::run_synthetic_startup_scheduled_with_budget(
        &image,
        crate::startup::StartupLayout {
            image_base: 0x150000000,
            stack_top: 0x200010000,
            tls_base: 0x300000000,
        },
        imports,
        Arc::clone(&child),
        CHILD_STEP_BUDGET,
        crate::scheduler::DEFAULT_QUANTUM,
        crate::pe::DEFAULT_MAPPED_IMAGE_BUDGET,
        |_| {},
    );
    super::file_mapping::drop_views_except(state, &parent_views);
    // Process exit closes the child's descriptors: its pipe ends stop
    // counting for the readers, as they would once the writer died.
    {
        let mut child_streams = child.crt_streams();
        let mut drive = child.objects.lock().expect("guest object state");
        child_streams.close_pipe_ends_for_exit(&mut drive);
    }
    // The positions the child left on inherited file descriptors write back
    // into the parent's streams: one advancing position across the two
    // processes, as the shared open file description behaves on Windows.
    state
        .crt_streams()
        .absorb_child_positions(&child.crt_streams());
    let startup = match run {
        Ok(startup) => startup,
        Err(_) => {
            set_errno(memory, teb, EINVAL)?;
            return Ok(u64::MAX);
        }
    };
    state.forward_child_output(&child.standard_output(), &child.standard_error());
    match startup.execution.exit_reason {
        ExitReason::ProcessExit(status) => {
            if mode == P_NOWAIT as i32 {
                Ok(state.finish_spawn_child(status))
            } else {
                Ok(u64::from(status))
            }
        }
        // A child that stops any other way - a refusal, a fault, the budget -
        // died abnormally, which the CRT reports as a spawn failure rather
        // than an exit status.
        _ => {
            set_errno(memory, teb, EINVAL)?;
            Ok(u64::MAX)
        }
    }
}

/// Run a deferred `CreateProcess` child to completion, as the parent's wait
/// reaches it: the machine has no concurrent processes, so the child
/// executes exactly where the synchronous world can no longer proceed
/// without it. The execution mirrors the spawn child's: same image
/// re-execution, same hand-off ordering, same pipe-end closing at exit -
/// except the standard descriptors come from the startup structure's
/// handles instead of plain inheritance, and the exit lands in the process
/// object rather than a spawn answer. Returns whether a pending launch
/// was taken for this process.
pub(crate) fn run_pending_child(
    state: &Arc<ServicesState>,
    process_id: u32,
    memory: &mut GuestMemory,
) -> bool {
    let spec = {
        let mut pending = state.pending_children.lock().expect("pending children");
        match pending.remove(&process_id) {
            Some(spec) => spec,
            None => return false,
        }
    };
    let status = execute_pending_child(state, &spec, memory).unwrap_or_else(|| {
        let mut objects = state.objects.lock().expect("guest object state");
        for handle in spec.standard_handles {
            if matches!(
                objects.handles.get(&handle),
                Some(super::GuestObject::Pipe { .. })
            ) {
                let _ = objects.close_pipe_handle(handle);
            }
        }
        3
    });
    spec.process.complete(status);
    true
}

fn execute_pending_child(
    state: &Arc<ServicesState>,
    spec: &super::PendingChild,
    memory: &mut GuestMemory,
) -> Option<u32> {
    let image = state.spawn_image()?;
    let child = state.child_for_spawn();
    // An explicit environment block replaces the inheritance the child
    // state cloned, as CreateProcess contracts it.
    if let Some(environment) = &spec.environment {
        *child.environment.lock().expect("guest environment") = environment.clone();
    }
    let arguments: Vec<&str> = spec.argv.iter().map(String::as_str).collect();
    child.set_program_arguments(&arguments).ok()?;
    {
        let mut child_streams = child.crt_streams();
        let mut drive = child.objects.lock().expect("guest object state");
        // Each explicit standard descriptor takes the reference reserved
        // at CreateProcess. Count the remaining inherited descriptors.
        for (fd, handle) in spec.standard_handles.into_iter().enumerate() {
            if handle != 0 {
                child_streams.wire_handle_as_fd(fd as u32, handle);
            }
        }
        child_streams.count_inherited_pipe_references(&mut drive, &spec.standard_handles);
    }
    let mut imports = ImportRegistry::new();
    crate::services::register_standard_services(&mut imports, Arc::clone(&child));
    super::file_mapping::sync_views_to_backings(state, memory);
    let parent_views = super::file_mapping::live_view_addresses(state);
    let run = crate::startup::run_synthetic_startup_scheduled_with_budget(
        &image,
        crate::startup::StartupLayout {
            image_base: 0x150000000,
            stack_top: 0x200010000,
            tls_base: 0x300000000,
        },
        imports,
        Arc::clone(&child),
        CHILD_STEP_BUDGET,
        crate::scheduler::DEFAULT_QUANTUM,
        crate::pe::DEFAULT_MAPPED_IMAGE_BUDGET,
        |_| {},
    );
    super::file_mapping::drop_views_except(state, &parent_views);
    {
        let mut child_streams = child.crt_streams();
        let mut drive = child.objects.lock().expect("guest object state");
        child_streams.close_pipe_ends_for_exit(&mut drive);
    }
    state
        .crt_streams()
        .absorb_child_positions(&child.crt_streams());
    Some(match run {
        Ok(startup) => match startup.execution.exit_reason {
            ExitReason::ProcessExit(status) => {
                state.forward_child_output(&child.standard_output(), &child.standard_error());
                status
            }
            _ => 3,
        },
        Err(_) => 3,
    })
}

/// Run the deferred `CreateProcess` child feeding a pipe before the pipe's
/// read: in the synchronous world the child has not run when the parent
/// starts draining, so a read of the pipe the child's standard output or
/// error writes would answer the empty end-of-file the concurrent world
/// never sees. The child executes exactly here, where the bytes can no
/// longer arrive any later. Matching is by the shared pipe object: the
/// startup structure's handles and the parent's read end name the one pipe.
pub(crate) fn run_pending_writer_for_pipe(
    state: &Arc<ServicesState>,
    pipe: &std::sync::Arc<std::sync::Mutex<super::files::PipeState>>,
    memory: &mut GuestMemory,
) {
    let owner = {
        let pending = state.pending_children.lock().expect("pending children");
        let objects = state.objects.lock().expect("guest object state");
        pending.iter().find_map(|(owner, spec)| {
            let feeds = spec.standard_handles[1..].iter().any(|handle| {
                matches!(
                    objects.handles.get(handle),
                    Some(super::GuestObject::Pipe { state: other, write: true })
                        if std::sync::Arc::ptr_eq(other, pipe)
                )
            });
            feeds.then_some(*owner)
        })
    };
    if let Some(owner) = owner {
        run_pending_child(state, owner, memory);
    }
}

/// The descriptor-facing half of the pipe trigger: resolve the descriptor
/// to the pipe end it drains, then run the deferred child feeding it, as
/// `run_pending_writer_for_pipe` does. Only a read end can be fed.
pub(crate) fn run_pending_writer_for_fd(
    state: &Arc<ServicesState>,
    fd: u32,
    memory: &mut GuestMemory,
) {
    let pipe = {
        let streams = state.crt_streams();
        let objects = state.objects.lock().expect("guest object state");
        streams
            .descriptor_kernel_handle(fd)
            .and_then(|handle| match objects.handles.get(&handle) {
                Some(super::GuestObject::Pipe {
                    state: pipe,
                    write: false,
                }) => Some(std::sync::Arc::clone(pipe)),
                _ => None,
            })
            .or_else(|| {
                // A `_fdopen` stream owns the pipe end the descriptor wrapped:
                // the shared entry resolves to the stream's backing instead.
                let file = streams.shared_file_of(fd)?;
                let (pipe, write) = streams.stream_pipe(file)?;
                (!write).then_some(pipe)
            })
    };
    if let Some(pipe) = pipe {
        run_pending_writer_for_pipe(state, &pipe, memory);
    }
}

/// The stream half of the pipe trigger: a CRT stream reads through its
/// descriptor, so resolving the file to the descriptor and firing the
/// descriptor trigger runs the deferred child feeding it, exactly as the
/// `_read` wiring does. The real CRT pulls stream input through `_read`;
/// Xenora's stream reads go straight to the descriptor layer, so the
/// trigger fires here instead.
pub(crate) fn run_pending_writer_for_stream(
    state: &Arc<ServicesState>,
    file: u64,
    memory: &mut GuestMemory,
) {
    // A pipe-backed `_fdopen` stream drains its pipe directly; anything
    // else resolves through the descriptor exactly as `_read` does.
    let direct = {
        let streams = state.crt_streams();
        streams
            .stream_pipe(file)
            .and_then(|(pipe, write)| (!write).then_some(pipe))
    };
    if let Some(pipe) = direct {
        run_pending_writer_for_pipe(state, &pipe, memory);
        return;
    }
    let fd = {
        let mut streams = state.crt_streams();
        match streams.descriptor_of(file) {
            Ok(Ok(fd)) => fd,
            _ => return,
        }
    };
    if fd >= 0 {
        run_pending_writer_for_fd(state, fd as u32, memory);
    }
}

/// `_cwait`: collect a `_P_NOWAIT` child. The child finished inside its
/// spawn, so the wait never blocks: the status is either already there or
/// the handle is not a child, the documented EINVAL. The return is the
/// handle itself, as the CRT contract states.
pub(super) fn cwait_collect(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    status_ptr: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    const EINVAL: u32 = 22;
    match state.collect_spawn_child(handle) {
        Some(status) => {
            if status_ptr != 0 {
                memory
                    .write_u32(status_ptr, status)
                    .map_err(ExitReason::MemoryFault)?;
            }
            Ok(handle)
        }
        None => {
            set_errno(memory, teb, EINVAL)?;
            Ok(u64::MAX)
        }
    }
}

// ---- typed errno accessors, one per catalog handler ----

/// _errno answers the address of the calling thread's errno.
pub(super) fn crt_errno_address_typed(
    memory: &mut GuestMemory,
    teb: u64,
) -> Result<u64, ExitReason> {
    memory
        .crt_errno_address(teb)
        .map_err(ExitReason::MemoryFault)
}

/// _set_errno stores the value in the calling thread's errno.
pub(super) fn crt_set_errno_typed(
    memory: &mut GuestMemory,
    teb: u64,
    value: u64,
) -> Result<u64, ExitReason> {
    set_errno(memory, teb, value as u32)?;
    Ok(0)
}

/// _get_errno copies the calling thread's errno through the out pointer; a
/// null pointer is itself the EINVAL error exactly as documented.
pub(super) fn crt_get_errno_typed(
    memory: &mut GuestMemory,
    teb: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    if out == 0 {
        set_errno(memory, teb, EINVAL)?;
        return Ok(u64::from(EINVAL));
    }
    let address = memory
        .crt_errno_address(teb)
        .map_err(ExitReason::MemoryFault)?;
    let value = memory.read_u32(address).map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(out, value)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

// ---- typed heap allocation, one per catalog handler ----

/// malloc answers a zeroed-length-sensitive heap allocation, or null with
/// errno ENOMEM exactly as documented.
pub(super) fn crt_malloc(memory: &mut GuestMemory, teb: u64, size: u64) -> Result<u64, ExitReason> {
    let result = memory.map_heap_allocation(PROCESS_HEAP, size.max(1) as usize);
    allocation_result(memory, teb, result)
}

/// calloc answers the zeroed product-sized allocation; an overflowing product
/// is the allocation failure exactly as documented.
pub(super) fn crt_calloc(
    memory: &mut GuestMemory,
    teb: u64,
    count: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let result = count
        .checked_mul(size)
        .ok_or(MemoryError::AllocationFailed)
        .and_then(|size| memory.map_heap_allocation(PROCESS_HEAP, size.max(1) as usize));
    allocation_result(memory, teb, result)
}

/// realloc resizes, allocating anew for a null address and freeing for a zero
/// size exactly as documented.
pub(super) fn crt_realloc(
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    if address == 0 {
        let result = memory.map_heap_allocation(PROCESS_HEAP, size.max(1) as usize);
        return allocation_result(memory, teb, result);
    }
    if size == 0 {
        free(memory, address)?;
        return Ok(0);
    }
    let result = memory.resize_heap_allocation(PROCESS_HEAP, address, size as usize, false);
    allocation_result(memory, teb, result)
}

/// free releases the allocation; a null address is a no-op exactly as
/// documented.
pub(super) fn crt_free(memory: &mut GuestMemory, address: u64) -> Result<u64, ExitReason> {
    free(memory, address)?;
    Ok(0)
}

pub(super) fn register_heap(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // `_expand` never moves the block: growth that a live neighbour prevents
    // fails in place and leaves the allocation untouched. A null block runs
    // the invalid-parameter dispatch exactly like the documented CRT.
    let expand_state = Arc::clone(state);
    registry.register_callback_task(
        UCRT,
        "_expand",
        ServiceStatus::Partial,
        move |args, teb, memory, scratch| {
            let address = args.rcx;
            let size = args.rdx;
            if address == 0 {
                return start_invalid_parameter_null(&expand_state, memory, scratch);
            }
            match memory.resize_heap_allocation(PROCESS_HEAP, address, size as usize, true) {
                Ok(base) => Ok(crate::imports::CallbackStart::Return(base)),
                Err(MemoryError::AllocationFailed) => {
                    set_errno(memory, teb, ENOMEM)?;
                    Ok(crate::imports::CallbackStart::Return(0))
                }
                Err(error) => Err(ExitReason::MemoryFault(error)),
            }
        },
    );
    // The legacy CRT exports the heap form under the same name.
    registry.alias("api-ms-win-crt-heap-l1-1-0.dll", UCRT, "_expand");
    registry.alias(MSVCRT, UCRT, "_expand");
    registry.set_status(UCRT, "_expand", ServiceStatus::Partial);
}

fn free(memory: &mut GuestMemory, address: u64) -> Result<(), ExitReason> {
    if address == 0 || memory.release_heap_allocation(PROCESS_HEAP, address) {
        Ok(())
    } else {
        Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            address,
        )))
    }
}

/// The Universal C runtime services that a C++ guest's runtime imports and
/// that this runtime models. They are called through the generated adapters
/// in `runtime_table.rs`, so each takes the service context and the
/// arguments the registry declares.
///
/// The result of a service that returns a value and may set `errno`: the
/// handler sets `errno` to the second field and returns the first.
fn or_errno<T>(context: &mut ServiceContext<'_>, outcome: Outcome<T>) -> Result<T, ExitReason> {
    match outcome? {
        Ok(value) => Ok(value),
        Err(Failed(value, errno)) => {
            set_errno(context.memory, context.teb, errno)?;
            Ok(value)
        }
    }
}

/// `fputc`. Writes the character converted to `unsigned char` to the stream
/// and returns it, or `EOF` with `errno` set (stdio.h).
pub fn fputc(
    context: &mut ServiceContext<'_>,
    character: i32,
    stream: u64,
) -> Result<i32, ExitReason> {
    let outcome = {
        let mut streams = context.state.crt_streams();
        let mut drive = context.state.objects.lock().expect("guest object state");
        streams.put_character(&mut drive, character, stream)
    };
    or_errno(context, outcome)
}

/// `_lock_file`. The lock itself does nothing: Xenora's guest scheduler runs
/// one guest thread at a time, so two guest threads can never hold the same
/// stream at once. That is a consequence of the execution model, not a
/// swallowed error.
pub fn _lock_file(
    context: &mut ServiceContext<'_>,
    stream: u64,
    _mode: i32,
) -> Result<i32, ExitReason> {
    let outcome = context.state.crt_streams().lock(stream);
    or_errno(context, outcome)
}

/// `_unlock_file`. The counterpart of `_lock_file`, and as empty.
pub fn _unlock_file(context: &mut ServiceContext<'_>, stream: u64) -> Result<i32, ExitReason> {
    let outcome = context.state.crt_streams().lock(stream);
    or_errno(context, outcome)
}

/// The message `strerror` gives for an error number. The runtime's own error
/// texts are used, so that `perror` and `strerror` name an error the same
/// way. Any other number gets the generic text.
fn error_message(code: i32) -> &'static str {
    match code {
        5 => "Input/output error",
        code if code < 0 => "Unknown error",
        code => crt_files::error_text(code as u32),
    }
}

/// `strerror`. Returns a pointer to a NUL-terminated message for the error
/// number. The message stays valid until the next call.
pub fn strerror(context: &mut ServiceContext<'_>, code: i32) -> Result<u64, ExitReason> {
    let text = error_message(code);
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    let address = {
        let mut streams = context.state.crt_streams();
        streams.message_block(context.memory, bytes.len() as u64)?
    };
    context
        .memory
        .write_bytes(address, &bytes)
        .map_err(ExitReason::MemoryFault)?;
    Ok(address)
}

/// The C locale's `struct lconv` (corecrt_locale.h): twelve pointers and
/// eight characters, in the order Microsoft documents.
const LCONV_BYTES: usize = 104;
/// The offset of the first character member of `struct lconv`.
const LCONV_CHARACTERS: usize = 80;
/// `CHAR_MAX`, the value of a member the current locale does not provide.
const CHAR_MAX: u8 = 127;

/// One pointer of `struct lconv`.
fn store_pointer(image: &mut [u8; LCONV_BYTES], offset: usize, value: u64) {
    image[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

/// `localeconv`. Returns a pointer to the C locale's `struct lconv`. Only
/// the C locale is modelled: no other locale can be set.
pub fn localeconv(context: &mut ServiceContext<'_>) -> Result<u64, ExitReason> {
    // The decimal point of the C locale, and the empty string that every
    // other string member points at.
    let decimal = b".\0";
    let empty = b"\0";
    let size = (LCONV_BYTES + decimal.len() + empty.len()) as u64;
    let address = {
        let mut streams = context.state.crt_streams();
        streams.locale_block(context.memory, size)?
    };
    let decimal_at = address + LCONV_BYTES as u64;
    let empty_at = decimal_at + decimal.len() as u64;
    let mut image = [0u8; LCONV_BYTES];
    store_pointer(&mut image, 0, decimal_at);
    for offset in [8usize, 16, 24, 32, 40, 48, 56, 64, 72] {
        store_pointer(&mut image, offset, empty_at);
    }
    // The C locale has no monetary formatting, so none of its numeric
    // members is available and every one of them is `CHAR_MAX`.
    image[LCONV_CHARACTERS..LCONV_CHARACTERS + 8].fill(CHAR_MAX);
    context
        .memory
        .write_bytes(address, &image)
        .map_err(ExitReason::MemoryFault)?;
    context
        .memory
        .write_bytes(decimal_at, decimal)
        .map_err(ExitReason::MemoryFault)?;
    context
        .memory
        .write_bytes(empty_at, empty)
        .map_err(ExitReason::MemoryFault)?;
    Ok(address)
}

/// The characters of the C locale are the basic character set, so a byte
/// above 0x7F is not a valid single-byte character in it.
const C_LOCALE_LAST: u8 = 0x7F;
/// `(size_t)-1`, the result of a conversion that fails.
const CONVERSION_FAILED: u64 = u64::MAX;

/// `mbrtowc`. The C locale is single-byte, so one byte is one character.
/// The registry declares the multibyte character by value rather than
/// through a pointer, so the byte to convert is the `character` argument.
///
/// The conversion happens whether or not `output` points anywhere; nothing is
/// written then. The `mbstate_t` is not used in the C locale, so a null
/// `state` is accepted and a `state` that is not null is left alone.
pub fn mbrtowc(
    context: &mut ServiceContext<'_>,
    output: u64,
    count: u64,
    character: i32,
    _state: u64,
) -> Result<u64, ExitReason> {
    if count == 0 {
        return Ok(0);
    }
    let byte = character as u8;
    if byte > C_LOCALE_LAST {
        // Not a valid single-byte character in the C locale.
        return Ok(CONVERSION_FAILED);
    }
    if output != 0 {
        // The null character is the one wide character the C locale writes
        // as zero.
        context
            .memory
            .write_u32(output, u32::from(byte))
            .map_err(ExitReason::MemoryFault)?;
    }
    // The null character is a character of zero bytes.
    Ok(u64::from(byte != 0))
}

/// `wcrtomb`. The C locale is single-byte, so a wide character of the basic
/// character set is one byte. The conversion happens whether or not `output`
/// points anywhere; nothing is written then. The `mbstate_t` is not used in
/// the C locale, so a null `state` is accepted and a `state` that is not
/// null is left alone.
pub fn wcrtomb(
    context: &mut ServiceContext<'_>,
    output: u64,
    character: u32,
    _state: u64,
) -> Result<u64, ExitReason> {
    let byte = character;
    if byte > u32::from(C_LOCALE_LAST) {
        // The wide character cannot be represented in the C locale.
        return Ok(CONVERSION_FAILED);
    }
    if output != 0 {
        context
            .memory
            .write_u8(output, byte as u8)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(1)
}

#[cfg(test)]
#[test]
fn errno_isolated_by_guest_teb_on_one_host_thread() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::services::MockClock;
    use std::sync::Arc;

    let mut registry = ImportRegistry::new();
    super::register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let mut memory = GuestMemory::new();
    let mut first = CpuState {
        gs_base: 0x10000,
        ..CpuState::default()
    };
    let mut second = CpuState {
        gs_base: 0x20000,
        ..CpuState::default()
    };
    let call = |symbol: &str, cpu: &mut CpuState, memory: &mut GuestMemory| {
        let service = registry
            .resolve(UCRT, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (service.handler)(&Win64Args::new(cpu), cpu, memory).unwrap()
    };

    let first_slot = call("_errno", &mut first, &mut memory);
    first.set(Register::Rcx, 23);
    assert_eq!(call("_set_errno", &mut first, &mut memory), 0);
    let second_slot = call("_errno", &mut second, &mut memory);
    assert_ne!(first_slot, second_slot);
    assert_eq!(memory.read_u32(second_slot).unwrap(), 0);
    second.set(Register::Rcx, u64::MAX);
    assert_eq!(call("malloc", &mut second, &mut memory), 0);
    assert_eq!(memory.read_u32(second_slot).unwrap(), ENOMEM);
    assert_eq!(call("_errno", &mut first, &mut memory), first_slot);
    assert_eq!(memory.read_u32(first_slot).unwrap(), 23);
}

/// Copies a narrow string with its terminator; bounded, the copy is zero
/// padded like strncpy when the source is shorter than the count.
fn copy_string(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<(), ExitReason> {
    let length = string_length(memory, source, count, StringUnit::Byte)?;
    let copied = if count == u64::MAX {
        length + 1
    } else {
        length.min(count)
    };
    if copied != 0 {
        let mut bytes = transfer_buffer(copied, 0)?;
        memory
            .read_bytes(source, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(dest, &bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    if count != u64::MAX && copied < count {
        let zeroes = transfer_buffer(count - copied, 0)?;
        memory
            .write_bytes(
                dest.checked_add(copied)
                    .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
                &zeroes,
            )
            .map_err(ExitReason::MemoryFault)?;
    } else if count == u64::MAX || length >= count {
        // The unbounded form always terminates; the bounded one does not
        // when the source fills the count exactly.
        if count == u64::MAX {
            memory
                .write_u8(
                    dest.checked_add(length)
                        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
                    0,
                )
                .map_err(ExitReason::MemoryFault)?;
        }
    }
    Ok(())
}

// The remaining small CRT utilities of the survey: string reversal and
// case conversion in place, duplication, the C-locale collation forms,
// the Annex K copy forms, the missing character classes, the integer
// formatting family and `getenv_s` over the empty environment.
// ---- typed string utilities, one per catalog handler ----

/// strrchr finds the last occurrence, the terminator included in the scan.
pub(super) fn crt_strrchr(
    memory: &mut GuestMemory,
    text: u64,
    wanted: u64,
) -> Result<u64, ExitReason> {
    let wanted = wanted as u8;
    let mut address = text;
    let mut last = 0u64;
    loop {
        let byte = memory.read_u8(address).map_err(ExitReason::MemoryFault)?;
        if byte == wanted {
            last = address;
        }
        if byte == 0 {
            return Ok(last);
        }
        address = address
            .checked_add(1)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    }
}

/// The ASCII case conversion in place answers the input, C locale exact.
pub(super) fn crt_strcase(
    memory: &mut GuestMemory,
    text: u64,
    upper: bool,
) -> Result<u64, ExitReason> {
    let mut address = text;
    loop {
        let byte = memory.read_u8(address).map_err(ExitReason::MemoryFault)?;
        if byte == 0 {
            return Ok(text);
        }
        let converted = if upper {
            byte.to_ascii_uppercase()
        } else {
            byte.to_ascii_lowercase()
        };
        if converted != byte {
            memory
                .write_u8(address, converted)
                .map_err(ExitReason::MemoryFault)?;
        }
        address = address
            .checked_add(1)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    }
}

/// _strrev reverses the string in place and answers the input.
pub(super) fn crt_strrev(memory: &mut GuestMemory, text: u64) -> Result<u64, ExitReason> {
    let length = string_length(memory, text, u64::MAX, StringUnit::Byte)?;
    for index in 0..length / 2 {
        let a = memory
            .read_u8(text + index)
            .map_err(ExitReason::MemoryFault)?;
        let b = memory
            .read_u8(text + length - 1 - index)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u8(text + index, b)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u8(text + length - 1 - index, a)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(text)
}

/// strcoll is strcmp in the C locale.
pub(super) fn crt_strcoll(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
) -> Result<u64, ExitReason> {
    compare_strings(memory, left, right, u64::MAX, StringUnit::Byte)
}

/// wcscoll is wcscmp in the C locale.
pub(super) fn crt_wcscoll(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
) -> Result<u64, ExitReason> {
    compare_strings(memory, left, right, u64::MAX, StringUnit::Wide)
}

/// strxfrm is the identity transformation in the C locale.
pub(super) fn crt_strxfrm(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    transform_collated_string(memory, dest, source, count, StringUnit::Byte)
}

/// wcsxfrm is the wide identity transformation in the C locale.
pub(super) fn crt_wcsxfrm(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    transform_collated_string(memory, dest, source, count, StringUnit::Wide)
}

/// The Annex K bounded copy: null pointers are invalid, a count over the
/// destination size zeroes the destination and answers ERANGE, and the
/// non-overlapping form rejects actual overlap, exactly as documented.
pub(super) fn crt_memcpy_s(
    memory: &mut GuestMemory,
    teb: u64,
    dest: u64,
    dest_size: u64,
    source: u64,
    count: u64,
    overlapping: bool,
) -> Result<u64, ExitReason> {
    if dest == 0 || source == 0 {
        set_errno(memory, teb, EINVAL)?;
        return Ok(u64::from(EINVAL));
    }
    if count > dest_size {
        if dest_size != 0 {
            let zeroes = transfer_buffer(dest_size, 0)?;
            memory
                .write_bytes(dest, &zeroes)
                .map_err(ExitReason::MemoryFault)?;
        }
        set_errno(memory, teb, ERANGE)?;
        return Ok(u64::from(ERANGE));
    }
    if count != 0 {
        if !overlapping {
            let dest_end = dest.wrapping_add(count);
            let source_end = source.wrapping_add(count);
            if dest < source_end && source < dest_end {
                let zeroes = transfer_buffer(dest_size.max(1), 0)?;
                memory
                    .write_bytes(dest, &zeroes[..dest_size as usize])
                    .map_err(ExitReason::MemoryFault)?;
                set_errno(memory, teb, EINVAL)?;
                return Ok(u64::from(EINVAL));
            }
        }
        let mut bytes = transfer_buffer(count, 0)?;
        memory
            .read_bytes(source, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(dest, &bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(0)
}

/// The integer formatting family: radix 2 through 36, lowercase digits, a
/// minus sign for signed negative input in radix ten only.
pub(super) fn crt_format_integer(
    memory: &mut GuestMemory,
    teb: u64,
    value: u64,
    buffer: u64,
    radix: u64,
    bits: u32,
    signed: bool,
) -> Result<u64, ExitReason> {
    format_integer(memory, teb, value, buffer, radix as u32, 0, bits, signed)
}

/// The Annex K integer formatting form checks the buffer size.
pub(super) fn crt_itoa_s(
    memory: &mut GuestMemory,
    teb: u64,
    value: u64,
    buffer: u64,
    size: u64,
    radix: u64,
) -> Result<u64, ExitReason> {
    format_integer(memory, teb, value, buffer, radix as u32, size, 32, true)
}

/// strcpy copies with the terminator and answers the destination.
pub(super) fn crt_strcpy(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
) -> Result<u64, ExitReason> {
    copy_string(memory, dest, source, u64::MAX)?;
    Ok(dest)
}

/// strncpy copies zero-padded to the count and answers the destination.
pub(super) fn crt_strncpy(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    copy_string(memory, dest, source, count)?;
    Ok(dest)
}

/// strcat appends at the end and answers the destination.
pub(super) fn crt_strcat(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, dest, u64::MAX, StringUnit::Byte)?;
    let end = dest
        .checked_add(length)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    copy_string(memory, end, source, u64::MAX)?;
    Ok(dest)
}

/// strncat appends at most the count and always terminates.
pub(super) fn crt_strncat(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, dest, u64::MAX, StringUnit::Byte)?;
    let end = dest
        .checked_add(length)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    copy_string(memory, end, source, count)?;
    memory
        .write_u8(
            end.checked_add(string_length(memory, source, count, StringUnit::Byte)?)
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?,
            0,
        )
        .map_err(ExitReason::MemoryFault)?;
    Ok(dest)
}

/// strstr finds the needle in the haystack, the empty needle answering the
/// haystack itself exactly as documented.
pub(super) fn crt_strstr(
    memory: &mut GuestMemory,
    haystack_text: u64,
    needle_text: u64,
) -> Result<u64, ExitReason> {
    let needle = string_length(memory, needle_text, u64::MAX, StringUnit::Byte)?;
    if needle == 0 {
        return Ok(haystack_text);
    }
    let haystack = string_length(memory, haystack_text, u64::MAX, StringUnit::Byte)?;
    let first = memory
        .read_u8(needle_text)
        .map_err(ExitReason::MemoryFault)?;
    let mut offset = 0u64;
    while offset + needle <= haystack {
        let candidate = memory
            .read_u8(haystack_text + offset)
            .map_err(ExitReason::MemoryFault)?;
        if candidate == first {
            let mut matched = true;
            for index in 1..needle {
                let a = memory
                    .read_u8(haystack_text + offset + index)
                    .map_err(ExitReason::MemoryFault)?;
                let b = memory
                    .read_u8(needle_text + index)
                    .map_err(ExitReason::MemoryFault)?;
                if a != b {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Ok(haystack_text + offset);
            }
        }
        offset += 1;
    }
    Ok(0)
}

/// strcspn measures the leading run of bytes outside the reject set.
pub(super) fn crt_strcspn(
    memory: &mut GuestMemory,
    text: u64,
    reject_set: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, text, u64::MAX, StringUnit::Byte)?;
    let reject = string_length(memory, reject_set, u64::MAX, StringUnit::Byte)?;
    let mut rejects = [false; 256];
    for index in 0..reject {
        let byte = memory
            .read_u8(reject_set + index)
            .map_err(ExitReason::MemoryFault)?;
        rejects[usize::from(byte)] = true;
    }
    for index in 0..length {
        let byte = memory
            .read_u8(text + index)
            .map_err(ExitReason::MemoryFault)?;
        if rejects[usize::from(byte)] {
            return Ok(index);
        }
    }
    Ok(length)
}

/// strspn measures the leading run of bytes inside the accept set.
pub(super) fn crt_strspn(
    memory: &mut GuestMemory,
    text: u64,
    accept_set: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, text, u64::MAX, StringUnit::Byte)?;
    let accept = string_length(memory, accept_set, u64::MAX, StringUnit::Byte)?;
    let mut accepts = [false; 256];
    for index in 0..accept {
        let byte = memory
            .read_u8(accept_set + index)
            .map_err(ExitReason::MemoryFault)?;
        accepts[usize::from(byte)] = true;
    }
    for index in 0..length {
        let byte = memory
            .read_u8(text + index)
            .map_err(ExitReason::MemoryFault)?;
        if !accepts[usize::from(byte)] {
            return Ok(index);
        }
    }
    Ok(length)
}

/// strpbrk finds the first byte inside the accept set.
pub(super) fn crt_strpbrk(
    memory: &mut GuestMemory,
    text: u64,
    accept_set: u64,
) -> Result<u64, ExitReason> {
    let length = string_length(memory, text, u64::MAX, StringUnit::Byte)?;
    let accept = string_length(memory, accept_set, u64::MAX, StringUnit::Byte)?;
    let mut accepts = [false; 256];
    for index in 0..accept {
        let byte = memory
            .read_u8(accept_set + index)
            .map_err(ExitReason::MemoryFault)?;
        accepts[usize::from(byte)] = true;
    }
    for index in 0..length {
        let byte = memory
            .read_u8(text + index)
            .map_err(ExitReason::MemoryFault)?;
        if accepts[usize::from(byte)] {
            return Ok(text + index);
        }
    }
    Ok(0)
}

/// strtok tokenizes in place, keeping its scan position in the CRT-instance
/// state shared by every thread exactly as documented.
pub(super) fn crt_strtok(
    state: &ServicesState,
    memory: &mut GuestMemory,
    text: u64,
    delimiters_text: u64,
) -> Result<u64, ExitReason> {
    let start = if text != 0 {
        text
    } else {
        *state
            .crt_strtok_position
            .lock()
            .expect("strtok scan position")
    };
    if start == 0 {
        return Ok(0);
    }
    let length = string_length(memory, start, u64::MAX, StringUnit::Byte)?;
    let delimiters = string_length(memory, delimiters_text, u64::MAX, StringUnit::Byte)?;
    let mut delims = [false; 256];
    for index in 0..delimiters {
        let byte = memory
            .read_u8(delimiters_text + index)
            .map_err(ExitReason::MemoryFault)?;
        delims[usize::from(byte)] = true;
    }
    let mut index = 0u64;
    while index < length {
        let byte = memory
            .read_u8(start + index)
            .map_err(ExitReason::MemoryFault)?;
        if !delims[usize::from(byte)] {
            break;
        }
        index += 1;
    }
    if index >= length {
        *state
            .crt_strtok_position
            .lock()
            .expect("strtok scan position") = 0;
        return Ok(0);
    }
    let token = start + index;
    while index < length {
        let byte = memory
            .read_u8(start + index)
            .map_err(ExitReason::MemoryFault)?;
        if delims[usize::from(byte)] {
            memory
                .write_u8(start + index, 0)
                .map_err(ExitReason::MemoryFault)?;
            *state
                .crt_strtok_position
                .lock()
                .expect("strtok scan position") = start + index + 1;
            return Ok(token);
        }
        index += 1;
    }
    *state
        .crt_strtok_position
        .lock()
        .expect("strtok scan position") = 0;
    Ok(token)
}

/// The case-insensitive comparison folds the ASCII letters; bytes outside
/// ASCII compare as themselves.
pub(super) fn crt_stricmp(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
    bounded: u64,
) -> Result<u64, ExitReason> {
    let fold = |byte: u8| -> u8 {
        if byte.is_ascii_uppercase() {
            byte + 32
        } else {
            byte
        }
    };
    let budget = SCAN_BUDGET.min(bounded);
    for offset in 0..budget {
        let a = fold(
            memory
                .read_u8(left + offset)
                .map_err(ExitReason::MemoryFault)?,
        );
        let b = fold(
            memory
                .read_u8(right + offset)
                .map_err(ExitReason::MemoryFault)?,
        );
        if a != b || a == 0 {
            return Ok(u64::from((i32::from(a) - i32::from(b)) as u32));
        }
    }
    Ok(0)
}

pub(super) fn register_utilities(registry: &mut ImportRegistry) {
    // The string utilities are served by the typed registry; the aliases of
    // the forms still handwritten elsewhere stay handwritten with them.
    for symbol in [
        "strlen", "strcmp", "strncmp", "strnlen", "_strdup", "memcpy", "memmove", "memset",
        "memcmp", "memchr", "strchr",
    ] {
        registry.alias(MSVCRT, UCRT, symbol);
    }
    registry.alias(CRT_STRING_API, UCRT, "_strdup");
    registry.set_status(UCRT, "_strdup", ServiceStatus::Partial);
}

#[allow(clippy::too_many_arguments)]
fn format_integer(
    memory: &mut GuestMemory,
    teb: u64,
    value: u64,
    buffer: u64,
    radix: u32,
    size: u64,
    bits: u32,
    signed: bool,
) -> Result<u64, ExitReason> {
    if buffer == 0 || !(2..=36).contains(&radix) {
        if signed || bits == 32 {
            set_errno(memory, teb, EINVAL)?;
        }
        return Ok(if size == 0 { 0 } else { u64::from(EINVAL) });
    }
    // Normalize to the width the function formats.
    let normalized = if bits == 32 {
        u64::from(value as u32)
    } else {
        value
    };
    let negative = signed && radix == 10 && {
        let sign_bit = 1u64 << (bits - 1);
        normalized & sign_bit != 0
    };
    let magnitude = if negative {
        // The two's complement magnitude, correct for the minimum value.
        if bits == 32 {
            u64::from((normalized as u32).wrapping_neg())
        } else {
            normalized.wrapping_neg()
        }
    } else {
        normalized
    };
    let mut digits = Vec::new();
    let mut remaining = magnitude;
    loop {
        let digit = (remaining % u64::from(radix)) as u8;
        digits.push(if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        });
        remaining /= u64::from(radix);
        if remaining == 0 {
            break;
        }
    }
    if negative {
        digits.push(b'-');
    }
    digits.reverse();
    digits.push(0);
    let needed = digits.len() as u64;
    if size != 0 {
        // The _s form: too small is an invalid parameter with zeroed start.
        if needed > size {
            memory
                .write_u8(buffer, 0)
                .map_err(ExitReason::MemoryFault)?;
            set_errno(memory, teb, EINVAL)?;
            return Ok(u64::from(EINVAL));
        }
        memory
            .write_bytes(buffer, &digits)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(0);
    }
    memory
        .write_bytes(buffer, &digits)
        .map_err(ExitReason::MemoryFault)?;
    Ok(buffer)
}

#[cfg(test)]
#[test]
fn the_legacy_crt_aliases_the_integer_parses_and_the_console_keys_stop() {
    use crate::cpu::CpuState;
    use crate::import_table::ImportName;

    let mut registry = ImportRegistry::new();
    let state = std::sync::Arc::new(super::ServicesState::new(std::sync::Arc::new(
        super::MockClock::new(0),
    )));
    super::register_standard_services(&mut registry, state);
    // The legacy CRT resolves the integer parses through the alias: the
    // strtol family busybox imports from msvcrt.dll is the ucrtbase engine.
    for symbol in [
        "strtol",
        "strtoul",
        "strtoll",
        "strtoull",
        "_strtoi64",
        "_strtoui64",
    ] {
        assert!(
            registry
                .resolve(MSVCRT, &ImportName::Name(symbol.to_owned()))
                .is_some(),
            "{symbol} resolves through the legacy CRT"
        );
    }
    // The console keys are registered - a program importing them binds -
    // and calling one stops the guest because the empty console input
    // would block the one executor forever.
    let mut memory = GuestMemory::new();
    let cpu = CpuState::default();
    let service = registry
        .resolve(MSVCRT, &ImportName::Name("_getch".to_owned()))
        .expect("_getch resolves");
    let result = (service.handler)(&Win64Args::new(&cpu), &mut CpuState::default(), &mut memory);
    assert!(matches!(result, Err(ExitReason::IllegalInstruction(0xFE))));
}

#[cfg(test)]
#[test]
fn spawnve_modes_other_than_pwait_refuse_honestly_with_enosys() {
    use super::ServicesState;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;
    use std::sync::Arc;

    let mut registry = ImportRegistry::new();
    let _state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    crate::services::register_standard_services(&mut registry, Arc::clone(&_state));
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, module: &str, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(module, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };

    // Modes other than _P_WAIT refuse in the documented failure shape:
    // minus one, ENOSYS in errno. No pretend success ever stands in for a
    // child process topology the machine does not have. (mode = 1 here is
    // _P_NOWAIT.)
    for (module, symbol) in [
        (UCRT, "_spawnve"),
        (UCRT, "_wspawnve"),
        (MSVCRT, "_spawnve"),
    ] {
        assert_eq!(
            call(&mut memory, module, symbol, &[1, 0x1100, 0x1200, 0]),
            u64::MAX
        );
    }
}
#[test]
fn the_spawn_image_is_provisioned_in_the_drive_all_or_nothing() {
    use super::ServicesState;
    use crate::services::MockClock;
    use std::sync::Arc;

    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let image: Vec<u8> = (0..512u32).map(|index| (index % 251) as u8).collect();
    state.set_spawn_image("PrOg.EXE", &image);
    {
        let objects = state.objects.lock().expect("guest object state");
        // The drive key folds case exactly as every drive path does.
        assert_eq!(
            objects.drive_file_bytes("prog.exe").as_deref(),
            Some(image.as_slice()),
            "the drive must hold the exact image bytes"
        );
    }

    // An image beyond the drive's byte bound stays absent rather than
    // truncated, because a partial image would answer reads wrongly.
    let big = ServicesState::new(Arc::new(MockClock::new(0)));
    let huge = vec![0x5A; 17 * 1024 * 1024];
    big.set_spawn_image("huge.exe", &huge);
    let objects = big.objects.lock().expect("guest object state");
    assert_eq!(objects.drive_file_len("huge.exe"), None);
}

// The CRT directory surface. The process working directory is a path in
// the virtual filesystem: it starts at the volume root, `_chdir` validates
// against the directory set, `_fullpath` resolves lexically without an
// existence check - exactly the split the CRT documents. All paths resolve
// case-insensitively on the single machine drive, matching how the file
// surface stores them.
pub(crate) fn resolve_directory(cwd: &str, input: &str) -> String {
    let mut path = input.trim().to_lowercase().replace('/', "\\");
    if path.len() >= 2 && path.as_bytes()[1] == b':' {
        path = path.split_off(2);
    }
    let absolute = path.starts_with('\\');
    let mut segments: Vec<String> = if absolute {
        Vec::new()
    } else {
        cwd.split('\\')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    };
    for part in path.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other.to_owned()),
        }
    }
    segments.join("\\")
}

fn windows_form(vfs_path: &str) -> String {
    // The drive is case-folded and the merged `_fullpath` evidence answers
    // the lowercase form, so the working directory displays the same way.
    if vfs_path.is_empty() {
        "c:\\".to_owned()
    } else {
        format!("c:\\{vfs_path}")
    }
}

const ENOENT: u32 = 2;

fn read_crt_string(memory: &GuestMemory, address: u64, limit: u64) -> Result<String, MemoryError> {
    let mut bytes = Vec::new();
    for index in 0..limit {
        let slot = address.checked_add(index).ok_or(MemoryError::Overflow)?;
        let byte = memory.read_u8(slot)?;
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// ---- typed directory and console services, one per catalog handler ----

/// _getcwd answers the working directory in the caller's buffer, or in a
/// fresh heap allocation for a null buffer exactly as documented.
pub(super) fn crt_getcwd(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    buffer: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let form = windows_form(&state.crt_streams().working_directory());
    let needed = form.len() as u64 + 1;
    // A null buffer allocates exactly what the answer needs, the
    // allocation contract of mingw-w64 `_getcwd` - and what busybox-w32's
    // ash leans on through `getcwd(NULL, 0)` when it tracks PWD.
    let buffer = if buffer == 0 {
        match memory.map_heap_allocation(crate::memory::PROCESS_HEAP, needed as usize) {
            Ok(address) if address != 0 => address,
            _ => {
                set_errno(memory, teb, ENOMEM)?;
                return Ok(0);
            }
        }
    } else {
        if size < needed {
            set_errno(memory, teb, ERANGE)?;
            return Ok(0);
        }
        buffer
    };
    memory
        .write_bytes(buffer, form.as_bytes())
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u8(buffer + form.len() as u64, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(buffer)
}

/// _chdir resolves and validates the directory against the synthetic drive,
/// answering -1 with errno ENOENT for a missing one exactly as documented.
pub(super) fn crt_chdir(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    path: u64,
) -> Result<u64, ExitReason> {
    let input = read_crt_string(memory, path, 260).map_err(ExitReason::MemoryFault)?;
    let resolved = {
        let streams = state.crt_streams();
        resolve_directory(&streams.working_directory(), &input)
    };
    let exists = resolved.is_empty() || {
        let objects = state.objects.lock().expect("guest object state");
        objects.directories.contains(&resolved)
    };
    if !exists {
        set_errno(memory, teb, ENOENT)?;
        return Ok(u64::from(u32::MAX));
    }
    state.crt_streams().set_working_directory(resolved);
    Ok(0)
}

/// The console key input stops the guest honestly: the machine's console
/// input buffer is empty, so a read would block the one executor forever.
pub(super) fn crt_console_key() -> Result<u64, ExitReason> {
    Err(ExitReason::IllegalInstruction(0xFE))
}

pub(super) fn register_directories(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let _ = state;
    // `_fullpath` is served handwritten from `files.rs`; its legacy alias
    // stays with it.
    registry.alias(MSVCRT, UCRT, "_fullpath");
}

#[cfg(test)]
#[test]
fn spawn_round_trip_consumes_the_caller_quote_layer() {
    // busybox-w32 pre-quotes every argument in `quote_arg` because the CRT
    // flattening is verbatim, and the child's startup parse consumes the
    // quotes again.
    let quoted = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        "\"echo make-works\"".to_owned(),
    ];
    let line = flatten_command_line(&quoted);
    let parsed = super::process::parse_command_line(&line);
    assert_eq!(parsed, ["sh", "-c", "echo make-works"]);
    // Arguments that carry no quoting pass through untouched.
    let plain = vec!["sh".to_owned(), "--fs".to_owned(), "0000000C".to_owned()];
    let line = flatten_command_line(&plain);
    assert_eq!(super::process::parse_command_line(&line), plain);
}


fn private_integer_errno(
    memory: &mut GuestMemory,
    teb: u64,
    error: u32,
) -> Result<(), ExitReason> {
    let address = memory.private_crt_errno_address(teb)
        .map_err(ExitReason::MemoryFault)?;

    memory.write_u32(address, error)
        .map_err(ExitReason::MemoryFault)
}

pub(super) fn register_private_integer(
    registry: &mut ImportRegistry
) {
    const PRIVATE: &str =
        "api-ms-win-crt-private-l1-1-0.dll";

    for (name, signed, wide_result, wide_input) in [
        ("_o_strtol", true, false, false),
        ("_o__wcstoi64", true, true, true),
        ("_o__wcstoui64", false, true, true),
        ("_o_wcstoul", false, false, true),
        ("_o_wcstoull", false, true, true),
    ] {
        registry.register_with_status(
            PRIVATE,
            name,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                parse_integer(
                    memory,
                    args.rcx,
                    args.rdx,
                    args.r8 as u32,
                    cpu.gs_base,
                    signed,
                    wide_result,
                    if wide_input {
                        StringUnit::Wide
                    } else {
                        StringUnit::Byte
                    },
                    private_integer_errno,
                )
            },
        );
    }
}
