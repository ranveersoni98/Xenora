// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded public Win32 and C-locale UCRT functions for authored guest fixtures.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use std::sync::Arc;

type Result<T> = std::result::Result<T, ExitReason>;
const LIMIT: u64 = 65_536;
const STR: &str = "api-ms-win-crt-string-l1-1-0.dll";
const CONV: &str = "api-ms-win-crt-convert-l1-1-0.dll";
const HEAP: &str = "api-ms-win-crt-heap-l1-1-0.dll";
const UNSUPPORTED: ExitReason = ExitReason::IllegalInstruction(0xfe);

fn at(base: u64, offset: u64) -> Result<u64> {
    base.checked_add(offset)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}
fn wide(m: &GuestMemory, p: u64, index: u64) -> Result<u16> {
    if index >= LIMIT {
        return Err(UNSUPPORTED);
    }
    m.read_u16(at(p, index * 2)?)
        .map_err(ExitReason::MemoryFault)
}
fn narrow(m: &GuestMemory, p: u64, index: u64) -> Result<u8> {
    if index >= LIMIT {
        return Err(UNSUPPORTED);
    }
    m.read_u8(at(p, index)?).map_err(ExitReason::MemoryFault)
}
fn read_wide(m: &GuestMemory, p: u64) -> Result<Vec<u16>> {
    let mut result = Vec::new();
    for i in 0..LIMIT {
        let u = wide(m, p, i)?;
        if u == 0 {
            return Ok(result);
        }
        result.push(u);
    }
    Err(UNSUPPORTED)
}
fn put_wide(m: &mut GuestMemory, p: u64, s: &[u16]) -> Result<()> {
    let mut bytes = Vec::with_capacity(2 * (s.len() + 1));
    for v in s.iter().copied().chain([0]) {
        bytes.extend(v.to_le_bytes());
    }
    m.write_bytes(p, &bytes).map_err(ExitReason::MemoryFault)
}
fn err(m: &mut GuestMemory, teb: u64, code: u32) -> Result<u64> {
    super::crt::set_errno(m, teb, code)?;
    Ok(u64::from(code))
}
fn clear_if_possible(m: &mut GuestMemory, p: u64, cap: u64) -> Result<()> {
    if p != 0 && cap != 0 {
        m.write_u16(p, 0).map_err(ExitReason::MemoryFault)?;
    }
    Ok(())
}
fn fold(u: u16, upper: bool) -> u16 {
    if u <= 127 {
        u16::from(if upper {
            (u as u8).to_ascii_uppercase()
        } else {
            (u as u8).to_ascii_lowercase()
        })
    } else {
        u
    }
}
fn wcase(m: &mut GuestMemory, p: u64, upper: bool) -> Result<u64> {
    let s = read_wide(m, p)?;
    let out: Vec<u16> = s.into_iter().map(|u| fold(u, upper)).collect();
    put_wide(m, p, &out)?;
    Ok(p)
}
fn wicmp(m: &GuestMemory, p: u64, q: u64) -> Result<u64> {
    for i in 0..LIMIT {
        let a = fold(wide(m, p, i)?, false);
        let b = fold(wide(m, q, i)?, false);
        if a != b {
            return Ok(if a < b { u32::MAX as u64 } else { 1 });
        }
        if a == 0 {
            return Ok(0);
        }
    }
    Err(UNSUPPORTED)
}
fn wcspn_reject(m: &GuestMemory, p: u64, reject: u64) -> Result<u64> {
    let set: std::collections::BTreeSet<u16> = read_wide(m, reject)?.into_iter().collect();
    for i in 0..LIMIT {
        let a = wide(m, p, i)?;
        if a == 0 || set.contains(&a) {
            return Ok(i);
        }
    }
    Err(UNSUPPORTED)
}
fn tokenize(m: &mut GuestMemory, teb: u64, input: u64, delim: u64, ctx: u64) -> Result<u64> {
    if ctx == 0 || delim == 0 {
        err(m, teb, 22)?;
        return Ok(0);
    }
    let set: std::collections::BTreeSet<u16> = read_wide(m, delim)?.into_iter().collect();
    let p = if input == 0 {
        m.read_u64(ctx).map_err(ExitReason::MemoryFault)?
    } else {
        input
    };
    if p == 0 {
        return Ok(0);
    }
    m.validate_access(ctx, 8, "write")
        .map_err(ExitReason::MemoryFault)?;
    let mut start = None;
    for i in 0..LIMIT {
        let u = wide(m, p, i)?;
        if u == 0 {
            m.write_u64(ctx, at(p, 2 * i)?)
                .map_err(ExitReason::MemoryFault)?;
            return Ok(start.unwrap_or(0));
        }
        if set.contains(&u) {
            if let Some(s) = start {
                let cut = at(p, 2 * i)?;
                m.write_u16(cut, 0).map_err(ExitReason::MemoryFault)?;
                m.write_u64(ctx, at(cut, 2)?)
                    .map_err(ExitReason::MemoryFault)?;
                return Ok(s);
            }
        } else if start.is_none() {
            start = Some(at(p, 2 * i)?);
        }
    }
    Err(UNSUPPORTED)
}
fn secure_copy(m: &mut GuestMemory, teb: u64, dst: u64, cap: u64, src: u64) -> Result<u64> {
    if dst == 0 || cap == 0 {
        return err(m, teb, 22);
    }
    if cap > LIMIT {
        return Err(UNSUPPORTED);
    }
    if src == 0 {
        clear_if_possible(m, dst, cap)?;
        return err(m, teb, 22);
    }
    let mut s = Vec::new();
    for i in 0..cap {
        let u = wide(m, src, i)?;
        if u == 0 {
            put_wide(m, dst, &s)?;
            return Ok(0);
        }
        s.push(u);
    }
    clear_if_possible(m, dst, cap)?;
    err(m, teb, 34)
}
fn decimal(m: &mut GuestMemory, teb: u64, p: u64, is_wide: bool) -> Result<u64> {
    if p == 0 {
        err(m, teb, 22)?;
        return Ok(0);
    }
    let read = |m: &GuestMemory, i| {
        if is_wide {
            wide(m, p, i)
        } else {
            narrow(m, p, i).map(u16::from)
        }
    };
    let mut i = 0;
    while matches!(read(m, i)?, 9..=13 | 32) {
        i += 1;
    }
    let sign = read(m, i)?;
    let neg = sign == 45;
    if matches!(sign, 43 | 45) {
        i += 1;
    }
    let cap = if neg { 2_147_483_648 } else { 2_147_483_647 };
    let mut n = 0u64;
    let mut overflow = false;
    loop {
        let c = read(m, i)?;
        if !(48..=57).contains(&c) {
            break;
        }
        let next = n * 10 + u64::from(c - 48);
        overflow |= next > cap;
        n = next.min(cap);
        i += 1;
    }
    if overflow {
        err(m, teb, 34)?;
    }
    Ok(if neg { (-(n as i64)) as u32 as u64 } else { n })
}
fn digits(mut n: u64, radix: u32, neg: bool) -> Vec<u16> {
    let mut s = Vec::new();
    loop {
        s.push(u16::from(
            b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % u64::from(radix)) as usize],
        ));
        n /= u64::from(radix);
        if n == 0 {
            break;
        }
    }
    if neg {
        s.push(u16::from(b'-'));
    }
    s.reverse();
    s
}
fn number_to_wide(
    m: &mut GuestMemory,
    teb: u64,
    raw: u64,
    dst: u64,
    cap: Option<u64>,
    radix: u32,
    kind: u8,
) -> Result<u64> {
    if dst == 0 || cap == Some(0) || !(2..=36).contains(&radix) {
        if let Some(c) = cap {
            clear_if_possible(m, dst, c)?;
        }
        let code = err(m, teb, 22)?;
        return Ok(if cap.is_some() { code } else { 0 });
    }
    let neg = kind == 2 && radix == 10 && (raw as i32) < 0;
    let n = if neg {
        (raw as i32).unsigned_abs() as u64
    } else if kind != 1 {
        raw as u32 as u64
    } else {
        raw
    };
    let s = digits(n, radix, neg);
    if cap.is_some_and(|c| c <= s.len() as u64) {
        clear_if_possible(m, dst, cap.unwrap())?;
        return err(m, teb, 34);
    }
    put_wide(m, dst, &s)?;
    Ok(if cap.is_some() { 0 } else { dst })
}
fn mbstowcs(
    m: &mut GuestMemory,
    teb: u64,
    out: u64,
    dst: u64,
    cap: u64,
    src: u64,
    count: u64,
) -> Result<u64> {
    if out != 0 {
        m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    }
    if src == 0 || (dst == 0) != (cap == 0) {
        clear_if_possible(m, dst, cap)?;
        return err(m, teb, 22);
    }
    if cap > LIMIT {
        return Err(UNSUPPORTED);
    }
    let query = dst == 0;
    let truncate = count == u64::MAX;
    let limit = if query {
        LIMIT
    } else if truncate {
        cap - 1
    } else {
        count.min(cap)
    };
    let mut text = Vec::new();
    let mut ended = false;
    for i in 0..limit {
        let u = narrow(m, src, i)?;
        if u == 0 {
            ended = true;
            break;
        }
        text.push(u16::from(u)); // C-locale byte mapping, as in crt_wide.rs
    }
    if query && !ended {
        return Err(UNSUPPORTED);
    }
    if !query && !truncate && text.len() as u64 >= cap {
        clear_if_possible(m, dst, cap)?;
        return err(m, teb, 34);
    }
    let shortened = !query && truncate && !ended && narrow(m, src, text.len() as u64)? != 0;
    if !query {
        put_wide(m, dst, &text)?;
    }
    if out != 0 {
        m.write_u64(out, text.len() as u64 + 1)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(if shortened { 80 } else { 0 })
}
fn counted(m: &GuestMemory, p: u64, count: i32) -> Result<Vec<u16>> {
    if count == -1 {
        return read_wide(m, p);
    }
    if count < 0 || count as u64 > LIMIT {
        return Err(UNSUPPORTED);
    }
    (0..count as u64).map(|i| wide(m, p, i)).collect()
}
fn ordinal(m: &GuestMemory, p: u64, n: i32, q: u64, k: i32, ignore: bool) -> Result<u64> {
    let mut a = counted(m, p, n)?;
    let mut b = counted(m, q, k)?;
    if ignore {
        // Full Unicode invariant case tables are not supplied. Reject non-ASCII
        // case-insensitive input instead of silently substituting a different table.
        if a.iter().chain(b.iter()).any(|x| *x > 127) {
            return Err(UNSUPPORTED);
        }
        a.iter_mut()
            .chain(b.iter_mut())
            .for_each(|x| *x = fold(*x, true));
    }
    Ok(match a.cmp(&b) {
        std::cmp::Ordering::Less => 1,
        std::cmp::Ordering::Equal => 2,
        std::cmp::Ordering::Greater => 3,
    })
}

pub(super) fn register(r: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // Exact named aliases preserve the canonical dispatch mechanism, including
    // context services. No symbol substitution and no status promotion.
    for (module, target, symbol) in [
        (
            "api-ms-win-core-winrt-l1-1-0.dll",
            "combase.dll",
            "RoInitialize",
        ),
        (
            "api-ms-win-core-winrt-l1-1-0.dll",
            "combase.dll",
            "RoUninitialize",
        ),
        (
            "api-ms-win-core-util-l1-1-0.dll",
            "kernel32.dll",
            "EncodePointer",
        ),
        (
            "api-ms-win-core-util-l1-1-0.dll",
            "kernel32.dll",
            "DecodePointer",
        ),
        (
            "api-ms-win-core-rtlsupport-l1-1-0.dll",
            "kernel32.dll",
            "RtlUnwindEx",
        ),
        (
            "api-ms-win-core-file-l1-1-0.dll",
            "kernel32.dll",
            "CreateFileA",
        ),
        (
            "api-ms-win-core-file-l1-1-0.dll",
            "kernel32.dll",
            "GetDiskFreeSpaceExA",
        ),
        (
            "api-ms-win-core-file-l1-1-0.dll",
            "kernel32.dll",
            "GetFileSize",
        ),
        (
            "api-ms-win-crt-locale-l1-1-0.dll",
            "msvcrt.dll",
            "___mb_cur_max_func",
        ),
        (
            "api-ms-win-core-heap-l2-1-0.dll",
            "kernel32.dll",
            "GlobalFree",
        ),
    ] {
        if r.binding(module, symbol).is_none() {
            assert!(
                r.binding(target, symbol)
                    .is_some_and(|d| d.status != ServiceStatus::Stub),
                "missing canonical service {target}!{symbol}"
            );
            r.try_alias(module, target, symbol)
                .expect("Win32 exact API-set alias");
        }
    }
    macro_rules! bind {
        ($module:expr,$symbol:expr,$body:expr) => {
            if r.binding($module, $symbol).is_none() {
                r.register_with_status($module, $symbol, ServiceStatus::Partial, $body);
            }
        };
    }
    // Public heap functions intentionally use the existing public process heap,
    // not the separate private _o_ allocation or errno domains.
    bind!(HEAP, "_malloc_base", |a, c, m| super::crt::crt_malloc(
        m, c.gs_base, a.rcx
    ));
    bind!(HEAP, "_calloc_base", |a, c, m| super::crt::crt_calloc(
        m, c.gs_base, a.rcx, a.rdx
    ));
    bind!(HEAP, "_free_base", |a, _, m| super::crt::crt_free(m, a.rcx));
    bind!(STR, "__strncnt", |a, _, m| super::crt::crt_strnlen(
        m, a.rcx, a.rdx
    ));
    bind!(STR, "_wcslwr", |a, _, m| wcase(m, a.rcx, false));
    bind!(STR, "_wcsupr", |a, _, m| wcase(m, a.rcx, true));
    bind!(STR, "_wcsicmp", |a, _, m| wicmp(m, a.rcx, a.rdx));
    bind!(STR, "wcscspn", |a, _, m| wcspn_reject(m, a.rcx, a.rdx));
    bind!(STR, "wcstok_s", |a, c, m| tokenize(
        m, c.gs_base, a.rcx, a.rdx, a.r8
    ));
    bind!(STR, "wcscpy_s", |a, c, m| secure_copy(
        m, c.gs_base, a.rcx, a.rdx, a.r8
    ));
    bind!(CONV, "_wtoi", |a, c, m| decimal(m, c.gs_base, a.rcx, true));
    bind!(CONV, "_wtol", |a, c, m| decimal(m, c.gs_base, a.rcx, true));
    bind!(CONV, "atol", |a, c, m| decimal(m, c.gs_base, a.rcx, false));
    bind!(CONV, "_ultow_s", |a, c, m| number_to_wide(
        m,
        c.gs_base,
        a.rcx,
        a.rdx,
        Some(a.r8),
        a.r9 as u32,
        0
    ));
    bind!(CONV, "_ui64tow_s", |a, c, m| number_to_wide(
        m,
        c.gs_base,
        a.rcx,
        a.rdx,
        Some(a.r8),
        a.r9 as u32,
        1
    ));
    bind!(CONV, "_itow_s", |a, c, m| number_to_wide(
        m,
        c.gs_base,
        a.rcx,
        a.rdx,
        Some(a.r8),
        a.r9 as u32,
        2
    ));
    bind!(CONV, "_ui64tow", |a, c, m| number_to_wide(
        m,
        c.gs_base,
        a.rcx,
        a.rdx,
        None,
        a.r8 as u32,
        1
    ));
    bind!(CONV, "mbstowcs_s", |a, c, m| {
        let count = a.get(4, m).map_err(ExitReason::MemoryFault)?;
        mbstowcs(m, c.gs_base, a.rcx, a.rdx, a.r8, a.r9, count)
    });
    bind!(
        "api-ms-win-core-file-l1-1-0.dll",
        "CompareFileTime",
        |a, _, m| {
            let l = m.read_u64(a.rcx).map_err(ExitReason::MemoryFault)?;
            let r = m.read_u64(a.rdx).map_err(ExitReason::MemoryFault)?;
            Ok(match l.cmp(&r) {
                std::cmp::Ordering::Less => u32::MAX as u64,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            })
        }
    );
    let st = Arc::clone(state);
    bind!(
        "api-ms-win-core-string-l1-1-0.dll",
        "CompareStringOrdinal",
        move |a, c, m| {
            let ignore = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
            if a.rcx == 0
                || a.r8 == 0
                || (a.rdx as u32 as i32) < -1
                || (a.r9 as u32 as i32) < -1
                || ignore > 1
            {
                return st.fail(c.gs_base, 87, 0);
            }
            ordinal(
                m,
                a.rcx,
                a.rdx as u32 as i32,
                a.r8,
                a.r9 as u32 as i32,
                ignore != 0,
            )
        }
    );
    // Batch 195A: public RPC UUID conversion, not RPC transport.
    bind!("rpcrt4.dll", "UuidFromStringW", |a, _, m| {
        let bytes = if a.rcx == 0 {
            [0u8; 16]
        } else {
            let mut s = [0u16; 36];
            for (i, unit) in s.iter_mut().enumerate() {
                *unit = wide(m, a.rcx, i as u64)?;
                if *unit == 0 {
                    return Ok(1705);
                }
            }
            if wide(m, a.rcx, 36)? != 0 {
                return Ok(1705);
            }
            match batch195_uuid_bytes(&s) {
                Some(bytes) => bytes,
                None => return Ok(1705),
            }
        };
        m.validate_access(a.rdx, 16, "write")
            .map_err(ExitReason::MemoryFault)?;
        m.write_bytes(a.rdx, &bytes)
            .map_err(ExitReason::MemoryFault)?;
        Ok(0)
    });
    bind!("ntdll.dll", "RtlInitUnicodeString", |a, _, m| {
        let len = if a.rdx == 0 {
            0
        } else {
            read_wide(m, a.rdx)?.len() * 2
        };
        if len > 65532 {
            return Err(UNSUPPORTED);
        }
        let mut out = [0u8; 16];
        out[..2].copy_from_slice(&(len as u16).to_le_bytes());
        out[2..4].copy_from_slice(&(if a.rdx == 0 { 0 } else { len as u16 + 2 }).to_le_bytes());
        out[8..].copy_from_slice(&a.rdx.to_le_bytes());
        m.write_bytes(a.rcx, &out)
            .map_err(ExitReason::MemoryFault)?;
        Ok(0)
    });
}

// UUID text uses hexadecimal fields; Windows stores the first three fields LE.
fn batch195_uuid_bytes(s: &[u16; 36]) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    let mut n = 0;
    for (i, &c) in s.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != 45 {
                return None;
            }
            continue;
        }
        let digit = match c {
            48..=57 => (c - 48) as u8,
            65..=70 => (c - 65 + 10) as u8,
            97..=102 => (c - 97 + 10) as u8,
            _ => return None,
        };
        if n % 2 == 0 {
            out[n / 2] = digit << 4;
        } else {
            out[n / 2] |= digit;
        }
        n += 1;
    }
    out[..4].reverse();
    out[4..6].reverse();
    out[6..8].reverse();
    Some(out)
}
