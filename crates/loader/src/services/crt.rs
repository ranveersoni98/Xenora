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
            memory
                .wave51_fill_bytes(dest, count, value as u8)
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

/// Shared-memory variant of `memset` for concurrent direct-thread dispatch.
/// Fills dense spans and resident sparse pages under their own locks; only
/// operations needing page allocation or reclamation fall back to exclusive
/// dispatch.
pub(super) fn crt_memset_shared(
    memory: &crate::memory::SharedMemory<'_>,
    dest: u64,
    value: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    if count != 0 {
        let len =
            usize::try_from(count).map_err(|_| ExitReason::MemoryFault(MemoryError::Overflow))?;
        memory
            .fill_bytes(dest, value as u8, len)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(dest)
}

#[inline]
fn with_copy_buffer(
    count: u64,
    copy: impl FnOnce(&mut [u8]) -> Result<(), MemoryError>,
) -> Result<(), ExitReason> {
    match count {
        0 => return Ok(()),
        1..=16 => copy(&mut [0; 16][..count as usize]),
        17..=SCAN_BUDGET => copy(&mut transfer_buffer(count, 0)?),
        _ => {
            // Snapshot before writing: disjoint guest addresses can still
            // alias the same physical pages. Bound temporary host storage
            // independently of the unterminated string scan limit.
            const MAX_SNAPSHOT: u64 = 512 * 1024 * 1024;
            let len = usize::try_from(count)
                .map_err(|_| ExitReason::MemoryFault(MemoryError::Overflow))?;
            if count > MAX_SNAPSHOT {
                eprintln!("[crt-copy] snapshot exceeds host limit bytes={count}");
                return Err(ExitReason::MemoryFault(MemoryError::AllocationFailed));
            }
            static FIRST: std::sync::Once = std::sync::Once::new();
            FIRST.call_once(|| eprintln!("[crt-copy] large snapshot bytes={count}"));
            let mut buffer = Vec::new();
            buffer.try_reserve_exact(len)
                .map_err(|_| ExitReason::MemoryFault(MemoryError::AllocationFailed))?;
            buffer.resize(len, 0);
            copy(&mut buffer)
        }
    }
    .map_err(ExitReason::MemoryFault)
}

/// memcpy and memmove copy through a bounce buffer, so overlap resolves as
/// memmove requires, and answer the destination.
pub(super) fn crt_memcpy(
    memory: &mut GuestMemory,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    if count > SCAN_BUDGET {
        memory.validate_access(source, count as usize, "read").map_err(ExitReason::MemoryFault)?;
        memory.validate_access(dest, count as usize, "write").map_err(ExitReason::MemoryFault)?;
    }
    with_copy_buffer(count, |buffer| {
        memory.read_bytes(source, buffer)?;
        memory.write_bytes(dest, buffer)
    })?;
    Ok(dest)
}

/// Shared-memory variant of `memcpy` and `memmove` for concurrent
/// direct-thread dispatch. Uses a bounce buffer so overlap resolves as
/// `memmove` requires, and falls back to exclusive dispatch when the
/// destination requires a change in backing storage.
pub(super) fn crt_memcpy_shared(
    memory: &crate::memory::SharedMemory<'_>,
    dest: u64,
    source: u64,
    count: u64,
) -> Result<u64, ExitReason> {
    if count > SCAN_BUDGET {
        memory.validate_copy(source, dest, count as usize).map_err(ExitReason::MemoryFault)?;
    }
    with_copy_buffer(count, |buffer| {
        memory.read_bytes(source, buffer)?;
        memory.write_bytes(dest, buffer)
    })?;
    Ok(dest)
}

#[test]
fn shared_memcpy_across_private_pages_preserves_overlap_and_refuses_allocation() {
    use crate::memory::SharedMemory;
    let mut memory = GuestMemory::new();
    memory.wave48_configure_gpu_va(4).unwrap();
    let base = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
    let edge = base + 4096;
    memory.write_bytes(edge - 3, &[1, 2, 3, 4, 5]).unwrap();
    let snapshot = memory.clone();
    let shared = SharedMemory::new(&memory);
    assert_eq!(crt_memcpy_shared(&shared, edge - 2, edge - 3, 4).unwrap(), edge - 2);
    assert_eq!(memory.read_u32(edge - 2), Ok(0x0403_0201));
    assert_eq!(snapshot.read_u32(edge - 2), Ok(0x0504_0302));
    let dest = edge + 4094;
    assert!(matches!(
        crt_memcpy_shared(&shared, dest, edge - 2, 4),
        Err(ExitReason::MemoryFault(crate::memory::MemoryError::PermissionViolation {
            required: "dense-shared",
            ..
        }))
    ));
    assert_eq!(memory.read_u32(dest), Ok(0));
}

#[test]
fn large_crt_transfers_preserve_overlap_and_validate_before_mutation() {
    use crate::memory::{MemoryPermissions, SharedMemory};
    let count = SCAN_BUDGET + 17;
    let base = 0x10000;
    let other = 0x400000;
    let len = count as usize;
    let pattern: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    for shared in [false, true] {
        let mut memory = GuestMemory::new();
        memory.map_region_with_data(base, len + 1, MemoryPermissions::READ_WRITE, &pattern).unwrap();
        memory.map_region_with_data(other, len, MemoryPermissions::READ_WRITE, &pattern).unwrap();
        let copy = |m: &mut GuestMemory, dest, src| {
            if shared {
                crt_memcpy_shared(&SharedMemory::new(m), dest, src, count)
            } else {
                crt_memcpy(m, dest, src, count)
            }
        };
        assert_eq!(copy(&mut memory, base + 1, base).unwrap(), base + 1);
        let mut actual = vec![0; len];
        memory.read_bytes(base + 1, &mut actual).unwrap();
        assert_eq!(actual, pattern);
        assert!(copy(&mut memory, other + 1, base).is_err());
        assert_eq!(crt_memcmp(&mut memory, base + 1, other, count).unwrap(), 0);
        memory.write_bytes(other + count - 1, &[255]).unwrap();
        assert_eq!(crt_memcmp(&mut memory, other, base + 1, count).unwrap(),
            255 - u64::from(pattern[len - 1]));
    }
}

#[test]
fn small_memcpy_preserves_overlap_and_checked_boundaries() {
    use crate::memory::{MemoryPermissions, SharedMemory};
    for count in [0, 1, 15, 16, 17] {
        for shared in [false, true] {
            let mut memory = GuestMemory::new();
            let mut expected = std::array::from_fn::<_, 32, _>(|i| i as u8);
            memory
                .map_region_with_data(0x8000, 32, MemoryPermissions::READ_WRITE, &expected)
                .unwrap();
            let mut copy = |source, len| {
                if shared {
                    crt_memcpy_shared(&SharedMemory::new(&memory), 0x8001, source, len)
                } else {
                    crt_memcpy(&mut memory, 0x8001, source, len)
                }
            };
            assert_eq!(copy(0x8000, count).unwrap(), 0x8001);
            assert_eq!(copy(u64::MAX, 0).unwrap(), 0x8001);
            assert!(matches!(copy(0x8011, 16), Err(ExitReason::MemoryFault(_))));
            expected.copy_within(..count as usize, 1);
            let mut actual = [0; 32];
            memory.read_bytes(0x8000, &mut actual).unwrap();
            assert_eq!(actual, expected);
        }
    }
}

#[test]
fn shared_memset_handles_large_dense_and_sparse_zero_spans() {
    use crate::memory::{MemoryPermissions, SharedMemory};
    let len = SCAN_BUDGET as usize + 17;
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(0x200000, len, MemoryPermissions::READ_WRITE, &vec![0; len])
        .unwrap();
    let shared = SharedMemory::new(&memory);
    assert_eq!(
        crt_memset_shared(&shared, 0x200004, 0x7b, SCAN_BUDGET + 3).unwrap(),
        0x200004
    );
    let mut bytes = vec![0; len];
    memory.read_bytes(0x200000, &mut bytes).unwrap();
    assert_eq!(&bytes[..4], &[0; 4]);
    assert!(bytes[4..4 + SCAN_BUDGET as usize + 3]
        .iter()
        .all(|&b| b == 0x7b));
    assert!(bytes[4 + SCAN_BUDGET as usize + 3..].iter().all(|&b| b == 0));

    let mut sparse = GuestMemory::new();
    sparse.wave48_configure_gpu_va(4).unwrap();
    let base = sparse.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
    let shared = SharedMemory::new(&sparse);
    assert_eq!(crt_memset_shared(&shared, base, 0, 4096).unwrap(), base);

    // An already-zero resident page is a no-op for a full-page shared zero
    // fill, and a partial zero fill that would empty a page is refused
    // before mutating any byte.
    sparse.write_bytes(base + 10, &[0x5a]).unwrap();
    {
        let shared = SharedMemory::new(&sparse);
        shared.write_bytes(base + 10, &[0]).unwrap();
        assert_eq!(crt_memset_shared(&shared, base, 0, 4096).unwrap(), base);
    }
    sparse.write_bytes(base + 10, &[0x5a]).unwrap();
    sparse.write_bytes(base + 100, &[0xa5]).unwrap();
    let shared = SharedMemory::new(&sparse);
    assert!(matches!(
        shared.fill_bytes(base, 0, 200),
        Err(crate::memory::MemoryError::PermissionViolation {
            required: "dense-shared",
            ..
        })
    ));
    let mut kept = [0u8; 1];
    shared.read_bytes(base + 10, &mut kept).unwrap();
    assert_eq!(kept, [0x5a]);
    shared.read_bytes(base + 100, &mut kept).unwrap();
    assert_eq!(kept, [0xa5]);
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
    if count > SCAN_BUDGET {
        for address in [left, right] {
            memory.validate_access(address, count as usize, "read").map_err(ExitReason::MemoryFault)?;
        }
        let mut offset = 0;
        while offset < count {
            let chunk = (count - offset).min(SCAN_BUDGET);
            let result = crt_memcmp(memory, left + offset, right + offset, chunk)?;
            if result != 0 {
                return Ok(result);
            }
            offset += chunk;
        }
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

fn read_shared_u8(
    memory: &crate::memory::SharedMemory<'_>,
    base: u64,
    offset: u64,
) -> Result<u8, ExitReason> {
    if base == 0 {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(0)));
    }
    let addr = base
        .checked_add(offset)
        .ok_or(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            u64::MAX,
        )))?;
    let mut byte = [0u8; 1];
    memory
        .read_bytes(addr, &mut byte)
        .map_err(ExitReason::MemoryFault)?;
    Ok(byte[0])
}

