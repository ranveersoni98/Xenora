// SPDX-License-Identifier: GPL-3.0-or-later

//! UCRT string and conversion exports (`api-ms-win-crt-convert-l1-1-0.dll` and
//! `api-ms-win-crt-string-l1-1-0.dll`) from the probe missing-import set.

use crate::cpu::{CpuState, ExitReason, Register};
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use crate::services::crt::UCRT;

const CONVERT_API: &str = "api-ms-win-crt-convert-l1-1-0.dll";
const STRING_API: &str = "api-ms-win-crt-string-l1-1-0.dll";
const EINVAL: u64 = 22;
const ERANGE: u64 = 34;

fn read_cstr(memory: &GuestMemory, ptr: u64) -> Result<Vec<u8>, ExitReason> {
    let mut out = Vec::new();
    let mut addr = ptr;
    loop {
        let b = memory.read_u8(addr).map_err(ExitReason::MemoryFault)?;
        if b == 0 {
            return Ok(out);
        }
        out.push(b);
        addr = addr.wrapping_add(1);
    }
}

fn read_wcstr(memory: &GuestMemory, ptr: u64) -> Result<Vec<u16>, ExitReason> {
    let mut out = Vec::new();
    let mut addr = ptr;
    loop {
        let w = memory.read_u16(addr).map_err(ExitReason::MemoryFault)?;
        if w == 0 {
            return Ok(out);
        }
        out.push(w);
        addr = addr.wrapping_add(2);
    }
}

/// Read at most `limit` bytes, stopping early at a terminator.  The bounded
/// copy APIs are allowed to operate on a source range that does not contain a
/// terminator when their count ends before that range does.
fn read_cstr_prefix(memory: &GuestMemory, ptr: u64, limit: usize) -> Result<Vec<u8>, ExitReason> {
    // `count` is guest-controlled and may be `_TRUNCATE` (`SIZE_MAX`), so it
    // must never become a host allocation request.
    let mut out = Vec::new();
    for offset in 0..limit {
        let address = ptr
            .checked_add(offset as u64)
            .ok_or(ExitReason::MemoryFault(
                crate::memory::MemoryError::Overflow,
            ))?;
        let byte = memory.read_u8(address).map_err(ExitReason::MemoryFault)?;
        if byte == 0 {
            break;
        }
        out.push(byte);
    }
    Ok(out)
}

/// Read at most `limit` UTF-16 code units, stopping early at a terminator.
fn read_wcstr_prefix(memory: &GuestMemory, ptr: u64, limit: usize) -> Result<Vec<u16>, ExitReason> {
    let mut out = Vec::new();
    for offset in 0..limit {
        let byte_offset = (offset as u64)
            .checked_mul(2)
            .ok_or(ExitReason::MemoryFault(
                crate::memory::MemoryError::Overflow,
            ))?;
        let address = ptr.checked_add(byte_offset).ok_or(ExitReason::MemoryFault(
            crate::memory::MemoryError::Overflow,
        ))?;
        let unit = memory.read_u16(address).map_err(ExitReason::MemoryFault)?;
        if unit == 0 {
            break;
        }
        out.push(unit);
    }
    Ok(out)
}

fn atoll(memory: &GuestMemory, ptr: u64) -> Result<u64, ExitReason> {
    let bytes = read_cstr(memory, ptr)?;
    let s = String::from_utf8_lossy(&bytes);
    let trimmed = s.trim_start();
    let (neg, rest) = if let Some(r) = trimmed.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix('+') {
        (false, r)
    } else {
        (false, trimmed)
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return Ok(0);
    }
    let val = digits
        .parse::<i64>()
        .unwrap_or(if neg { i64::MIN } else { i64::MAX });
    Ok(if neg && val != i64::MIN {
        (-val) as u64
    } else {
        val as u64
    })
}

