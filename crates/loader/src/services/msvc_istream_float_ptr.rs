// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 `basic_istream<char, char_traits<char>>` formatted extraction
//! (`operator>>`) for floating-point (`float`, `double`, `long double`) and
//! `void*` pointer types.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::GuestMemory;
use crate::services::msvc_ios_lifecycle::{BASIC_IOS_LAST_FIELD, field};

#[cfg(test)]
const ISTREAM_IOS: u64 = 24;

const IOS_STATE_OFFSET: u64 = 16;
const IOS_FLAGS_OFFSET: u64 = 24;
const IOS_RDBUF_OFFSET: u64 = 72;

const GOODBIT: u32 = 0;
const EOFBIT: u32 = 1;
const FAILBIT: u32 = 2;
const SKIPWS: u32 = 0x0001;

use super::msvc_streambuf::{IGCOUNT as STREAMBUF_GCOUNT_PTR, IGNEXT as STREAMBUF_GNEXT_PTR};

#[derive(Clone, Copy)]
enum ExtractKind {
    F32,
    F64,
    Ptr,
}

fn sgetc(memory: &GuestMemory, rdbuf: u64) -> Result<Option<u8>, ExitReason> {
    let gcount_ptr = memory
        .read_u64(field(rdbuf, STREAMBUF_GCOUNT_PTR)?)
        .map_err(ExitReason::MemoryFault)?;
    if gcount_ptr == 0 {
        return Ok(None);
    }
    let count = memory
        .read_u32(gcount_ptr)
        .map_err(ExitReason::MemoryFault)? as i32;
    if count <= 0 {
        return Ok(None);
    }
    let gnext_ptr = memory
        .read_u64(field(rdbuf, STREAMBUF_GNEXT_PTR)?)
        .map_err(ExitReason::MemoryFault)?;
    if gnext_ptr == 0 {
        return Ok(None);
    }
    let cur = memory
        .read_u64(gnext_ptr)
        .map_err(ExitReason::MemoryFault)?;
    if cur == 0 {
        return Ok(None);
    }
    Ok(Some(memory.read_u8(cur).map_err(ExitReason::MemoryFault)?))
}

fn sbumpc(memory: &mut GuestMemory, rdbuf: u64) -> Result<Option<u8>, ExitReason> {
    let gcount_ptr = memory
        .read_u64(field(rdbuf, STREAMBUF_GCOUNT_PTR)?)
        .map_err(ExitReason::MemoryFault)?;
    if gcount_ptr == 0 {
        return Ok(None);
    }
    let count = memory
        .read_u32(gcount_ptr)
        .map_err(ExitReason::MemoryFault)? as i32;
    if count <= 0 {
        return Ok(None);
    }
    let gnext_ptr = memory
        .read_u64(field(rdbuf, STREAMBUF_GNEXT_PTR)?)
        .map_err(ExitReason::MemoryFault)?;
    if gnext_ptr == 0 {
        return Ok(None);
    }
    let cur = memory
        .read_u64(gnext_ptr)
        .map_err(ExitReason::MemoryFault)?;
    if cur == 0 {
        return Ok(None);
    }
    let byte = memory.read_u8(cur).map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(gnext_ptr, cur.wrapping_add(1))
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(gcount_ptr, (count - 1) as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(Some(byte))
}

fn is_ascii_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C)
}

