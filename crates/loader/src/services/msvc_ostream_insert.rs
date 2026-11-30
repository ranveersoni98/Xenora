// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 `basic_ostream<char, char_traits<char>>` formatted insertion
//! (`operator<<`) for integer and boolean types (#1513).

use crate::cpu::ExitReason;
use crate::imports::ImportRegistry;
use crate::memory::GuestMemory;
use crate::services::msvc_ios_lifecycle::{BASIC_IOS_LAST_FIELD, field};

const MSVCP140: &str = "msvcp140.dll";
const OSTREAM_IOS: u64 = 16;

// ios_base / basic_ios x64 offsets
const IOS_STATE_OFFSET: u64 = 16;
const IOS_FLAGS_OFFSET: u64 = 24;
const IOS_PRECISION_OFFSET: u64 = 32;
const IOS_WIDTH_OFFSET: u64 = 40;
const IOS_RDBUF_OFFSET: u64 = 72;
const IOS_FILL_OFFSET: u64 = 88;

// ios_base::iostate
const GOODBIT: u32 = 0;
const FAILBIT: u32 = 2;
const BADBIT: u32 = 4;

// ios_base::fmtflags
const SHOWBASE: u32 = 0x0002;
const SHOWPOS: u32 = 0x0004;
const UPPERCASE: u32 = 0x0008;
const SHOWPOINT: u32 = 0x0010;
const LEFT: u32 = 0x0040;
const RIGHT: u32 = 0x0080;
const INTERNAL: u32 = 0x0100;
const ADJUSTFIELD: u32 = LEFT | RIGHT | INTERNAL;
const DEC: u32 = 0x0200;
const OCT: u32 = 0x0400;
const HEX: u32 = 0x0800;
const BASEFIELD: u32 = DEC | OCT | HEX;
const SCIENTIFIC: u32 = 0x1000;
const FIXED: u32 = 0x2000;
const FLOATFIELD: u32 = SCIENTIFIC | FIXED;
const BOOLALPHA: u32 = 0x4000;

// basic_streambuf<char> put-pointer offsets
const STREAMBUF_PNEXT_PTR: u64 = 48;
const STREAMBUF_PCOUNT_PTR: u64 = 64;

#[derive(Clone, Copy)]
enum InsertKind {
    Bool,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
}

const EXPORTS: &[(&str, InsertKind)] = &[
    (
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@_N@Z",
        InsertKind::Bool,
    ),
    (
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@F@Z",
        InsertKind::I16,
    ),
    (
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@G@Z",
        InsertKind::U16,
    ),
    (
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@H@Z",
        InsertKind::I32,
    ),
    (
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@I@Z",
        InsertKind::U32,
    ),
    (
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@J@Z",
        InsertKind::I32,
    ),
    (
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@K@Z",
        InsertKind::U32,
    ),
    (
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@_J@Z",
        InsertKind::I64,
    ),
    (
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@_K@Z",
        InsertKind::U64,
    ),
];