fn strtof(memory: &mut GuestMemory, ptr: u64, endptr: u64) -> Result<f32, ExitReason> {
    let bytes = read_cstr(memory, ptr)?;
    let s = String::from_utf8_lossy(&bytes);
    let trimmed_len = s.len() - s.trim_start().len();
    let trimmed = &s[trimmed_len..];
    let mut end_idx = 0usize;
    for (i, ch) in trimmed.char_indices() {
        if ch.is_ascii_digit() || matches!(ch, '+' | '-' | '.' | 'e' | 'E') {
            end_idx = i + ch.len_utf8();
        } else {
            break;
        }
    }
    let val = trimmed[..end_idx].parse::<f32>().unwrap_or(0.0);
    if endptr != 0 {
        let final_ptr = if end_idx == 0 {
            ptr
        } else {
            ptr.wrapping_add((trimmed_len + end_idx) as u64)
        };
        memory
            .write_u64(endptr, final_ptr)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(val)
}

fn wcsicoll(memory: &GuestMemory, a: u64, b: u64) -> Result<u64, ExitReason> {
    let sa = read_wcstr(memory, a)?;
    let sb = read_wcstr(memory, b)?;
    for (&wa, &wb) in sa.iter().zip(sb.iter()) {
        let la = char::from_u32(u32::from(wa))
            .map(|c| c.to_ascii_lowercase() as u32)
            .unwrap_or(u32::from(wa));
        let lb = char::from_u32(u32::from(wb))
            .map(|c| c.to_ascii_lowercase() as u32)
            .unwrap_or(u32::from(wb));
        if la != lb {
            return Ok((la as i64 - lb as i64) as u64);
        }
    }
    Ok((sa.len() as i64 - sb.len() as i64) as u64)
}

fn strcpy_s(memory: &mut GuestMemory, dst: u64, dstsz: usize, src: u64) -> Result<u64, ExitReason> {
    if dst == 0 || dstsz == 0 || src == 0 {
        return Ok(EINVAL);
    }
    let s = read_cstr(memory, src)?;
    if s.len() + 1 > dstsz {
        memory.write_u8(dst, 0).map_err(ExitReason::MemoryFault)?;
        return Ok(ERANGE);
    }
    memory
        .write_bytes(dst, &s)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u8(dst.wrapping_add(s.len() as u64), 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn strcat_s(memory: &mut GuestMemory, dst: u64, dstsz: usize, src: u64) -> Result<u64, ExitReason> {
    if dst == 0 || dstsz == 0 || src == 0 {
        return Ok(EINVAL);
    }
    let d = read_cstr(memory, dst)?;
    let s = read_cstr(memory, src)?;
    if d.len() + s.len() + 1 > dstsz {
        memory.write_u8(dst, 0).map_err(ExitReason::MemoryFault)?;
        return Ok(ERANGE);
    }
    let base = dst.wrapping_add(d.len() as u64);
    memory
        .write_bytes(base, &s)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u8(base.wrapping_add(s.len() as u64), 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn strncpy_s(
    memory: &mut GuestMemory,
    dst: u64,
    dstsz: usize,
    src: u64,
    count: usize,
) -> Result<u64, ExitReason> {
    if dst == 0 || dstsz == 0 || src == 0 {
        return Ok(EINVAL);
    }
    let s = read_cstr_prefix(memory, src, count)?;
    let copy_len = s.len();
    if copy_len + 1 > dstsz {
        memory.write_u8(dst, 0).map_err(ExitReason::MemoryFault)?;
        return Ok(ERANGE);
    }
    memory
        .write_bytes(dst, &s[..copy_len])
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u8(dst.wrapping_add(copy_len as u64), 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn strtok_impl(
    memory: &mut GuestMemory,
    s: u64,
    delim: u64,
    ctx_ptr: u64,
) -> Result<u64, ExitReason> {
    let mut cur = if s != 0 {
        s
    } else {
        memory.read_u64(ctx_ptr).map_err(ExitReason::MemoryFault)?
    };
    if cur == 0 {
        return Ok(0);
    }
    let delims = read_cstr(memory, delim)?;
    loop {
        let b = memory.read_u8(cur).map_err(ExitReason::MemoryFault)?;
        if b == 0 {
            memory
                .write_u64(ctx_ptr, 0)
                .map_err(ExitReason::MemoryFault)?;
            return Ok(0);
        }
        if !delims.contains(&b) {
            break;
        }
        cur = cur.wrapping_add(1);
    }
    let start = cur;
    loop {
        let b = memory.read_u8(cur).map_err(ExitReason::MemoryFault)?;
        if b == 0 {
            memory
                .write_u64(ctx_ptr, cur)
                .map_err(ExitReason::MemoryFault)?;
            return Ok(start);
        }
        if delims.contains(&b) {
            memory.write_u8(cur, 0).map_err(ExitReason::MemoryFault)?;
            let next = cur.wrapping_add(1);
            memory
                .write_u64(ctx_ptr, next)
                .map_err(ExitReason::MemoryFault)?;
            return Ok(start);
        }
        cur = cur.wrapping_add(1);
    }
}

fn wcscat_s(memory: &mut GuestMemory, dst: u64, dstsz: usize, src: u64) -> Result<u64, ExitReason> {
    if dst == 0 || dstsz == 0 || src == 0 {
        return Ok(EINVAL);
    }
    let d = read_wcstr(memory, dst)?;
    let s = read_wcstr(memory, src)?;
    if d.len() + s.len() + 1 > dstsz {
        memory.write_u16(dst, 0).map_err(ExitReason::MemoryFault)?;
        return Ok(ERANGE);
    }
    let mut addr = dst.wrapping_add((d.len() * 2) as u64);
    for w in s {
        memory.write_u16(addr, w).map_err(ExitReason::MemoryFault)?;
        addr = addr.wrapping_add(2);
    }
    memory.write_u16(addr, 0).map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn wcsncpy(memory: &mut GuestMemory, dst: u64, src: u64, count: usize) -> Result<u64, ExitReason> {
    let s = read_wcstr_prefix(memory, src, count)?;
    for i in 0..count {
        let w = s.get(i).copied().unwrap_or(0);
        let byte_offset = (i as u64).checked_mul(2).ok_or(ExitReason::MemoryFault(
            crate::memory::MemoryError::Overflow,
        ))?;
        let address = dst.checked_add(byte_offset).ok_or(ExitReason::MemoryFault(
            crate::memory::MemoryError::Overflow,
        ))?;
        memory
            .write_u16(address, w)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_and_manipulates_strings() {
        let mut mem = GuestMemory::new();
        let base = 0x10_0000u64;
        mem.map_region(base, 0x2000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        mem.write_bytes(base, b"  -9223372036854775807\0").unwrap();
        assert_eq!(
            atoll(&mem, base),
            Ok((-9_223_372_036_854_775_807i64) as u64)
        );

        mem.write_bytes(base + 0x100, b"hello\0").unwrap();
        mem.write_bytes(base + 0x110, b"HELLO\0").unwrap();

        assert_eq!(strcpy_s(&mut mem, base + 0x200, 16, base + 0x100), Ok(0));
        assert_eq!(strcat_s(&mut mem, base + 0x200, 16, base + 0x110), Ok(0));
        let mut out = [0u8; 10];
        mem.read_bytes(base + 0x200, &mut out).unwrap();
        assert_eq!(&out, b"helloHELLO");
    }

    #[test]
    fn bounded_narrow_copy_does_not_scan_past_guest_page() {
        let mut mem = GuestMemory::new();
        let source_page = 0x10_0000u64;
        let destination_page = 0x20_0000u64;
        mem.map_region(
            source_page,
            0x1000,
            crate::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();
        mem.map_region(
            destination_page,
            0x1000,
            crate::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();
        let source = source_page + 0xffe;
        mem.write_bytes(source, b"ab").unwrap();

        assert_eq!(strncpy_s(&mut mem, destination_page, 3, source, 2), Ok(0));
        let mut result = [0u8; 3];
        mem.read_bytes(destination_page, &mut result).unwrap();
        assert_eq!(result, *b"ab\0");
    }

    #[test]
    fn bounded_utf16_copy_does_not_scan_past_guest_page() {
        let mut mem = GuestMemory::new();
        let source_page = 0x10_0000u64;
        let destination_page = 0x20_0000u64;
        mem.map_region(
            source_page,
            0x1000,
            crate::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();
        mem.map_region(
            destination_page,
            0x1000,
            crate::memory::MemoryPermissions::READ_WRITE,
        )
        .unwrap();
        let source = source_page + 0xffc;
        mem.write_u16(source, u16::from(b'A')).unwrap();
        mem.write_u16(source + 2, u16::from(b'B')).unwrap();

        assert_eq!(
            wcsncpy(&mut mem, destination_page, source, 2),
            Ok(destination_page)
        );
        assert_eq!(mem.read_u16(destination_page).unwrap(), u16::from(b'A'));
        assert_eq!(mem.read_u16(destination_page + 2).unwrap(), u16::from(b'B'));
    }
}

// Typed implementations behind the generated catalog adapters.

use crate::runtime::{Float32, ServiceContext};

type Outcome<T> = Result<T, ExitReason>;

pub fn atoll_s(context: &mut ServiceContext<'_>, input: u64) -> Outcome<u64> {
    atoll(context.memory, input)
}

/// strtof: the parse result travels in xmm0 as the float return; the end
/// pointer, when not null, receives the first unconverted address.
pub fn strtof_s(context: &mut ServiceContext<'_>, input: u64, endptr: u64) -> Outcome<Float32> {
    Ok(Float32(strtof(context.memory, input, endptr)?.to_bits()))
}

pub fn wcsicoll_s(context: &mut ServiceContext<'_>, a: u64, b: u64) -> Outcome<u64> {
    wcsicoll(context.memory, a, b)
}

pub fn strcpy_s_s(
    context: &mut ServiceContext<'_>,
    dst: u64,
    dstsz: u64,
    src: u64,
) -> Outcome<u64> {
    strcpy_s(context.memory, dst, dstsz as usize, src)
}

pub fn strcat_s_s(
    context: &mut ServiceContext<'_>,
    dst: u64,
    dstsz: u64,
    src: u64,
) -> Outcome<u64> {
    strcat_s(context.memory, dst, dstsz as usize, src)
}

/// strncpy_s: the count is the fifth argument — the probe binaries pass it
/// past the register four, so it travels on the stack exactly as the
/// handwritten registration read it.
pub fn strncpy_s_s(
    context: &mut ServiceContext<'_>,
    dst: u64,
    dstsz: u64,
    src: u64,
    _unused: u64,
    count: u64,
) -> Outcome<u64> {
    strncpy_s(context.memory, dst, dstsz as usize, src, count as usize)
}

/// strtok_s: the context is the caller-owned pointer the CRT documents; the
/// legacy static fallback never fired because the registration always
/// passed it.
pub fn strtok_s_s(context: &mut ServiceContext<'_>, s: u64, delim: u64, ctx: u64) -> Outcome<u64> {
    strtok_impl(context.memory, s, delim, ctx)
}

pub fn wcscat_s_s(
    context: &mut ServiceContext<'_>,
    dst: u64,
    dstsz: u64,
    src: u64,
) -> Outcome<u64> {
    wcscat_s(context.memory, dst, dstsz as usize, src)
}

pub fn wcsncpy_s(context: &mut ServiceContext<'_>, dst: u64, src: u64, count: u64) -> Outcome<u64> {
    wcsncpy(context.memory, dst, src, count as usize)
}
