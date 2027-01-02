// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 `basic_istream<char, char_traits<char>>` formatted extraction
//! (`operator>>`) for integer and boolean types.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use crate::services::msvc_ios_lifecycle::{BASIC_IOS_LAST_FIELD, field};

#[cfg(test)]
const ISTREAM_IOS: u64 = 24;

// ios_base offsets (x64)
const IOS_STATE_OFFSET: u64 = 16;
const IOS_FLAGS_OFFSET: u64 = 24;
const IOS_RDBUF_OFFSET: u64 = 72;

// ios_base::iostate bits
const GOODBIT: u32 = 0;
const EOFBIT: u32 = 1;
const FAILBIT: u32 = 2;

// ios_base::fmtflags bits
const SKIPWS: u32 = 0x0001;
const DEC: u32 = 0x0200;
const OCT: u32 = 0x0400;
const HEX: u32 = 0x0800;
const BASEFIELD: u32 = DEC | OCT | HEX;

use super::msvc_streambuf::{IGCOUNT as STREAMBUF_GCOUNT_PTR, IGNEXT as STREAMBUF_GNEXT_PTR};

#[derive(Clone, Copy)]
enum IntKind {
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    Bool,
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
    let byte = memory.read_u8(cur).map_err(ExitReason::MemoryFault)?;
    Ok(Some(byte))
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

fn digit_val(b: u8, radix: u32) -> Option<u64> {
    let d = match b {
        b'0'..=b'9' => (b - b'0') as u32,
        b'a'..=b'z' => (b - b'a' + 10) as u32,
        b'A'..=b'Z' => (b - b'A' + 10) as u32,
        _ => return None,
    };
    if d < radix { Some(u64::from(d)) } else { None }
}

fn extract_int(
    memory: &mut GuestMemory,
    istream: u64,
    out_ptr: u64,
    kind: IntKind,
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

    let mut negative = false;
    match sgetc(memory, rdbuf)? {
        Some(b'-') => {
            negative = true;
            let _ = sbumpc(memory, rdbuf)?;
        }
        Some(b'+') => {
            let _ = sbumpc(memory, rdbuf)?;
        }
        Some(_) => {}
        None => {
            state |= EOFBIT | FAILBIT;
            memory
                .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
                .map_err(ExitReason::MemoryFault)?;
            return Ok(istream);
        }
    }

    let mut consumed_leading_zero = false;
    let radix = match flags & BASEFIELD {
        DEC => 10,
        OCT => 8,
        HEX => 16,
        _ => {
            if sgetc(memory, rdbuf)? == Some(b'0') {
                let _ = sbumpc(memory, rdbuf)?;
                if matches!(sgetc(memory, rdbuf)?, Some(b'x' | b'X')) {
                    let _ = sbumpc(memory, rdbuf)?;
                    16
                } else {
                    // '0' already consumed; treat as valid leading zero
                    consumed_leading_zero = true;
                    8
                }
            } else {
                10
            }
        }
    };

    if radix == 16 && (flags & BASEFIELD) == HEX && sgetc(memory, rdbuf)? == Some(b'0') {
        let _ = sbumpc(memory, rdbuf)?;
        if matches!(sgetc(memory, rdbuf)?, Some(b'x' | b'X')) {
            let _ = sbumpc(memory, rdbuf)?;
        } else {
            // '0' was a valid hex digit
            let mut acc: u64 = 0;
            let mut overflow = false;
            while let Some(b) = sgetc(memory, rdbuf)? {
                let Some(d) = digit_val(b, 16) else { break };
                let _ = sbumpc(memory, rdbuf)?;
                if let Some(next) = acc.checked_mul(16).and_then(|v| v.checked_add(d)) {
                    acc = next;
                } else {
                    overflow = true;
                }
            }
            if sgetc(memory, rdbuf)?.is_none() {
                state |= EOFBIT;
            }
            return finish_int(
                memory, istream, ios, out_ptr, kind, negative, acc, overflow, state,
            );
        }
    }

    let mut digits = usize::from(consumed_leading_zero);
    let mut acc: u64 = 0;
    let mut overflow = false;
    while let Some(b) = sgetc(memory, rdbuf)? {
        let Some(d) = digit_val(b, radix) else { break };
        let _ = sbumpc(memory, rdbuf)?;
        digits += 1;
        if let Some(next) = acc
            .checked_mul(u64::from(radix))
            .and_then(|v| v.checked_add(d))
        {
            acc = next;
        } else {
            overflow = true;
        }
    }

    if sgetc(memory, rdbuf)?.is_none() {
        state |= EOFBIT;
    }

    if digits == 0 {
        state |= FAILBIT;
        memory
            .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(istream);
    }

    finish_int(
        memory, istream, ios, out_ptr, kind, negative, acc, overflow, state,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_int(
    memory: &mut GuestMemory,
    istream: u64,
    ios: u64,
    out_ptr: u64,
    kind: IntKind,
    negative: bool,
    acc: u64,
    overflow: bool,
    mut state: u32,
) -> Result<u64, ExitReason> {
    let _ = &MemoryError::Overflow;
    match kind {
        IntKind::I16 => {
            let (val, ov) = signed_clamp(acc, negative, overflow, i16::MIN as i64, i16::MAX as i64);
            if ov {
                state |= FAILBIT;
            }
            memory
                .write_u16(out_ptr, val as i16 as u16)
                .map_err(ExitReason::MemoryFault)?;
        }
        IntKind::U16 => {
            let (val, ov) = unsigned_clamp(acc, negative, overflow, u16::MAX as u64);
            if ov {
                state |= FAILBIT;
            }
            memory
                .write_u16(out_ptr, val as u16)
                .map_err(ExitReason::MemoryFault)?;
        }
        IntKind::I32 => {
            let (val, ov) = signed_clamp(acc, negative, overflow, i32::MIN as i64, i32::MAX as i64);
            if ov {
                state |= FAILBIT;
            }
            memory
                .write_u32(out_ptr, val as i32 as u32)
                .map_err(ExitReason::MemoryFault)?;
        }
        IntKind::U32 => {
            let (val, ov) = unsigned_clamp(acc, negative, overflow, u32::MAX as u64);
            if ov {
                state |= FAILBIT;
            }
            memory
                .write_u32(out_ptr, val as u32)
                .map_err(ExitReason::MemoryFault)?;
        }
        IntKind::I64 => {
            let (val, ov) = signed_clamp(acc, negative, overflow, i64::MIN, i64::MAX);
            if ov {
                state |= FAILBIT;
            }
            memory
                .write_u64(out_ptr, val as u64)
                .map_err(ExitReason::MemoryFault)?;
        }
        IntKind::U64 => {
            let (val, ov) = unsigned_clamp(acc, negative, overflow, u64::MAX);
            if ov {
                state |= FAILBIT;
            }
            memory
                .write_u64(out_ptr, val)
                .map_err(ExitReason::MemoryFault)?;
        }
        IntKind::Bool => {
            let (val, ov) = unsigned_clamp(acc, negative, overflow, 1);
            if ov {
                state |= FAILBIT;
                memory
                    .write_u8(out_ptr, 1)
                    .map_err(ExitReason::MemoryFault)?;
            } else {
                memory
                    .write_u8(out_ptr, u8::from(val != 0))
                    .map_err(ExitReason::MemoryFault)?;
            }
        }
    }
    memory
        .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
        .map_err(ExitReason::MemoryFault)?;
    Ok(istream)
}

fn signed_clamp(acc: u64, negative: bool, overflow: bool, min: i64, max: i64) -> (i64, bool) {
    if overflow {
        return (if negative { min } else { max }, true);
    }
    if negative {
        let abs_min = min.unsigned_abs();
        if acc > abs_min {
            (min, true)
        } else if acc == abs_min {
            (min, false)
        } else {
            (-(acc as i64), false)
        }
    } else if acc > max as u64 {
        (max, true)
    } else {
        (acc as i64, false)
    }
}

fn unsigned_clamp(acc: u64, negative: bool, overflow: bool, max: u64) -> (u64, bool) {
    if overflow {
        return (max, true);
    }
    if negative {
        let neg = acc.wrapping_neg();
        if neg > max { (max, true) } else { (neg, false) }
    } else if acc > max {
        (max, true)
    } else {
        (acc, false)
    }
}

// ---- typed implementations, one per catalog handler ----

// Each wrapper fixes the extraction kind.

/// Extraction into the I16 output cell.
pub(super) fn extract_i16_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_int(memory, istream, out, IntKind::I16)
}

/// Extraction into the I32 output cell.
pub(super) fn extract_i32_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_int(memory, istream, out, IntKind::I32)
}

/// Extraction into the I64 output cell.
pub(super) fn extract_i64_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_int(memory, istream, out, IntKind::I64)
}