/// Shared-memory variant of `strlen` for concurrent direct-thread dispatch.
pub(super) fn crt_strlen_shared(
    memory: &crate::memory::SharedMemory<'_>,
    address: u64,
) -> Result<u64, ExitReason> {
    const BLOCK: u64 = 256;
    let mut buffer = [0u8; BLOCK as usize];
    let mut offset = 0;
    while offset < SCAN_BUDGET {
        let count = BLOCK.min(SCAN_BUDGET - offset);
        let bytes = &mut buffer[..count as usize];
        let block = address
            .checked_add(offset)
            .filter(|_| address != 0)
            .is_some_and(|start| memory.read_bytes(start, bytes).is_ok());
        for index in 0..count {
            let value = if block {
                bytes[index as usize]
            } else {
                read_shared_u8(memory, address, offset + index)?
            };
            if value == 0 {
                return Ok(offset + index);
            }
        }
        offset += count;
    }
    Err(ExitReason::IllegalInstruction(0xFE))
}

/// Shared-memory variant of `strcmp` for concurrent direct-thread dispatch.
pub(super) fn crt_strcmp_shared(
    memory: &crate::memory::SharedMemory<'_>,
    left: u64,
    right: u64,
) -> Result<u64, ExitReason> {
    for offset in 0..SCAN_BUDGET {
        let a = read_shared_u8(memory, left, offset)?;
        let b = read_shared_u8(memory, right, offset)?;
        if a != b || a == 0 {
            return Ok(u64::from((i32::from(a) - i32::from(b)) as u32));
        }
    }
    Err(ExitReason::IllegalInstruction(0xFE))
}