fn sputc(memory: &mut GuestMemory, rdbuf: u64, byte: u8) -> Result<bool, ExitReason> {
    let pcount_ptr = memory
        .read_u64(field(rdbuf, STREAMBUF_PCOUNT_PTR)?)
        .map_err(ExitReason::MemoryFault)?;
    if pcount_ptr == 0 {
        return Ok(false);
    }
    let count = memory
        .read_u32(pcount_ptr)
        .map_err(ExitReason::MemoryFault)? as i32;
    if count <= 0 {
        return Ok(false);
    }
    let pnext_ptr = memory
        .read_u64(field(rdbuf, STREAMBUF_PNEXT_PTR)?)
        .map_err(ExitReason::MemoryFault)?;
    if pnext_ptr == 0 {
        return Ok(false);
    }
    let cur = memory
        .read_u64(pnext_ptr)
        .map_err(ExitReason::MemoryFault)?;
    if cur == 0 {
        return Ok(false);
    }
    memory
        .write_u8(cur, byte)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(pnext_ptr, cur.wrapping_add(1))
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(pcount_ptr, (count - 1) as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

fn format_number(raw: u64, kind: InsertKind, flags: u32) -> (String, String) {
    if matches!(kind, InsertKind::Bool) {
        let b = (raw & 0xFF) != 0;
        if (flags & BOOLALPHA) != 0 {
            return (String::new(), if b { "true" } else { "false" }.to_owned());
        }
        return (String::new(), if b { "1" } else { "0" }.to_owned());
    }

    let (signed_val, unsigned_val, is_signed) = match kind {
        InsertKind::I16 => (i64::from(raw as i16), raw as u16 as u64, true),
        InsertKind::U16 => (0, raw as u16 as u64, false),
        InsertKind::I32 => (i64::from(raw as i32), raw as u32 as u64, true),
        InsertKind::U32 => (0, raw as u32 as u64, false),
        InsertKind::I64 => (raw as i64, raw, true),
        InsertKind::U64 => (0, raw, false),
        InsertKind::Bool => unreachable!(),
    };

    let base = match flags & BASEFIELD {
        OCT => 8,
        HEX => 16,
        _ => 10,
    };

    let mut prefix = String::new();
    let mag: u64 = if base == 10 && is_signed {
        if signed_val < 0 {
            prefix.push('-');
            signed_val.unsigned_abs()
        } else {
            if (flags & SHOWPOS) != 0 {
                prefix.push('+');
            }
            signed_val as u64
        }
    } else {
        if (flags & SHOWBASE) != 0 && unsigned_val != 0 {
            match base {
                8 => prefix.push('0'),
                16 => prefix.push_str(if (flags & UPPERCASE) != 0 { "0X" } else { "0x" }),
                _ => {}
            }
        }
        unsigned_val
    };

    let digits = match base {
        8 => format!("{mag:o}"),
        16 => {
            if (flags & UPPERCASE) != 0 {
                format!("{mag:X}")
            } else {
                format!("{mag:x}")
            }
        }
        _ => format!("{mag}"),
    };

    (prefix, digits)
}

fn insert_value(
    memory: &mut GuestMemory,
    ostream: u64,
    raw: u64,
    kind: InsertKind,
) -> Result<u64, ExitReason> {
    let ios = field(ostream, OSTREAM_IOS)?;
    memory
        .read_u64(field(ios, BASIC_IOS_LAST_FIELD)?)
        .map_err(ExitReason::MemoryFault)?;

    let mut state = memory
        .read_u32(field(ios, IOS_STATE_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let flags = memory
        .read_u32(field(ios, IOS_FLAGS_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let width = memory
        .read_u64(field(ios, IOS_WIDTH_OFFSET)?)
        .map_err(ExitReason::MemoryFault)? as i64;
    let rdbuf = memory
        .read_u64(field(ios, IOS_RDBUF_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let fill = memory
        .read_u8(field(ios, IOS_FILL_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let fill = if fill == 0 { b' ' } else { fill };

    if state != GOODBIT || rdbuf == 0 {
        state |= FAILBIT;
        memory
            .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(ostream);
    }

    let (prefix, digits) = format_number(raw, kind, flags);
    let total_len = (prefix.len() + digits.len()) as i64;
    let pad = if width > total_len {
        (width - total_len) as usize
    } else {
        0
    };

    let mut ok = true;
    match flags & ADJUSTFIELD {
        LEFT => {
            for b in prefix.bytes().chain(digits.bytes()) {
                if !sputc(memory, rdbuf, b)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                for _ in 0..pad {
                    if !sputc(memory, rdbuf, fill)? {
                        ok = false;
                        break;
                    }
                }
            }
        }
        INTERNAL => {
            for b in prefix.bytes() {
                if !sputc(memory, rdbuf, b)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                for _ in 0..pad {
                    if !sputc(memory, rdbuf, fill)? {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                for b in digits.bytes() {
                    if !sputc(memory, rdbuf, b)? {
                        ok = false;
                        break;
                    }
                }
            }
        }
        _ => {
            // RIGHT or default
            for _ in 0..pad {
                if !sputc(memory, rdbuf, fill)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                for b in prefix.bytes().chain(digits.bytes()) {
                    if !sputc(memory, rdbuf, b)? {
                        ok = false;
                        break;
                    }
                }
            }
        }
    }

    // Reset width to 0 after formatted insertion
    memory
        .write_u64(field(ios, IOS_WIDTH_OFFSET)?, 0)
        .map_err(ExitReason::MemoryFault)?;

    if !ok {
        state |= BADBIT;
        memory
            .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
            .map_err(ExitReason::MemoryFault)?;
    }

    Ok(ostream)
}

pub(super) fn register(_registry: &mut ImportRegistry) {
    // Every service in this module lives in the typed runtime-service
    // catalog: the insertion operators for the integral, floating-point and
    // pointer value families.
}

// ---- typed implementations, one per catalog handler ----

macro_rules! insert_integral {
    ($name:ident, $kind:expr, $doc:literal) => {
        #[doc = $doc]
        pub(super) fn $name(
            memory: &mut GuestMemory,
            ostream: u64,
            value: u64,
        ) -> Result<u64, ExitReason> {
            insert_value(memory, ostream, value, $kind)
        }
    };
}

insert_integral!(
    insert_bool_typed,
    InsertKind::Bool,
    "Insertion of a boolean value through the integral formatting path."
);
insert_integral!(
    insert_i16_typed,
    InsertKind::I16,
    "Insertion of a signed 16-bit value."
);
insert_integral!(
    insert_u16_typed,
    InsertKind::U16,
    "Insertion of an unsigned 16-bit value."
);
insert_integral!(
    insert_i32_typed,
    InsertKind::I32,
    "Insertion of a signed 32-bit value."
);
insert_integral!(
    insert_u32_typed,
    InsertKind::U32,
    "Insertion of an unsigned 32-bit value."
);
insert_integral!(
    insert_i64_typed,
    InsertKind::I64,
    "Insertion of a signed 64-bit value."
);
insert_integral!(
    insert_u64_typed,
    InsertKind::U64,
    "Insertion of an unsigned 64-bit value."
);

/// Insertion of a single-precision floating-point value, arriving through
/// the typed floating-point ABI exactly as the compiled library passes it.
pub(super) fn insert_float_typed(
    memory: &mut GuestMemory,
    ostream: u64,
    value: f32,
) -> Result<u64, ExitReason> {
    insert_float(memory, ostream, f64::from(value))
}

/// Insertion of a double-precision floating-point value.
pub(super) fn insert_double_typed(
    memory: &mut GuestMemory,
    ostream: u64,
    value: f64,
) -> Result<u64, ExitReason> {
    insert_float(memory, ostream, value)
}

/// Insertion of a pointer value through the void-pointer formatting path.
pub(super) fn insert_ptr_typed(
    memory: &mut GuestMemory,
    ostream: u64,
    value: u64,
) -> Result<u64, ExitReason> {
    insert_ptr(memory, ostream, value)
}

fn format_float_parts(val: f64, flags: u32, precision: usize) -> (String, String) {
    let upper = (flags & UPPERCASE) != 0;
    let mut prefix = String::new();
    if val.is_nan() {
        if val.is_sign_negative() {
            prefix.push('-');
        } else if (flags & SHOWPOS) != 0 {
            prefix.push('+');
        }
        return (prefix, if upper { "NAN" } else { "nan" }.to_owned());
    }
    if val.is_infinite() {
        if val.is_sign_negative() {
            prefix.push('-');
        } else if (flags & SHOWPOS) != 0 {
            prefix.push('+');
        }
        return (prefix, if upper { "INF" } else { "inf" }.to_owned());
    }
    if val.is_sign_negative() {
        prefix.push('-');
    } else if (flags & SHOWPOS) != 0 {
        prefix.push('+');
    }
    let abs = val.abs();
    let mut body = match flags & FLOATFIELD {
        FIXED => format!("{abs:.prec$}", prec = precision),
        SCIENTIFIC => {
            let s = format!("{abs:.prec$e}", prec = precision);
            if upper { s.replace('e', "E") } else { s }
        }
        _ => {
            let prec = precision.max(1);
            let s = format!("{abs:.prec$}", prec = prec);
            if (flags & SHOWPOINT) == 0 && s.contains('.') {
                s.trim_end_matches('0').trim_end_matches('.').to_owned()
            } else {
                s
            }
        }
    };
    if (flags & SHOWPOINT) != 0 && !body.contains('.') {
        body.push('.');
    }
    (prefix, body)
}

#[allow(clippy::too_many_arguments)] // Stream state is read once and shared by all padding paths.
fn emit_padded(
    memory: &mut GuestMemory,
    ostream: u64,
    ios: u64,
    rdbuf: u64,
    flags: u32,
    width: i64,
    fill: u8,
    mut state: u32,
    prefix: &str,
    body: &str,
) -> Result<u64, ExitReason> {
    let total_len = (prefix.len() + body.len()) as i64;
    let pad = if width > total_len {
        (width - total_len) as usize
    } else {
        0
    };
    let mut ok = true;
    match flags & ADJUSTFIELD {
        LEFT => {
            for b in prefix.bytes().chain(body.bytes()) {
                if !sputc(memory, rdbuf, b)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                for _ in 0..pad {
                    if !sputc(memory, rdbuf, fill)? {
                        ok = false;
                        break;
                    }
                }
            }
        }
        INTERNAL => {
            for b in prefix.bytes() {
                if !sputc(memory, rdbuf, b)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                for _ in 0..pad {
                    if !sputc(memory, rdbuf, fill)? {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                for b in body.bytes() {
                    if !sputc(memory, rdbuf, b)? {
                        ok = false;
                        break;
                    }
                }
            }
        }
        _ => {
            for _ in 0..pad {
                if !sputc(memory, rdbuf, fill)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                for b in prefix.bytes().chain(body.bytes()) {
                    if !sputc(memory, rdbuf, b)? {
                        ok = false;
                        break;
                    }
                }
            }
        }
    }
    memory
        .write_u64(field(ios, IOS_WIDTH_OFFSET)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    if !ok {
        state |= BADBIT;
        memory
            .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(ostream)
}

fn insert_float(memory: &mut GuestMemory, ostream: u64, val: f64) -> Result<u64, ExitReason> {
    let ios = field(ostream, OSTREAM_IOS)?;
    memory
        .read_u64(field(ios, BASIC_IOS_LAST_FIELD)?)
        .map_err(ExitReason::MemoryFault)?;
    let mut state = memory
        .read_u32(field(ios, IOS_STATE_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let flags = memory
        .read_u32(field(ios, IOS_FLAGS_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let precision = (memory
        .read_u64(field(ios, IOS_PRECISION_OFFSET)?)
        .map_err(ExitReason::MemoryFault)? as i64)
        .max(0) as usize;
    let width = memory
        .read_u64(field(ios, IOS_WIDTH_OFFSET)?)
        .map_err(ExitReason::MemoryFault)? as i64;
    let rdbuf = memory
        .read_u64(field(ios, IOS_RDBUF_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let fill = memory
        .read_u8(field(ios, IOS_FILL_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let fill = if fill == 0 { b' ' } else { fill };

    if state != GOODBIT || rdbuf == 0 {
        state |= FAILBIT;
        memory
            .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(ostream);
    }
    let (prefix, body) = format_float_parts(val, flags, precision);
    emit_padded(
        memory, ostream, ios, rdbuf, flags, width, fill, state, &prefix, &body,
    )
}

fn insert_ptr(memory: &mut GuestMemory, ostream: u64, ptr: u64) -> Result<u64, ExitReason> {
    let ios = field(ostream, OSTREAM_IOS)?;
    memory
        .read_u64(field(ios, BASIC_IOS_LAST_FIELD)?)
        .map_err(ExitReason::MemoryFault)?;
    let mut state = memory
        .read_u32(field(ios, IOS_STATE_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let flags = memory
        .read_u32(field(ios, IOS_FLAGS_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let width = memory
        .read_u64(field(ios, IOS_WIDTH_OFFSET)?)
        .map_err(ExitReason::MemoryFault)? as i64;
    let rdbuf = memory
        .read_u64(field(ios, IOS_RDBUF_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let fill = memory
        .read_u8(field(ios, IOS_FILL_OFFSET)?)
        .map_err(ExitReason::MemoryFault)?;
    let fill = if fill == 0 { b' ' } else { fill };

    if state != GOODBIT || rdbuf == 0 {
        state |= FAILBIT;
        memory
            .write_u32(field(ios, IOS_STATE_OFFSET)?, state)
            .map_err(ExitReason::MemoryFault)?;
        return Ok(ostream);
    }
    let body = if (flags & UPPERCASE) != 0 {
        format!("{ptr:016X}")
    } else {
        format!("{ptr:016x}")
    };
    emit_padded(
        memory, ostream, ios, rdbuf, flags, width, fill, state, "", &body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_ostream(cap: usize, flags: u32, width: u64, fill: u8) -> (GuestMemory, u64, u64) {
        let mut memory = GuestMemory::new();
        let base = 0x10_0000u64;
        memory
            .map_region(base, 0x4000, crate::memory::MemoryPermissions::READ_WRITE)
            .expect("map");
        let ostream = base;
        let ios = ostream + OSTREAM_IOS;
        let rdbuf = base + 0x1000;
        let pnext_ptr = base + 0x1200;
        let pcount_ptr = base + 0x1208;
        let buf = base + 0x2000;

        memory.write_u64(pnext_ptr, buf).expect("write pnext");
        memory
            .write_u32(pcount_ptr, cap as u32)
            .expect("write pcount");
        memory
            .write_u64(rdbuf + STREAMBUF_PNEXT_PTR, pnext_ptr)
            .expect("write rdbuf pnext");
        memory
            .write_u64(rdbuf + STREAMBUF_PCOUNT_PTR, pcount_ptr)
            .expect("write rdbuf pcount");

        memory
            .write_u32(ios + IOS_STATE_OFFSET, GOODBIT)
            .expect("write state");
        memory
            .write_u32(ios + IOS_FLAGS_OFFSET, flags)
            .expect("write flags");
        memory
            .write_u64(ios + IOS_WIDTH_OFFSET, width)
            .expect("write width");
        memory
            .write_u64(ios + IOS_RDBUF_OFFSET, rdbuf)
            .expect("write rdbuf");
        memory
            .write_u8(ios + IOS_FILL_OFFSET, fill)
            .expect("write fill");

        (memory, ostream, buf)
    }

    #[test]
    fn formats_signed_hex_bool_and_resets_width() {
        let (mut mem, ostream, buf) = setup_ostream(64, DEC | INTERNAL, 5, b'0');
        assert_eq!(
            insert_value(&mut mem, ostream, (-42i32) as u32 as u64, InsertKind::I32),
            Ok(ostream)
        );
        assert_eq!(
            mem.read_u64(ostream + OSTREAM_IOS + IOS_WIDTH_OFFSET)
                .unwrap(),
            0
        );

        mem.write_u32(
            ostream + OSTREAM_IOS + IOS_FLAGS_OFFSET,
            HEX | SHOWBASE | UPPERCASE,
        )
        .unwrap();
        assert_eq!(
            insert_value(&mut mem, ostream, 0x2a, InsertKind::U32),
            Ok(ostream)
        );

        mem.write_u32(ostream + OSTREAM_IOS + IOS_FLAGS_OFFSET, BOOLALPHA)
            .unwrap();
        assert_eq!(
            insert_value(&mut mem, ostream, 1, InsertKind::Bool),
            Ok(ostream)
        );

        let mut out = [0u8; 13];
        mem.read_bytes(buf, &mut out).unwrap();
        assert_eq!(&out, b"-00420X2Atrue");
    }

    #[test]
    fn sets_badbit_on_buffer_exhaustion() {
        let (mut mem, ostream, _) = setup_ostream(2, DEC, 0, b' ');
        assert_eq!(
            insert_value(&mut mem, ostream, 12345, InsertKind::I32),
            Ok(ostream)
        );
        assert_eq!(
            mem.read_u32(ostream + OSTREAM_IOS + IOS_STATE_OFFSET)
                .unwrap(),
            BADBIT
        );
    }
}