/// Extraction into the U16 output cell.
pub(super) fn extract_u16_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_int(memory, istream, out, IntKind::U16)
}

/// Extraction into the U32 output cell.
pub(super) fn extract_u32_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_int(memory, istream, out, IntKind::U32)
}

/// Extraction into the U64 output cell.
pub(super) fn extract_u64_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_int(memory, istream, out, IntKind::U64)
}

/// Extraction into the bool output cell.
pub(super) fn extract_bool_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    istream: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    extract_int(memory, istream, out, IntKind::Bool)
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
    fn derived_stream_extracts_through_virtual_base_and_indirect_get_fields() {
        let (mut mem, stream, out) = setup_istream(b"42", DEC);
        mem.write_u32(stream + 0x804, 152).unwrap();
        mem.write_u64(stream + 152 + 72, stream + 0x1000).unwrap();
        mem.write_u32(stream + 152 + 24, DEC).unwrap();
        mem.write_u32(stream + 24 + 16, 0x1234).unwrap();
        assert_eq!(extract_int(&mut mem, stream, out, IntKind::U32), Ok(stream));
        assert_eq!(mem.read_u32(out).unwrap(), 42);
        assert_eq!(mem.read_u32(stream + 40).unwrap(), 0x1234);
        assert_eq!(mem.read_u64(stream + 0x1000 + 56).unwrap(), stream + 0x1200);
        assert_eq!(mem.read_u64(stream + 0x1000 + 80).unwrap(), stream + 0x1208);
    }

    #[test]
    fn extracts_signed_and_unsigned_integers_with_whitespace_and_base() {
        let (mut mem, istream, out) = setup_istream(b"  -42 0x1a", SKIPWS | DEC);
        assert_eq!(
            extract_int(&mut mem, istream, out, IntKind::I32),
            Ok(istream)
        );
        assert_eq!(mem.read_u32(out).unwrap() as i32, -42);
        assert_eq!(
            mem.read_u32(istream + ISTREAM_IOS + IOS_STATE_OFFSET)
                .unwrap(),
            GOODBIT
        );

        // Switch to auto base (0) for 0x1a
        mem.write_u32(istream + ISTREAM_IOS + IOS_FLAGS_OFFSET, SKIPWS)
            .unwrap();
        assert_eq!(
            extract_int(&mut mem, istream, out, IntKind::U32),
            Ok(istream)
        );
        assert_eq!(mem.read_u32(out).unwrap(), 0x1a);
        assert_eq!(
            mem.read_u32(istream + ISTREAM_IOS + IOS_STATE_OFFSET)
                .unwrap(),
            EOFBIT
        );
    }

    #[test]
    fn auto_base_zero_is_a_valid_complete_integer() {
        let (mut mem, istream, out) = setup_istream(b"0", SKIPWS);
        assert_eq!(
            extract_int(&mut mem, istream, out, IntKind::U32),
            Ok(istream)
        );
        assert_eq!(mem.read_u32(out).unwrap(), 0);
        assert_eq!(
            mem.read_u32(istream + ISTREAM_IOS + IOS_STATE_OFFSET)
                .unwrap(),
            EOFBIT
        );
    }

    #[test]
    fn sets_failbit_on_overflow_and_empty_input() {
        let (mut mem, istream, out) = setup_istream(b"99999999999999", SKIPWS | DEC);
        assert_eq!(
            extract_int(&mut mem, istream, out, IntKind::I32),
            Ok(istream)
        );
        assert_eq!(mem.read_u32(out).unwrap() as i32, i32::MAX);
        assert_eq!(
            mem.read_u32(istream + ISTREAM_IOS + IOS_STATE_OFFSET)
                .unwrap(),
            FAILBIT | EOFBIT
        );

        let (mut mem2, istream2, out2) = setup_istream(b"   ", SKIPWS | DEC);
        assert_eq!(
            extract_int(&mut mem2, istream2, out2, IntKind::I32),
            Ok(istream2)
        );
        assert_eq!(
            mem2.read_u32(istream2 + ISTREAM_IOS + IOS_STATE_OFFSET)
                .unwrap(),
            FAILBIT | EOFBIT
        );
    }
}
