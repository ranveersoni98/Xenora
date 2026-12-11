// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded guest-local Win32 services; no host credentials, RPC traffic or trust grants.
use super::{CURRENT_PROCESS, CURRENT_THREAD, GuestObject, ServicesState};
use crate::{
    cpu::ExitReason,
    imports::{ImportRegistry, ServiceStatus},
    memory::{GuestMemory, MemoryError, PROCESS_HEAP},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};
type R<T> = Result<T, ExitReason>;
const RPC: &str = "rpcrt4.dll";
const LOC: &str = "api-ms-win-crt-locale-l1-1-0.dll";
const WER: &str = "api-ms-win-core-windowserrorreporting-l1-1-0.dll";
const GDI: &str = "gdiplus.dll";
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn at(p: u64, n: u64) -> R<u64> {
    p.checked_add(n).ok_or_else(|| fault(MemoryError::Overflow))
}
fn wide(m: &GuestMemory, p: u64) -> R<Option<String>> {
    if p == 0 {
        return Ok(Some(String::new()));
    }
    let mut v = Vec::new();
    for i in 0..4096 {
        let x = m.read_u16(at(p, i * 2)?).map_err(fault)?;
        if x == 0 {
            return Ok(String::from_utf16(&v).ok());
        }
        v.push(x);
    }
    Ok(None)
}
fn wz(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}
fn valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
fn clean(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_graphic() && !matches!(b, b'[' | b']' | b',' | b'@' | b'\\'))
}
fn protocol(s: &str) -> bool {
    matches!(
        s,
        "ncalrpc" | "ncacn_ip_tcp" | "ncacn_np" | "ncadg_ip_udp" | "ncacn_http"
    )
}
// Only unescaped, canonical string bindings; no endpoint resolution or traffic.
fn parse_binding(s: &str) -> bool {
    let (prefix, rest) = match s.split_once(':') {
        Some(v) => v,
        None => return false,
    };
    let proto = if let Some((uuid, proto)) = prefix.split_once('@') {
        if !valid_uuid(uuid) {
            return false;
        }
        proto
    } else {
        prefix
    };
    if !protocol(proto) {
        return false;
    }
    if let Some((addr, tail)) = rest.split_once('[') {
        let Some(body) = tail.strip_suffix(']') else {
            return false;
        };
        let (ep, opt) = body.split_once(',').unwrap_or((body, ""));
        clean(addr) && clean(ep) && clean(opt)
    } else {
        clean(rest)
    }
}
#[derive(Default)]
struct Local {
    rpc_strings: BTreeMap<u64, usize>,
    rpc_bindings: BTreeMap<u64, String>,
    rpc_explicit_no_auth205: BTreeSet<u64>,
    next: u64,
    wer: BTreeMap<u64, u32>,
    gdi: BTreeMap<u64, usize>,
    gdi_tokens: BTreeSet<u64>,
    images199: BTreeMap<u64, Image199>,
}
fn new_id(t: &mut Local) -> Option<u64> {
    t.next = t.next.checked_add(1)?;
    if t.next > u32::MAX as u64 {
        return None;
    }
    Some(0x7fc8_0000_0000 + t.next)
}
fn rpc_compose(t: &mut Local, m: &mut GuestMemory, a: &crate::imports::Win64Args) -> R<u64> {
    let opts = a.get(4, m).map_err(fault)?;
    let out = a.get(5, m).map_err(fault)?;
    if out == 0 {
        return Ok(87);
    }
    m.check_write(out, 8).map_err(fault)?;
    let (Some(uuid), Some(proto), Some(addr), Some(ep), Some(opt)) = (
        wide(m, a.rcx)?,
        wide(m, a.rdx)?,
        wide(m, a.r8)?,
        wide(m, a.r9)?,
        wide(m, opts)?,
    ) else {
        return Ok(1700);
    };
    if !protocol(&proto) {
        return Ok(1704);
    }
    if !uuid.is_empty() && !valid_uuid(&uuid) {
        return Ok(1705);
    }
    if !clean(&addr) || !clean(&ep) || !clean(&opt) {
        return Ok(1700);
    }
    let mut s = if uuid.is_empty() {
        format!("{proto}:{addr}")
    } else {
        format!("{uuid}@{proto}:{addr}")
    };
    if !ep.is_empty() || !opt.is_empty() {
        s.push('[');
        s.push_str(&ep);
        if !opt.is_empty() {
            s.push(',');
            s.push_str(&opt);
        }
        s.push(']');
    }
    if t.rpc_strings.len() >= 256 {
        return Ok(14);
    }
    let b = wz(&s);
    let p = match m.map_heap_allocation(PROCESS_HEAP, b.len()) {
        Ok(v) => v,
        Err(_) => return Ok(14),
    };
    if let Err(e) = m.write_bytes(p, &b).and_then(|_| m.write_u64(out, p)) {
        m.release_heap_allocation(PROCESS_HEAP, p);
        return Err(fault(e));
    }
    t.rpc_strings.insert(p, b.len());
    Ok(0)
}
fn rpc_free(t: &mut Local, m: &mut GuestMemory, out: u64, string: bool) -> R<u64> {
    if out == 0 {
        return Ok(87);
    }
    let p = m.read_u64(out).map_err(fault)?;
    m.check_write(out, 8).map_err(fault)?;
    if string {
        let Some(&n) = t.rpc_strings.get(&p) else {
            return Ok(1700);
        };
        if m.heap_allocation_size(PROCESS_HEAP, p) != Some(n)
            || !m.release_heap_allocation(PROCESS_HEAP, p)
        {
            return Ok(1700);
        }
        t.rpc_strings.remove(&p);
    } else {
        if t.rpc_bindings.remove(&p).is_none() {
            return Ok(1702);
        }
        t.rpc_explicit_no_auth205.remove(&p);
    }
    m.write_u64(out, 0).map_err(fault)?;
    Ok(0)
}
fn compare_handles(st: &ServicesState, teb: u64, a: u64, b: u64) -> bool {
    let tid = st
        .threads
        .lock()
        .expect("guest thread table")
        .id_of(teb)
        .unwrap_or(st.thread_id);
    let o = st.objects.lock().expect("guest object state");
    let x = o.handles.get(&a);
    let y = o.handles.get(&b);
    if a == b {
        return x.is_some() || matches!(a, CURRENT_PROCESS | CURRENT_THREAD);
    }
    if a == CURRENT_PROCESS {
        return matches!(y, Some(GuestObject::Process));
    }
    if b == CURRENT_PROCESS {
        return matches!(x, Some(GuestObject::Process));
    }
    if a == CURRENT_THREAD {
        return matches!(y,Some(GuestObject::Thread(id)) if *id==tid);
    }
    if b == CURRENT_THREAD {
        return matches!(x,Some(GuestObject::Thread(id)) if *id==tid);
    }
    match (x, y) {
        (Some(GuestObject::Process), Some(GuestObject::Process)) => true,
        (Some(GuestObject::Thread(a)), Some(GuestObject::Thread(b))) => a == b,
        (
            Some(GuestObject::Waitable { state: a, .. }),
            Some(GuestObject::Waitable { state: b, .. }),
        ) => Arc::ptr_eq(a, b),
        (
            Some(GuestObject::FileMapping { backing: a, .. }),
            Some(GuestObject::FileMapping { backing: b, .. }),
        ) => Arc::ptr_eq(a, b),
        (Some(GuestObject::CompletionPort(a)), Some(GuestObject::CompletionPort(b))) => {
            Arc::ptr_eq(a, b)
        }
        (Some(GuestObject::ConsoleBuffer(a)), Some(GuestObject::ConsoleBuffer(b))) => {
            Arc::ptr_eq(a, b)
        }
        (Some(GuestObject::ChildProcess(a)), Some(GuestObject::ChildProcess(b))) => {
            Arc::ptr_eq(a, b)
        }
        (
            Some(GuestObject::Pipe { state: a, write: x }),
            Some(GuestObject::Pipe { state: b, write: y }),
        ) => x == y && Arc::ptr_eq(a, b),
        _ => false,
    }
}
pub(super) fn register(r: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let local = Arc::new(Mutex::new(Local::default()));
    register_images199(r, state, &local);
    macro_rules! bind {
        ($m:expr,$n:expr,$f:expr) => {
            if r.binding($m, $n).is_none() {
                r.register_with_status($m, $n, ServiceStatus::Partial, $f);
            }
        };
    }
    let t = Arc::clone(&local);
    bind!(RPC, "RpcStringBindingComposeW", move |a, _, m| rpc_compose(
        &mut t.lock().expect("RPC"),
        m,
        a
    ));
    let t = Arc::clone(&local);
    bind!(RPC, "RpcBindingFromStringBindingW", move |a, _, m| {
        if a.rcx == 0 || a.rdx == 0 {
            return Ok(87);
        }
        let Some(s) = wide(m, a.rcx)? else {
            return Ok(1700);
        };
        if !parse_binding(&s) {
            return Ok(1700);
        }
        m.check_write(a.rdx, 8).map_err(fault)?;
        let mut t = t.lock().expect("RPC");
        if t.rpc_bindings.len() >= 256 {
            return Ok(14);
        }
        let Some(id) = new_id(&mut t) else {
            return Ok(14);
        };
        m.write_u64(a.rdx, id).map_err(fault)?;
        t.rpc_bindings.insert(id, s);
        Ok(0)
    });
    let t = Arc::clone(&local);
    bind!(RPC, "RpcStringFreeW", move |a, _, m| rpc_free(
        &mut t.lock().expect("RPC"),
        m,
        a.rcx,
        true
    ));
    let t = Arc::clone(&local);
    bind!(RPC, "RpcBindingFree", move |a, _, m| rpc_free(
        &mut t.lock().expect("RPC"),
        m,
        a.rcx,
        false
    ));

    // Phoenix 205: accept explicitly unauthenticated metadata for the
    // existing string-binding model only. No RPC transport is installed.
    let t = Arc::clone(&local);
    bind!(RPC, "RpcBindingSetAuthInfoExW", move |a, _, m| {
        let identity = a.get(4, m).map_err(fault)?;
        let authz = a.get(5, m).map_err(fault)? as u32;
        let qos = a.get(6, m).map_err(fault)?;
        let mut t = t.lock().expect("RPC");
        let Some(binding) = t.rpc_bindings.get(&a.rcx) else {
            return Ok(1702);
        };
        // RPC_C_AUTHN_NONE is not an implementation of an SSP. ncalrpc
        // requires WINNT for an explicit authentication configuration.
        let proto = binding
            .split_once(':')
            .map(|(p, _)| p.rsplit('@').next().unwrap_or(p));
        if a.r9 as u32 != 0 || proto == Some("ncalrpc") {
            return Ok(1747);
        }
        if a.r8 as u32 != 1 {
            return Ok(1748);
        }
        if identity != 0 {
            return Ok(1749);
        }
        if a.rdx != 0 || authz != 0 || qos != 0 {
            return Ok(1764);
        }
        t.rpc_explicit_no_auth205.insert(a.rcx);
        Ok(0)
    });
    // Server attributes are meaningful only inside a genuine server call.
    // This guest has no RPC server-call provider, so a null current-call
    // handle has no active call and an explicit handle is not a server handle.
    bind!(RPC, "RpcServerInqCallAttributesW", |a, _, m| {
        if a.rdx == 0 || !m.can_read(a.rdx, 8) {
            return Ok(87);
        }
        let version = m.read_u32(a.rdx).map_err(fault)?;
        if !matches!(version, 1 | 2 | 3) {
            return Ok(87);
        }
        Ok(if a.rcx == 0 { 1725 } else { 1702 })
    });

    // The public CRT remains in its documented C locale, which has code page 0.
    bind!(LOC, "___lc_collate_cp_func", |_, _, _| Ok(0));
    bind!(LOC, "___lc_codepage_func", |_, _, _| Ok(0));
    let st = Arc::clone(state);
    bind!(
        "api-ms-win-core-handle-l1-1-0.dll",
        "CompareObjectHandles",
        move |a, c, _| Ok(u64::from(compare_handles(&st, c.gs_base, a.rcx, a.rdx)))
    );
    let st = Arc::clone(state);
    bind!(
        "api-ms-win-core-synch-l1-1-0.dll",
        "OpenMutexW",
        move |a, c, m| super::events::open_mutex_batch198(&st, m, c.gs_base, a.rcx, a.rdx, a.r8)
    );
    let st = Arc::clone(state);
    bind!(
        "api-ms-win-core-processthreads-l1-1-0.dll",
        "OpenThreadToken",
        move |a, c, m| {
            if a.rcx == CURRENT_THREAD {
                return super::win32_compat_batch208::open_current(&st, a, c.gs_base, m);
            }
            if a.r9 == 0 || !m.can_write(a.r9, 8) {
                return st.fail(c.gs_base, 998, 0);
            }
            let valid = a.rcx == CURRENT_THREAD
                || matches!(
                    st.objects
                        .lock()
                        .expect("guest object state")
                        .handles
                        .get(&a.rcx),
                    Some(GuestObject::Thread(_))
                );
            if !valid {
                return st.fail(c.gs_base, 6, 0);
            } // This model has no impersonation tokens; never mint one here.
            st.fail(c.gs_base, 1008, 0)
        }
    );
    let st = Arc::clone(state);
    bind!(
        "api-ms-win-core-psapi-l1-1-0.dll",
        "K32EnumProcesses",
        move |a, c, m| {
            if a.r8 == 0 || !m.can_write(a.r8, 4) || a.rdx as u32 % 4 != 0 {
                return st.fail(c.gs_base, 87, 0);
            }
            let mut ids = BTreeSet::from([st.process_id]);
            let o = st.objects.lock().expect("guest object state");
            ids.extend(
                o.child_processes
                    .iter()
                    .filter_map(|(&id, w)| w.upgrade().map(|_| id)),
            );
            drop(o);
            let n = (a.rdx as u32 / 4) as usize;
            let b: Vec<u8> = ids.into_iter().take(n).flat_map(u32::to_le_bytes).collect();
            if !b.is_empty() {
                if a.rcx == 0 || !m.can_write(a.rcx, b.len()) {
                    return st.fail(c.gs_base, 998, 0);
                }
                m.write_bytes(a.rcx, &b).map_err(fault)?;
            }
            m.write_u32(a.r8, b.len() as u32).map_err(fault)?;
            Ok(1)
        }
    );
    // Guest-local crash-report registrations; no host crash reporting or data upload.
    let t = Arc::clone(&local);
    bind!(WER, "WerRegisterMemoryBlock", move |a, _, m| {
        let n = a.rdx as u32;
        if a.rcx == 0 || n == 0 || n > 65536 || !m.can_read(a.rcx, n as usize) {
            return Ok(0x80070057);
        }
        let mut t = t.lock().expect("WER");
        if t.wer.len() >= 128 && !t.wer.contains_key(&a.rcx) {
            return Ok(0x80070008);
        }
        t.wer.insert(a.rcx, n);
        Ok(0)
    });
    let t = Arc::clone(&local);
    bind!(WER, "WerUnregisterMemoryBlock", move |a, _, _| {
        let mut t = t.lock().expect("WER");
        Ok(if t.wer.remove(&a.rcx).is_some() {
            0
        } else {
            0x80070057
        })
    });
    // No IE configuration exists in the isolated guest. Report an unavailable
    // user configuration (not a claim of automatic discovery or proxy success).
    let st = Arc::clone(state);
    bind!(
        "winhttp.dll",
        "WinHttpGetIEProxyConfigForCurrentUser",
        move |a, c, m| {
            if a.rcx == 0 || !m.can_write(a.rcx, 32) {
                return st.fail(c.gs_base, 87, 0);
            }
            st.fail(c.gs_base, 2, 0)
        }
    );
    // Bounded UrlEscapeW: URL_ESCAPE_SPACES_ONLY only. Preserve
    // existing escapes and delimiters; only implement the ASCII space-only mode.
    bind!("api-ms-win-core-url-l1-1-0.dll", "UrlEscapeW", |a, _, m| {
        if a.rcx == 0 || a.r8 == 0 || a.r9 as u32 != 0x0400_0000 {
            return Ok(0x80070057);
        }
        let Some(s) = wide(m, a.rcx)? else {
            return Ok(0x80070057);
        };
        let b = wz(&s.replace(' ', "%20"));
        let need = (b.len() / 2) as u32;
        let cap = m.read_u32(a.r8).map_err(fault)?;
        if cap < need || a.rdx == 0 {
            m.write_u32(a.r8, need).map_err(fault)?;
            return Ok(0x80004003);
        }
        m.check_write(a.rdx, b.len()).map_err(fault)?;
        m.check_write(a.r8, 4).map_err(fault)?;
        m.write_bytes(a.rdx, &b).map_err(fault)?;
        m.write_u32(a.r8, need - 1).map_err(fault)?;
        Ok(0)
    });
    // GDI+ allocator and startup ownership only, not an image decoder.
    let t = Arc::clone(&local);
    bind!(GDI, "GdipAlloc", move |a, _, m| {
        if a.rcx > 16 * 1024 * 1024 {
            return Ok(0);
        }
        let mut t = t.lock().expect("GDI+");
        if t.gdi.len() >= 256 {
            return Ok(0);
        }
        let n = a.rcx.max(1) as usize;
        let p = match m.map_heap_allocation(PROCESS_HEAP, n) {
            Ok(v) => v,
            Err(_) => return Ok(0),
        };
        t.gdi.insert(p, n);
        Ok(p)
    });
    let t = Arc::clone(&local);
    bind!(GDI, "GdipFree", move |a, _, m| {
        if a.rcx == 0 {
            return Ok(0);
        }
        let mut t = t.lock().expect("GDI+");
        let Some(&n) = t.gdi.get(&a.rcx) else {
            return Err(ExitReason::IllegalInstruction(0xfe));
        };
        if m.heap_allocation_size(PROCESS_HEAP, a.rcx) != Some(n)
            || !m.release_heap_allocation(PROCESS_HEAP, a.rcx)
        {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        t.gdi.remove(&a.rcx);
        Ok(0)
    });
    let t = Arc::clone(&local);
    bind!(GDI, "GdiplusStartup", move |a, _, m| {
        if a.rcx == 0 || a.rdx == 0 {
            return Ok(2);
        }
        if m.read_u32(a.rdx).map_err(fault)? != 1 {
            return Ok(17);
        }
        if m.read_u64(at(a.rdx, 8)?).map_err(fault)? != 0
            || m.read_u32(at(a.rdx, 16)?).map_err(fault)? != 0
        {
            return Ok(6);
        }
        m.read_u32(at(a.rdx, 20)?).map_err(fault)?;
        m.check_write(a.rcx, 8).map_err(fault)?;
        let mut t = t.lock().expect("GDI+");
        if t.gdi_tokens.len() >= 64 {
            return Ok(3);
        }
        let Some(id) = new_id(&mut t) else {
            return Ok(3);
        };
        m.write_u64(a.rcx, id).map_err(fault)?;
        t.gdi_tokens.insert(id);
        Ok(0)
    });
    let t = Arc::clone(&local);
    bind!(GDI, "GdiplusShutdown", move |a, _, _| {
        if !t.lock().expect("GDI+").gdi_tokens.remove(&a.rcx) {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        Ok(0)
    });
    // Same bounded DLL exception filter policy as the existing private CRT:
    // no matching C++ exception signal is modeled; propagate to outer handlers.
    bind!(
        "api-ms-win-crt-runtime-l1-1-0.dll",
        "_seh_filter_dll",
        |_, _, _| Ok(0)
    );
}

// PHOENIX 199: bounded uncompressed BMP images from the synthetic guest drive.
#[derive(Clone)]
struct Image199 {
    width: u32,
    height: u32,
    _bytes: Arc<Vec<u8>>,
}
fn bmp199(b: &[u8]) -> Option<(u32, u32)> {
    let u16at = |n: usize| Some(u16::from_le_bytes(b.get(n..n + 2)?.try_into().ok()?));
    let u32at = |n: usize| Some(u32::from_le_bytes(b.get(n..n + 4)?.try_into().ok()?));
    if b.get(..2)? != b"BM"
        || b.len() > 32 * 1024 * 1024
        || u32at(2)? as usize != b.len()
        || u32at(14)? != 40
        || u16at(26)? != 1
        || u32at(30)? != 0
    {
        return None;
    }
    let off = u32at(10)? as usize;
    let w = u32at(18)? as i32;
    let h = u32at(22)? as i32;
    let bits = u16at(28)? as usize;
    if off < 54
        || w <= 0
        || h == 0
        || w > 8192
        || h.unsigned_abs() > 8192
        || !matches!(bits, 24 | 32)
    {
        return None;
    }
    let stride = (w as usize * bits + 31) / 32 * 4;
    let size = stride.checked_mul(h.unsigned_abs() as usize)?;
    if off.checked_add(size)? > b.len() {
        return None;
    }
    Some((w as u32, h.unsigned_abs()))
}
fn register_images199(
    r: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    local: &Arc<Mutex<Local>>,
) {
    macro_rules! bind {
        ($n:expr,$f:expr) => {
            if r.binding(GDI, $n).is_none() {
                r.register_with_status(GDI, $n, ServiceStatus::Partial, $f);
            }
        };
    }
    let t = Arc::clone(local);
    let st = Arc::clone(state);
    bind!("GdipLoadImageFromFile", move |a, _, m| {
        if a.rcx == 0 || a.rdx == 0 || !m.can_write(a.rdx, 8) {
            return Ok(2);
        }
        let Some(path) = wide(m, a.rcx)? else {
            return Ok(2);
        };
        let mut t = t.lock().expect("GDI+");
        if t.gdi_tokens.is_empty() {
            return Ok(18);
        }
        if t.images199.len() >= 128 {
            return Ok(3);
        }
        let Some(bytes) = st.file_contents(&path) else {
            return Ok(10);
        };
        let Some((width, height)) = bmp199(&bytes) else {
            return Ok(13);
        };
        let used: usize = t.images199.values().map(|i| i._bytes.len()).sum();
        if used.saturating_add(bytes.len()) > 64 * 1024 * 1024 {
            return Ok(3);
        }
        let Some(id) = new_id(&mut t) else {
            return Ok(3);
        };
        m.write_u64(a.rdx, id).map_err(fault)?;
        t.images199.insert(
            id,
            Image199 {
                width,
                height,
                _bytes: Arc::new(bytes),
            },
        );
        Ok(0)
    });
    for (name, width) in [("GdipGetImageWidth", true), ("GdipGetImageHeight", false)] {
        let t = Arc::clone(local);
        bind!(name, move |a, _, m| {
            if a.rdx == 0 || !m.can_write(a.rdx, 4) {
                return Ok(2);
            }
            let t = t.lock().expect("GDI+");
            let Some(img) = t.images199.get(&a.rcx) else {
                return Ok(2);
            };
            m.write_u32(a.rdx, if width { img.width } else { img.height })
                .map_err(fault)?;
            Ok(0)
        });
    }
    let t = Arc::clone(local);
    bind!("GdipCloneImage", move |a, _, m| {
        if a.rdx == 0 || !m.can_write(a.rdx, 8) {
            return Ok(2);
        }
        let mut t = t.lock().expect("GDI+");
        let Some(img) = t.images199.get(&a.rcx).cloned() else {
            return Ok(2);
        };
        if t.images199.len() >= 128 {
            return Ok(3);
        }
        let Some(id) = new_id(&mut t) else {
            return Ok(3);
        };
        m.write_u64(a.rdx, id).map_err(fault)?;
        t.images199.insert(id, img);
        Ok(0)
    });
    let t = Arc::clone(local);
    bind!("GdipDisposeImage", move |a, _, _| Ok(
        if t.lock().expect("GDI+").images199.remove(&a.rcx).is_some() {
            0
        } else {
            2
        }
    ));
}