fn extract_value(
    memory: &mut GuestMemory,
    istream: u64,
    out_ptr: u64,
    kind: ExtractKind,
) -> Result<u64, ExitReason> {
    let ios = super::msvc_ios_lifecycle::input_ios(memory, istream)?;
    memory
        .read_u64(field(ios, BASIC_IOS_LAST_FIELD)?)
        .map_err(ExitReason::MemoryFault)?;

    let mut state = memory
        .read_u32(field(ios, IOS_STATE_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let flags = memory
        .read_u32(field(ios, IOS_FLAGS_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let rdbuf = memory
        .read_u64(field(ios, IOS_RDBUF_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;

    if state != GOODBIT || rdbuf == 0 {
        state |= FAILBIT;
        memory
            .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(istream);
    }

    if (flags & SKIPWS) != 0 {
        loop {
            match sgetc(memory, rdbuf)? {
                Some(b) if is_ascii_ws(b) => {
                    let _ = sbumpc(memory, rdbuf)?;
                }
                Some(_) => break,
                None => {
                    state |= EOFBIT | FAILBIT;
                    memory
                        .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
                        .map_err(ExitReason::MemoryFault)?;
                    return Ok(istream);
                }
            }
        }
    }

    match kind {
        ExtractKind::Ptr => extract_ptr(memory, istream, ios, rdbuf, out_ptr, state),
        ExtractKind::F32 | ExtractKind::F64 => {
            extract_float(memory, istream, ios, rdbuf, out_ptr, kind, state)
        }
    }
}

fn extract_ptr(
    memory: &mut GuestMemory,
    istream: u64,
    ios: u64,
    rdbuf: u64,
    out_ptr: u64,
    mut state: u32,
) -> Result<u64, ExitReason> {
    let mut digits = 0usize;
    let mut acc: u64 = 0;
    let mut overflow = false;

    if sgetc(memory, rdbuf)? == Some(b'0') {
        let _ = sbumpc(memory, rdbuf)?;
        if matches!(sgetc(memory, rdbuf)?, Some(b'x' | b'X')) {
            let _ = sbumpc(memory, rdbuf)?;
        } else {
            digits = 1;
        }
    }

    while let Some(b) = sgetc(memory, rdbuf)? {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u64,
            b'a'..=b'f' => (b - b'a' + 10) as u64,
            b'A'..=b'F' => (b - b'A' + 10) as u64,
            _ => break,
        };
        let _ = sbumpc(memory, rdbuf)?;
        digits += 1;
        if let Some(next) = acc.checked_mul(16).and_then(|v| v.checked_add(d)) {
            acc = next;
        } else {
            overflow = true;
        }
    }

    if sgetc(memory, rdbuf)?.is_none() {
        state |= EOFBIT;
    }
    if digits == 0 || overflow {
        state |= FAILBIT;
        if overflow {
            memory
                .write_u64(out_ptr, u64::MAX)
                .map_err(ExitReason::MemoryFault)?;
        }
    } else {
        memory
            .write_u64(out_ptr, acc)
            .map_err(ExitReason::MemoryFault)?;
    }
    memory
        .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
        .map_err(ExitReason::MemoryFault)?;
    Ok(istream)
}

fn extract_float(
    memory: &mut GuestMemory,
    istream: u64,
    ios: u64,
    rdbuf: u64,
    out_ptr: u64,
    kind: ExtractKind,
    mut state: u32,
) -> Result<u64, ExitReason> {
    let mut buf = String::new();
    if matches!(sgetc(memory, rdbuf)?, Some(b'+' | b'-'))
        && let Some(sign) = sbumpc(memory, rdbuf)?
    {
        buf.push(sign as char);
    }

    let mut has_digits = false;
    while let Some(b) = sgetc(memory, rdbuf)? {
        if b.is_ascii_digit() {
            has_digits = true;
            buf.push(b as char);
            let _ = sbumpc(memory, rdbuf)?;
        } else {
            break;
        }
    }
    if sgetc(memory, rdbuf)? == Some(b'.') {
        buf.push('.');
        let _ = sbumpc(memory, rdbuf)?;
        while let Some(b) = sgetc(memory, rdbuf)? {
            if b.is_ascii_digit() {
                has_digits = true;
                buf.push(b as char);
                let _ = sbumpc(memory, rdbuf)?;
            } else {
                break;
            }
        }
    }
    if has_digits && matches!(sgetc(memory, rdbuf)?, Some(b'e' | b'E')) {
        let mut exp = String::new();
        exp.push(sbumpc(memory, rdbuf)?.unwrap_or(b'e') as char);
        if matches!(sgetc(memory, rdbuf)?, Some(b'+' | b'-'))
            && let Some(s) = sbumpc(memory, rdbuf)?
        {
            exp.push(s as char);
        }
        let mut exp_digits = false;
        while let Some(b) = sgetc(memory, rdbuf)? {
            if b.is_ascii_digit() {
                exp_digits = true;
                exp.push(b as char);
                let _ = sbumpc(memory, rdbuf)?;
            } else {
                break;
            }
        }
        if exp_digits {
            buf.push_str(&exp);
        } else {
            has_digits = false;
        }
    }

    if sgetc(memory, rdbuf)?.is_none() {
        state |= EOFBIT;
    }

    if !has_digits {
        state |= FAILBIT;
        memory
            .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(istream);
    }

    match kind {
        ExtractKind::F32 => match buf.parse::<f32>() {
            Ok(v) if v.is_finite() => {
                memory
                    .write_u32(out_ptr, v.to_bits())
                    .map_err(ExitReason::MemoryFault)?;
            }
            _ => {
                state |= FAILBIT;
            }
        },
        ExtractKind::F64 => match buf.parse::<f64>() {
            Ok(v) if v.is_finite() => {
                memory
                    .write_u64(out_ptr, v.to_bits())
                    .map_err(ExitReason::MemoryFault)?;
            }
            _ => {
                state |= FAILBIT;
            }
        },
        ExtractKind::Ptr => unreachable!(),
    }

    memory
        .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
        .map_err(ExitReason::MemoryFault)?;
    Ok(istream)
}

/// Extraction into the Ptr output cell.
pub(super) fn extract_ptr_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_value(memory, istream, out, ExtractKind::Ptr)
}

// ---- typed implementations, one per catalog handler ----

// Each wrapper fixes the extraction kind.

/// Extraction into the F32 output cell.
pub(super) fn extract_f32_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_value(memory, istream, out, ExtractKind::F32)
}

/// Extraction into the F64 output cell.
pub(super) fn extract_f64_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_value(memory, istream, out, ExtractKind::F64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_istream(input: &[u8], flags: u32) -> (GuestMemory, u64, u64) {
        let mut memory = GuestMemory::new();
        let base = 0x10_0000u64;
        memory
            .map_region(base, 0x4000, crate::memory::MemoryPermissions::READ_WRITE)
            .expect("map");
        let istream = base;
        memory.write_u64(istream, base + 0x800).unwrap();
        memory.write_u32(base + 0x804, 24).unwrap();
        let ios = istream + ISTREAM_IOS;
        let rdbuf = base + 0x1000;
        let gnext_ptr = base + 0x1200;
        let gcount_ptr = base + 0x1208;
        let buf = base + 0x2000;
        let out_ptr = base + 0x3000;

        memory.write_bytes(buf, input).expect("write input");
        memory.write_u64(gnext_ptr, buf).expect("write gnext");
        memory
            .write_u32(gcount_ptr, input.len() as u32)
            .expect("write gcount");
        memory
            .write_u64(rdbuf + STREAMBUF_GNEXT_PTR, gnext_ptr)
            .expect("write rdbuf gnext");
        memory
            .write_u64(rdbuf + STREAMBUF_GCOUNT_PTR, gcount_ptr)
            .expect("write rdbuf gcount");

        memory
            .write_u32(ios + IOS_STATE_OFFSET, GOODBIT)
            .expect("write state");
        memory
            .write_u32(ios + IOS_FLAGS_OFFSET, flags)
            .expect("write flags");
        memory
            .write_u64(ios + IOS_RDBUF_OFFSET, rdbuf)
            .expect("write rdbuf");

        (memory, istream, out_ptr)
    }

    #[test]
    fn extracts_floats_and_pointers() {
        let (mut mem, istream, out) = setup_istream(b"  -1.25e2 0x1234abcd", SKIPWS);
        assert_eq!(
            extract_value(&mut mem, istream, out, ExtractKind::F64),
            Ok(istream)
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), -125.0);
        assert_eq!(
            mem.read_u32(istream + ISTREAM_IOS + IOS_STATE_OFFSET)
                .unwrap(),
            GOODBIT
        );

        assert_eq!(
            extract_value(&mut mem, istream, out, ExtractKind::Ptr),
            Ok(istream)
        );
        assert_eq!(mem.read_u64(out).unwrap(), 0x1234_abcd);
        assert_eq!(
            mem.read_u32(istream + ISTREAM_IOS + IOS_STATE_OFFSET)
                .unwrap(),
            EOFBIT
        );
    }
}