/// Shared-memory variant of `_strnicmp` for concurrent direct-thread dispatch.
pub(super) fn crt_strnicmp_shared(
    memory: &crate::memory::SharedMemory<'_>,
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
        let a = fold(read_shared_u8(memory, left, offset)?);
        let b = fold(read_shared_u8(memory, right, offset)?);
        if a != b || a == 0 {
            return Ok(u64::from((i32::from(a) - i32::from(b)) as u32));
        }
    }
    Ok(0)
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
    errno_sink: fn(&mut GuestMemory, u64, u32) -> Result<(), ExitReason>,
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

include!("crt_parts/spawn.rs");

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
    crate::memory::trace_large_guest_allocation("crt-malloc", size, None, result.unwrap_or(0));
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
    let total = count.checked_mul(size);
    let result = total
        .ok_or(MemoryError::AllocationFailed)
        .and_then(|size| memory.map_heap_allocation(PROCESS_HEAP, size.max(1) as usize));
    crate::memory::trace_large_guest_allocation(
        "crt-calloc",
        total.unwrap_or(u64::MAX),
        None,
        result.unwrap_or(0),
    );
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
        crate::memory::trace_large_guest_allocation("crt-realloc", size, None, result.unwrap_or(0));
        return allocation_result(memory, teb, result);
    }
    if size == 0 {
        free(memory, address)?;
        return Ok(0);
    }
    let result = memory.resize_heap_allocation(PROCESS_HEAP, address, size as usize, false);
    crate::memory::trace_large_guest_allocation("crt-realloc", size, None, result.unwrap_or(0));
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

    // Over-aligned allocation: frame-buffer code asks for 64-byte (or
    // wider) alignment through `_aligned_malloc`. The heap backing
    // aligns every block to at least the 64 KiB allocation
    // granularity, so power-of-two requests are honoured directly.
    // A non-power-of-two alignment (or one below `sizeof(void*)`)
    // answers null with EINVAL, and allocation failure answers null
    // with ENOMEM, exactly as the CRT contract allows the guest to
    // check; neither shape faults the calling thread.
    registry.register_with_status(
        UCRT,
        "_aligned_malloc",
        ServiceStatus::Partial,
        |args, cpu, memory| aligned_allocation(memory, cpu.gs_base, args.rcx, args.rdx),
    );
    registry.register_with_status(
        UCRT,
        "_aligned_realloc",
        ServiceStatus::Partial,
        |args, cpu, memory| {
            let alignment = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
            aligned_reallocation(memory, cpu.gs_base, args.rcx, args.rdx, alignment)
        },
    );
    registry.register_with_status(
        UCRT,
        "_aligned_free",
        ServiceStatus::Partial,
        |args, _, memory| {
            free(memory, args.rcx)?;
            Ok(0)
        },
    );
    registry.register_with_status(
        UCRT,
        "aligned_alloc",
        ServiceStatus::Partial,
        |args, cpu, memory| {
            // C11 argument order is (alignment, size) and the size must
            // be a multiple of the alignment.
            let (alignment, size) = (args.rcx, args.rdx);
            if alignment.is_power_of_two() && alignment >= 8 && size % alignment != 0 {
                set_errno(memory, cpu.gs_base, EINVAL)?;
                return Ok(0);
            }
            aligned_allocation(memory, cpu.gs_base, size, alignment)
        },
    );
    for name in [
        "_aligned_malloc",
        "_aligned_realloc",
        "_aligned_free",
        "aligned_alloc",
    ] {
        registry.alias("api-ms-win-crt-heap-l1-1-0.dll", UCRT, name);
        registry.alias(MSVCRT, UCRT, name);
        registry.set_status(UCRT, name, ServiceStatus::Partial);
    }
}

