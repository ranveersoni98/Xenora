// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-local locale objects, power request accounting, profile queries and
//! session-only generic credentials. No host credential store or power control.
use super::{CURRENT_PROCESS, GuestObject, ServicesState};
use crate::{
    cpu::ExitReason,
    imports::{ImportRegistry, ServiceStatus},
    memory::{GuestMemory, MemoryError, PROCESS_HEAP},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
const LOC: &str = "api-ms-win-crt-locale-l1-1-0.dll";
const POWER: &str = "api-ms-win-core-kernel32-legacy-l1-1-1.dll";
const CRED: &str = "api-ms-win-security-credentials-l1-1-0.dll";
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn at(p: u64, n: u64) -> Result<u64, ExitReason> {
    p.checked_add(n).ok_or_else(|| fault(MemoryError::Overflow))
}
fn wide(m: &GuestMemory, p: u64) -> Result<Option<String>, ExitReason> {
    if p == 0 {
        return Ok(None);
    }
    let mut v = Vec::new();
    for i in 0..4096u64 {
        let x = m.read_u16(at(p, 2 * i)?).map_err(fault)?;
        if x == 0 {
            return Ok(String::from_utf16(&v).ok());
        }
        v.push(x);
    }
    Ok(None)
}
fn narrow(m: &GuestMemory, p: u64) -> Result<Option<Vec<u8>>, ExitReason> {
    if p == 0 {
        return Ok(None);
    }
    let mut v = Vec::new();
    for i in 0..4096u64 {
        let x = m.read_u8(at(p, i)?).map_err(fault)?;
        if x == 0 {
            return Ok(Some(v));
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
fn w32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn w64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
#[derive(Clone)]
struct Credential {
    target: String,
    comment: String,
    user: String,
    blob: Vec<u8>,
    stamp: u64,
}
#[derive(Default)]
struct Local {
    locales: BTreeMap<u64, (u64, u64)>,
    creds: BTreeMap<String, Credential>,
    cred_alloc: BTreeMap<u64, usize>,
}
fn parse_decimal(v: &[u16]) -> (f64, usize) {
    let ascii: Vec<u8> = v
        .iter()
        .map(|&x| u8::try_from(x).ok().filter(u8::is_ascii).unwrap_or(0xff))
        .collect();
    let b = &ascii[..];
    let mut i = 0;
    while b.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    let start = i;
    if matches!(b.get(i), Some(b'+') | Some(b'-')) {
        i += 1;
    }
    let digits = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let mut any = i > digits;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let d = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        any |= i > d;
    }
    if !any {
        return (0.0, 0);
    }
    if matches!(b.get(i), Some(b'e') | Some(b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+') | Some(b'-')) {
            j += 1;
        }
        let d = j;
        while b.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
        if j > d {
            i = j;
        }
    }
    (
        std::str::from_utf8(&b[start..i])
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0),
        i,
    )
}
fn append(b: &mut Vec<u8>, base: u64, bytes: &[u8]) -> u64 {
    let p = base + b.len() as u64;
    b.extend_from_slice(bytes);
    while b.len() % 8 != 0 {
        b.push(0);
    }
    p
}
fn guest_path(s: &ServicesState) -> Option<String> {
    let image = s.spawn_image_name();
    let image = if image.is_empty() {
        s.crt_arguments()
            .for_command_line()
            .first()
            .cloned()
            .unwrap_or_default()
    } else {
        image
    };
    let key = super::ObjectState::drive_path(image.as_bytes())?;
    if key.is_empty() {
        None
    } else {
        Some(format!("\\Device\\XenoraVolume\\{key}"))
    }
}
pub(super) fn register(r: &mut ImportRegistry, state: &Arc<ServicesState>) {
    macro_rules! bind {
        ($m:expr,$n:expr,$f:expr) => {
            if r.binding($m, $n).is_none() {
                r.register_with_status($m, $n, ServiceStatus::Partial, $f);
            }
        };
    }
    let local = Arc::new(Mutex::new(Local::default()));
    // The formatter consumes only these independently measured code-page
    // choices; other locale services retain their existing C-only contract.
    let t = Arc::clone(&local);
    let st = Arc::clone(state);
    bind!(LOC, "_create_locale", move |a, c, m| {
        let encoding = match narrow(m, a.rdx)?.as_deref() {
            Some(b"C") => Some(super::crt_format::GuestEncoding::CSingleByte),
            Some(b"English_United States.1252") => {
                Some(super::crt_format::GuestEncoding::Windows1252)
            }
            Some(b".UTF8") => Some(super::crt_format::GuestEncoding::Utf8),
            Some(b"Japanese_Japan.932") => Some(super::crt_format::GuestEncoding::Cp932Measured),
            _ => None,
        };
        if a.rcx as u32 > 5 || encoding.is_none() {
            super::crt::set_errno(m, c.gs_base, 22)?;
            return Ok(0);
        }
        let mut t = t.lock().expect("locale objects");
        if t.locales.len() >= 128 {
            super::crt::set_errno(m, c.gs_base, 12)?;
            return Ok(0);
        }
        // Only this runtime's locale-aware helpers may consume these opaque
        // objects. The unsupported internal UCRT locinfo layout stays opaque.
        let p = super::crt::crt_malloc(m, c.gs_base, 16)?;
        if p == 0 {
            return Ok(0);
        }
        m.write_bytes(p, &[0; 16]).map_err(fault)?;
        t.locales.insert(p, (0, 0));
        st.crt_format_locales
            .lock()
            .expect("format locales")
            .insert(p, encoding.expect("checked locale"));
        Ok(p)
    });
    let t = Arc::clone(&local);
    let st = Arc::clone(state);
    bind!(LOC, "_free_locale", move |a, _, m| {
        if a.rcx == 0 {
            return Ok(0);
        }
        let mut t = t.lock().expect("locale objects");
        if !t.locales.contains_key(&a.rcx)
            || m.heap_allocation_size(PROCESS_HEAP, a.rcx) != Some(16)
        {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        super::crt::crt_free(m, a.rcx)?;
        t.locales.remove(&a.rcx);
        st.crt_format_locales
            .lock()
            .expect("format locales")
            .remove(&a.rcx);
        Ok(0)
    });
    let t = Arc::clone(&local);
    let st = Arc::clone(state);
    bind!(
        "api-ms-win-crt-convert-l1-1-0.dll",
        "_wcstod_l",
        move |a, c, m| {
            if a.rcx == 0
                || (a.r8 != 0
                    && (!t
                        .lock()
                        .expect("locale objects")
                        .locales
                        .contains_key(&a.r8)
                        || st
                            .crt_format_locales
                            .lock()
                            .expect("format locales")
                            .get(&a.r8)
                            != Some(&super::crt_format::GuestEncoding::CSingleByte)))
            {
                super::crt::set_errno(m, c.gs_base, 22)?;
                c.xmm[0] = 0;
                return Ok(0);
            }
            let mut v = Vec::new();
            let mut ended = false;
            for i in 0..32768u64 {
                let x = m.read_u16(at(a.rcx, 2 * i)?).map_err(fault)?;
                if x == 0 {
                    ended = true;
                    break;
                }
                v.push(x);
            }
            if !ended {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            // Bounded decimal syntax only. No claim of hexadecimal/NaN/Inf support.
            let (value, n) = parse_decimal(&v);
            if a.rdx != 0 {
                m.write_u64(a.rdx, at(a.rcx, n as u64 * 2)?)
                    .map_err(fault)?;
            }
            if value.is_infinite() {
                super::crt::set_errno(m, c.gs_base, 34)?;
            }
            c.xmm[0] = u128::from(value.to_bits());
            Ok(0)
        }
    );
    // Power requests are virtual guest policy records, not host assertions.
    let st = Arc::clone(state);
    bind!(POWER, "PowerCreateRequest", move |a, c, m| {
        if a.rcx == 0 || !m.can_read(a.rcx, 16) {
            return st.fail(c.gs_base, 87, u64::MAX);
        }
        let version = m.read_u32(a.rcx).map_err(fault)?;
        let flags = m.read_u32(at(a.rcx, 4)?).map_err(fault)?;
        let reason = m.read_u64(at(a.rcx, 8)?).map_err(fault)?;
        if version != 0 || flags != 1 || !wide(m, reason)?.is_some_and(|s| !s.is_empty()) {
            return st.fail(c.gs_base, 87, u64::MAX);
        }
        let mut o = st.objects.lock().expect("guest object state");
        if o.power_requests200.len() >= 128 {
            return st.fail(c.gs_base, 8, u64::MAX);
        }
        let Some(h) = o.next_handle() else {
            return st.fail(c.gs_base, 8, u64::MAX);
        };
        o.last_handle = h;
        o.power_requests200.insert(h, (st.process_id, [0u32; 4]));
        Ok(h)
    });
    for (name, set) in [("PowerSetRequest", true), ("PowerClearRequest", false)] {
        let st = Arc::clone(state);
        bind!(POWER, name, move |a, c, _| {
            let k = a.rdx as u32 as usize;
            if k >= 4 {
                return st.fail(c.gs_base, 87, 0);
            }
            let mut o = st.objects.lock().expect("guest object state");
            let Some((owner, counts)) = o.power_requests200.get_mut(&a.rcx) else {
                return st.fail(c.gs_base, 6, 0);
            };
            if *owner != st.process_id {
                return st.fail(c.gs_base, 6, 0);
            }
            let n = if set {
                counts[k].checked_add(1)
            } else {
                counts[k].checked_sub(1)
            };
            let Some(n) = n else {
                return st.fail(c.gs_base, 87, 0);
            };
            counts[k] = n;
            Ok(1)
        });
    }
    // Native device path belongs to the isolated C: drive, never a host path.
    let st = Arc::clone(state);
    bind!(
        "api-ms-win-core-psapi-l1-1-0.dll",
        "K32GetProcessImageFileNameW",
        move |a, c, m| {
            let valid = a.rcx == CURRENT_PROCESS
                || matches!(
                    st.objects
                        .lock()
                        .expect("guest object state")
                        .handles
                        .get(&a.rcx),
                    Some(GuestObject::Process)
                );
            if !valid {
                return st.fail(c.gs_base, 6, 0);
            }
            let Some(path) = guest_path(&st) else {
                return st.fail(c.gs_base, 2, 0);
            };
            let b = wz(&path);
            if (a.r8 as u32 as usize) < b.len() / 2 {
                return st.fail(c.gs_base, 122, 0);
            }
            if a.rdx == 0 {
                return st.fail(c.gs_base, 87, 0);
            }
            m.write_bytes(a.rdx, &b).map_err(fault)?;
            Ok((b.len() / 2 - 1) as u64)
        }
    );
    let st = Arc::clone(state);
    bind!("userenv.dll", "GetUserProfileDirectoryW", move |a, c, m| {
        if a.rcx != super::advapi::MACHINE_TOKEN {
            return st.fail(c.gs_base, 6, 0);
        }
        if a.r8 == 0 || !m.can_write(a.r8, 4) {
            return st.fail(c.gs_base, 87, 0);
        }
        let profile = st
            .environment
            .lock()
            .expect("guest environment")
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("USERPROFILE"))
            .map(|(_, v)| v.clone());
        let Some(profile) = profile.filter(|s| s.to_ascii_lowercase().starts_with("c:\\")) else {
            return st.fail(c.gs_base, 2, 0);
        };
        let b = wz(&profile);
        let n = (b.len() / 2) as u32;
        let cap = m.read_u32(a.r8).map_err(fault)?;
        if cap < n || a.rdx == 0 {
            m.write_u32(a.r8, n).map_err(fault)?;
            return st.fail(c.gs_base, 122, 0);
        }
        m.check_write(a.rdx, b.len()).map_err(fault)?;
        m.write_bytes(a.rdx, &b).map_err(fault)?;
        m.write_u32(a.r8, n).map_err(fault)?;
        Ok(1)
    });
    // Generic credentials are private to this guest registry instance, only
    // session persistence. They never read/write the host keychain or network.
    let st = Arc::clone(state);
    let t = Arc::clone(&local);
    bind!(CRED, "CredWriteW", move |a, c, m| {
        let fail = |e| st.fail(c.gs_base, e, 0);
        if a.rcx == 0 || a.rdx != 0 || !m.can_read(a.rcx, 80) {
            return fail(87);
        }
        let p = a.rcx;
        if m.read_u32(p).map_err(fault)? != 0
            || m.read_u32(p + 4).map_err(fault)? != 1
            || m.read_u32(p + 48).map_err(fault)? != 1
            || m.read_u32(p + 52).map_err(fault)? != 0
            || m.read_u64(p + 56).map_err(fault)? != 0
            || m.read_u64(p + 64).map_err(fault)? != 0
        {
            return fail(50);
        }
        let Some(target) = wide(m, m.read_u64(p + 8).map_err(fault)?)?
            .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 3276)
        else {
            return fail(87);
        };
        let comment = wide(m, m.read_u64(p + 16).map_err(fault)?)?.unwrap_or_default();
        let user = wide(m, m.read_u64(p + 72).map_err(fault)?)?.unwrap_or_default();
        let n = m.read_u32(p + 32).map_err(fault)? as usize;
        let bp = m.read_u64(p + 40).map_err(fault)?;
        if n > 2560 || (n > 0 && bp == 0) {
            return fail(87);
        }
        let mut blob = vec![0; n];
        if n > 0 {
            m.read_bytes(bp, &mut blob).map_err(fault)?;
        }
        let mut t = t.lock().expect("guest credentials");
        let key = target.to_lowercase();
        if t.creds.len() >= 128 && !t.creds.contains_key(&key) {
            return fail(8);
        }
        t.creds.insert(
            key,
            Credential {
                target,
                comment,
                user,
                blob,
                stamp: st.clock.now_filetime(),
            },
        );
        Ok(1)
    });
    let st = Arc::clone(state);
    let t = Arc::clone(&local);
    bind!(CRED, "CredDeleteW", move |a, c, m| {
        if a.rdx as u32 != 1 || a.r8 != 0 {
            return st.fail(c.gs_base, 87, 0);
        }
        let Some(key) = wide(m, a.rcx)? else {
            return st.fail(c.gs_base, 87, 0);
        };
        if t.lock()
            .expect("guest credentials")
            .creds
            .remove(&key.to_lowercase())
            .is_some()
        {
            Ok(1)
        } else {
            st.fail(c.gs_base, 1168, 0)
        }
    });
    let st = Arc::clone(state);
    let t = Arc::clone(&local);
    bind!(CRED, "CredEnumerateW", move |a, c, m| {
        if a.rdx != 0
            || a.r8 == 0
            || a.r9 == 0
            || !m.can_write(a.r8, 4)
            || !m.can_write(a.r9, 8)
            || a.r8.abs_diff(a.r9) < 8
        {
            return st.fail(c.gs_base, 87, 0);
        }
        let filter = if a.rcx == 0 {
            None
        } else {
            let Some(s) = wide(m, a.rcx)? else {
                return st.fail(c.gs_base, 87, 0);
            };
            Some(s.to_lowercase())
        };
        if filter
            .as_ref()
            .is_some_and(|s| s.trim_end_matches('*').contains('*') || s.ends_with("**"))
        {
            return st.fail(c.gs_base, 87, 0);
        }
        let mut t = t.lock().expect("guest credentials");
        let found: Vec<_> = t
            .creds
            .iter()
            .filter(|(k, _)| match &filter {
                None => true,
                Some(f) => {
                    if let Some(prefix) = f.strip_suffix('*') {
                        k.starts_with(prefix)
                    } else {
                        *k == f
                    }
                }
            })
            .map(|(_, v)| v.clone())
            .collect();
        if found.is_empty() {
            return st.fail(c.gs_base, 1168, 0);
        }
        if t.cred_alloc.len() >= 64 {
            return st.fail(c.gs_base, 8, 0);
        }
        let n = found.len();
        let mut data = vec![0; n * 88];
        for (i, v) in found.iter().enumerate() {
            let o = n * 8 + i * 80;
            w64(&mut data, i * 8, o as u64);
            w32(&mut data, o + 4, 1);
            let q = append(&mut data, 0, &wz(&v.target));
            w64(&mut data, o + 8, q);
            if !v.comment.is_empty() {
                let q = append(&mut data, 0, &wz(&v.comment));
                w64(&mut data, o + 16, q);
            }
            w64(&mut data, o + 24, v.stamp);
            w32(&mut data, o + 32, v.blob.len() as u32);
            if !v.blob.is_empty() {
                let q = append(&mut data, 0, &v.blob);
                w64(&mut data, o + 40, q);
            }
            w32(&mut data, o + 48, 1);
            if !v.user.is_empty() {
                let q = append(&mut data, 0, &wz(&v.user));
                w64(&mut data, o + 72, q);
            }
        }
        let p = match m.map_heap_allocation(PROCESS_HEAP, data.len()) {
            Ok(p) => p,
            Err(_) => return st.fail(c.gs_base, 8, 0),
        };
        for i in 0..n {
            for o in [
                i * 8,
                n * 8 + i * 80 + 8,
                n * 8 + i * 80 + 16,
                n * 8 + i * 80 + 40,
                n * 8 + i * 80 + 72,
            ] {
                let q = u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
                if q != 0 {
                    w64(&mut data, o, p + q);
                }
            }
        }
        if let Err(e) = m
            .write_bytes(p, &data)
            .and_then(|_| m.write_u32(a.r8, n as u32))
            .and_then(|_| m.write_u64(a.r9, p))
        {
            m.release_heap_allocation(PROCESS_HEAP, p);
            return Err(fault(e));
        }
        t.cred_alloc.insert(p, data.len());
        Ok(1)
    });
    let t = Arc::clone(&local);
    bind!(CRED, "CredFree", move |a, _, m| {
        if a.rcx == 0 {
            return Ok(0);
        }
        let mut t = t.lock().expect("guest credentials");
        let Some(&n) = t.cred_alloc.get(&a.rcx) else {
            return Err(ExitReason::IllegalInstruction(0xfe));
        };
        if m.heap_allocation_size(PROCESS_HEAP, a.rcx) != Some(n) {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        m.write_bytes(a.rcx, &vec![0; n]).map_err(fault)?;
        if !m.release_heap_allocation(PROCESS_HEAP, a.rcx) {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        t.cred_alloc.remove(&a.rcx);
        Ok(0)
    });
}
