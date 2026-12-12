// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded Win32 compatibility: guest paths, clock and binary64 classification.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use std::sync::Arc;

type Outcome<T> = Result<T, ExitReason>;
const ENV: &str = "api-ms-win-core-processenvironment-l1-1-0.dll";
const MATH: &str = "api-ms-win-crt-math-l1-1-0.dll";
const FILE: &str = "api-ms-win-core-file-l1-1-0.dll";
const PATH: &str = "api-ms-win-core-shlwapi-legacy-l1-1-0.dll";
const TIME: &str = "api-ms-win-core-realtime-l1-1-1.dll";
const UNSUPPORTED: ExitReason = ExitReason::IllegalInstruction(0xfe);

fn wide(m: &GuestMemory, p: u64) -> Outcome<Vec<u16>> {
    let mut v = Vec::new();
    for i in 0..32768u64 {
        let addr = p
            .checked_add(i * 2)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let c = m.read_u16(addr).map_err(ExitReason::MemoryFault)?;
        if c == 0 {
            return Ok(v);
        }
        v.push(c);
    }
    Err(UNSUPPORTED)
}
fn getcwd(s: &ServicesState, m: &mut GuestMemory, teb: u64, cap: u32, p: u64) -> Outcome<u64> {
    let cwd = s.crt_streams().working_directory();
    let path = format!("c:\\{cwd}");
    let bytes: Vec<u8> = path
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let required = (bytes.len() / 2) as u64;
    if u64::from(cap) < required {
        return Ok(required);
    }
    if p == 0 || m.validate_access(p, bytes.len(), "write").is_err() {
        return s.fail(teb, 998, 0);
    }
    m.write_bytes(p, &bytes).map_err(ExitReason::MemoryFault)?;
    Ok(required - 1)
}
fn setcwd(s: &ServicesState, m: &GuestMemory, teb: u64, p: u64) -> Outcome<u64> {
    if p == 0 {
        return s.fail(teb, 87, 0);
    }
    let input = match String::from_utf16(&wide(m, p)?) {
        Ok(v) => v.replace('/', "\\"),
        Err(_) => return s.fail(teb, 123, 0),
    };
    setcwd_path(s, teb, input)
}

pub(super) fn setcwd_path(s: &ServicesState, teb: u64, input: String) -> Outcome<u64> {
    if input.is_empty() {
        return s.fail(teb, 3, 0);
    }
    // One synthetic C: volume only. Do not redirect remote paths to local files.
    if input.starts_with("\\\\") {
        return s.fail(teb, 53, 0);
    }
    if input.as_bytes().get(1) == Some(&b':') && !input.starts_with(['c', 'C']) {
        return s.fail(teb, 15, 0);
    }
    let body = if input.as_bytes().get(1) == Some(&b':') {
        &input[2..]
    } else {
        &input
    };
    if body
        .chars()
        .any(|c| c.is_control() || ":*?\"<>|".contains(c))
    {
        return s.fail(teb, 123, 0);
    }
    // Match the existing CRT's case-folded working directory model.
    let mut streams = s.crt_streams();
    let path = super::crt::resolve_directory(&streams.working_directory(), &input);
    let exists = path.is_empty()
        || s.objects
            .lock()
            .expect("guest object state")
            .directories
            .contains(&path);
    if !exists {
        return s.fail(teb, 3, 0);
    }
    streams.set_working_directory(path);
    Ok(1)
}
fn dclass(bits: u64) -> u64 {
    let exponent = (bits >> 52) & 0x7ff;
    let fraction = bits & 0x000f_ffff_ffff_ffff;
    let v: i16 = match (exponent, fraction) {
        (0, 0) => 0,
        (0, _) => -2,
        (0x7ff, 0) => 1,
        (0x7ff, _) => 2,
        _ => -1,
    };
    u64::from(v as u16)
}
fn path_is_unc(m: &GuestMemory, p: u64) -> Outcome<u64> {
    if p == 0 {
        return Ok(0);
    }
    let s = wide(m, p)?;
    let slash = b'\\' as u16;
    if !s.starts_with(&[slash, slash]) {
        return Ok(0);
    }
    // Extended namespaces are deliberately outside this bounded legacy form.
    if s.get(2)
        .is_some_and(|&v| v == b'?' as u16 || v == b'.' as u16)
    {
        return Err(UNSUPPORTED);
    }
    Ok(1)
}
pub(super) fn register(r: &mut ImportRegistry, state: &Arc<ServicesState>) {
    macro_rules! bind {
        ($module:expr,$symbol:expr,$body:expr) => {
            if r.binding($module, $symbol).is_none() {
                r.register_with_status($module, $symbol, ServiceStatus::Partial, $body);
            }
        };
    }
    // Win64 scalar floating arguments arrive in XMM0, not RCX.
    // Microsoft x64 long double uses the same binary64 format as double.
    bind!(MATH, "_dclass", |_, c, _| Ok(dclass(c.xmm[0] as u64)));
    bind!(MATH, "_ldclass", |_, c, _| Ok(dclass(c.xmm[0] as u64)));
    bind!(MATH, "_dsign", |_, c, _| Ok(
        ((c.xmm[0] as u64) >> 48) & 0x8000
    ));
    bind!(PATH, "PathIsUNCW", |a, _, m| path_is_unc(m, a.rcx));
    let s = Arc::clone(state);
    bind!(ENV, "GetCurrentDirectoryW", move |a, c, m| getcwd(
        &s,
        m,
        c.gs_base,
        a.rcx as u32,
        a.rdx
    ));
    let s = Arc::clone(state);
    bind!(ENV, "SetCurrentDirectoryW", move |a, c, m| setcwd(
        &s, m, c.gs_base, a.rcx
    ));
    let s = Arc::clone(state);
    bind!(TIME, "QueryInterruptTimePrecise", move |a, _, m| {
        // Synthetic uptime in 100 ns units; no host wall-clock epoch.
        let ticks = s.clock.performance_count().saturating_sub(s.clock_origin);
        m.write_u64(a.rcx, ticks).map_err(ExitReason::MemoryFault)?;
        Ok(0)
    });
    let s = Arc::clone(state);
    bind!(FILE, "DeleteFileA", move |a, c, m| {
        super::files::delete_file_a_batch196(&s, m, c.gs_base, a.rcx)
    });
}