fn aligned_allocation(
    memory: &mut GuestMemory,
    teb: u64,
    size: u64,
    alignment: u64,
) -> Result<u64, ExitReason> {
    if alignment < 8 || !alignment.is_power_of_two() {
        set_errno(memory, teb, EINVAL)?;
        return Ok(0);
    }
    let result = memory.map_heap_allocation_aligned(PROCESS_HEAP, size.max(1) as usize, alignment);
    crate::memory::trace_large_guest_allocation(
        "crt-aligned-malloc",
        size,
        None,
        result.unwrap_or(0),
    );
    allocation_result(memory, teb, result)
}

fn aligned_reallocation(
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
    size: u64,
    alignment: u64,
) -> Result<u64, ExitReason> {
    if alignment < 8 || !alignment.is_power_of_two() {
        set_errno(memory, teb, EINVAL)?;
        return Ok(0);
    }
    if address == 0 {
        return aligned_allocation(memory, teb, size, alignment);
    }
    if size == 0 {
        free(memory, address)?;
        return Ok(0);
    }
    let previous_size = memory.heap_allocation_size(PROCESS_HEAP, address);
    let result = memory.resize_heap_allocation(PROCESS_HEAP, address, size as usize, false);
    // A moved block lands on the heap's 64 KiB granularity, which only
    // misaligns requests wider than that; copy such a block to a
    // correctly aligned fresh allocation and release the moved one.
    let result = match result {
        Ok(base) if base % alignment != 0 => {
            let fresh =
                memory.map_heap_allocation_aligned(PROCESS_HEAP, size.max(1) as usize, alignment);
            match fresh {
                Ok(destination) => {
                    let copy_len = previous_size.unwrap_or(0).min(size as usize);
                    let mut done = 0usize;
                    let mut chunk = [0u8; 65536];
                    let mut copy_error = None;
                    while done < copy_len {
                        let n = (copy_len - done).min(chunk.len());
                        if let Err(error) = memory.read_bytes(base + done as u64, &mut chunk[..n]) {
                            copy_error = Some(error);
                            break;
                        }
                        if let Err(error) =
                            memory.write_bytes(destination + done as u64, &chunk[..n])
                        {
                            copy_error = Some(error);
                            break;
                        }
                        done += n;
                    }
                    match copy_error {
                        Some(error) => {
                            memory.release_heap_allocation(PROCESS_HEAP, destination);
                            Err(error)
                        }
                        None => {
                            memory.release_heap_allocation(PROCESS_HEAP, base);
                            Ok(destination)
                        }
                    }
                }
                Err(error) => Err(error),
            }
        }
        other => other,
    };
    crate::memory::trace_large_guest_allocation(
        "crt-aligned-realloc",
        size,
        None,
        result.unwrap_or(0),
    );
    allocation_result(memory, teb, result)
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

#[cfg(test)]
#[test]
fn aligned_malloc_family_honours_alignment_and_fails_null() {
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
    let mut cpu = CpuState {
        gs_base: 0x10000,
        ..CpuState::default()
    };
    let call =
        |symbol: &str, regs: &[(Register, u64)], cpu: &mut CpuState, memory: &mut GuestMemory| {
            for &(reg, value) in regs {
                cpu.set(reg, value);
            }
            let service = registry
                .resolve(UCRT, &ImportName::Name(symbol.to_owned()))
                .unwrap();
            (service.handler)(&Win64Args::new(cpu), cpu, memory).unwrap()
        };

    // 64-byte alignment request (the frame-buffer shape): honoured,
    // contents round-trip, _aligned_free releases the exact block.
    let block = call(
        "_aligned_malloc",
        &[(Register::Rcx, 100), (Register::Rdx, 64)],
        &mut cpu,
        &mut memory,
    );
    assert_ne!(block, 0);
    assert_eq!(block % 64, 0);
    memory.write_u64(block, 0xdead_beef_cafe_f00d).unwrap();
    assert_eq!(memory.read_u64(block).unwrap(), 0xdead_beef_cafe_f00d);
    assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, block), Some(100));
    let grown = call(
        "_aligned_realloc",
        &[
            (Register::Rcx, block),
            (Register::Rdx, 200),
            (Register::R8, 64),
        ],
        &mut cpu,
        &mut memory,
    );
    assert_eq!(grown % 64, 0);
    assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, grown), Some(200));
    assert_eq!(memory.read_u64(grown).unwrap(), 0xdead_beef_cafe_f00d);
    assert_eq!(
        call(
            "_aligned_free",
            &[(Register::Rcx, grown)],
            &mut cpu,
            &mut memory
        ),
        0
    );
    assert_eq!(memory.heap_allocation_size(PROCESS_HEAP, grown), None);

    // Invalid alignment answers null with EINVAL, never a fault.
    let errno_slot = call("_errno", &[], &mut cpu, &mut memory);
    assert_eq!(
        call(
            "_aligned_malloc",
            &[(Register::Rcx, 64), (Register::Rdx, 3)],
            &mut cpu,
            &mut memory
        ),
        0
    );
    assert_eq!(memory.read_u32(errno_slot).unwrap(), EINVAL);

    // aligned_alloc: (alignment, size); a non-multiple size is EINVAL.
    assert_eq!(
        call(
            "aligned_alloc",
            &[(Register::Rcx, 64), (Register::Rdx, 100)],
            &mut cpu,
            &mut memory
        ),
        0
    );
    let aligned = call(
        "aligned_alloc",
        &[(Register::Rcx, 64), (Register::Rdx, 128)],
        &mut cpu,
        &mut memory,
    );
    assert_ne!(aligned, 0);
    assert_eq!(aligned % 64, 0);
    assert_eq!(
        call(
            "_aligned_free",
            &[(Register::Rcx, aligned)],
            &mut cpu,
            &mut memory
        ),
        0
    );

    // A multi-MiB aligned request takes the sparse heap route and
    // still answers a usable, correctly aligned block.
    let large = call(
        "_aligned_malloc",
        &[(Register::Rcx, 0x200_0000), (Register::Rdx, 64)],
        &mut cpu,
        &mut memory,
    );
    assert_ne!(large, 0);
    assert_eq!(large % 64, 0);
    assert_eq!(
        memory.heap_allocation_size(PROCESS_HEAP, large),
        Some(0x200_0000)
    );
    assert_eq!(
        call(
            "_aligned_free",
            &[(Register::Rcx, large)],
            &mut cpu,
            &mut memory
        ),
        0
    );
}

include!("crt_parts/utilities.rs");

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

include!("crt_parts/directories.rs");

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

include!("crt_parts/private_integer.rs");
