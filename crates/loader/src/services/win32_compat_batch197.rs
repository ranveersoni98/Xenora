// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded standalone AppModel, NLS, PE resources and C locale services.
use super::ServicesState;
use crate::{
    cpu::ExitReason,
    imports::{ImportRegistry, ServiceStatus},
    memory::{GuestMemory, MemoryError},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};
type R<T> = Result<T, ExitReason>;
const APP: &str = "api-ms-win-appmodel-runtime-l1-1-0.dll";
const APP3: &str = "api-ms-win-appmodel-runtime-l1-1-3.dll";
const NLS: &str = "api-ms-win-core-localization-l1-2-0.dll";
const STR: &str = "api-ms-win-core-string-l1-1-0.dll";
const LOC: &str = "api-ms-win-crt-locale-l1-1-0.dll";
const RES: &str = "api-ms-win-core-libraryloader-l1-2-0.dll";
const FIND: &str = "api-ms-win-core-libraryloader-l1-2-1.dll";
const LIM: usize = 32768;
fn add(a: u64, b: u64) -> R<u64> {
    a.checked_add(b)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}
fn wide(m: &GuestMemory, p: u64, n: i32) -> R<Vec<u16>> {
    let mut v = Vec::new();
    for i in 0..if n < 0 { LIM } else { n as usize } {
        let u = m
            .read_u16(add(p, 2 * i as u64)?)
            .map_err(ExitReason::MemoryFault)?;
        if n < 0 && u == 0 {
            return Ok(v);
        }
        v.push(u);
    }
    if n < 0 {
        Err(ExitReason::IllegalInstruction(0xfe))
    } else {
        Ok(v)
    }
}
fn text(m: &GuestMemory, p: u64) -> R<Option<String>> {
    if p == 0 {
        return Ok(None);
    }
    Ok(String::from_utf16(&wide(m, p, -1)?).ok())
}
fn bytes(v: &[u16]) -> Vec<u8> {
    v.iter().copied().flat_map(u16::to_le_bytes).collect()
}
fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn out(m: &mut GuestMemory, len: u64, p: u64, v: &[u16]) -> R<u64> {
    if len == 0 {
        return Ok(87);
    }
    let cap = m.read_u32(len).map_err(ExitReason::MemoryFault)?;
    m.write_u32(len, v.len() as u32)
        .map_err(ExitReason::MemoryFault)?;
    if p == 0 || cap < v.len() as u32 {
        return Ok(122);
    }
    m.write_bytes(p, &bytes(v))
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
fn valid_name(s: &str) -> bool {
    (3..=50).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}
fn valid_pub(s: &str) -> bool {
    s.len() == 13
        && s.bytes()
            .all(|b| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&b.to_ascii_lowercase()))
}
fn family(s: &str) -> Option<(&str, &str)> {
    let (n, p) = s.split_once('_')?;
    (valid_name(n) && valid_pub(p)).then_some((n, p))
}
fn full(s: &str) -> Option<String> {
    let v: Vec<_> = s.split('_').collect();
    if v.len() != 5 || !valid_name(v[0]) || !valid_pub(v[4]) {
        return None;
    }
    let ver: Vec<_> = v[1].split('.').collect();
    if ver.len() != 4
        || !ver.iter().all(|n| {
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u16>().is_ok()
        })
    {
        return None;
    }
    if !matches!(v[2], "x86" | "x64" | "arm" | "arm64" | "neutral" | "x86a64") {
        return None;
    }
    if v[3].len() > 30
        || !v[3]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return None;
    }
    Some(format!("{}_{}", v[0], v[4]))
}
fn no_package(m: &GuestMemory, len: u64) -> R<u64> {
    if len == 0 {
        return Ok(87);
    }
    m.read_u32(len).map_err(ExitReason::MemoryFault)?;
    Ok(15700)
}
fn locale_ok(m: &GuestMemory, p: u64) -> R<bool> {
    Ok(p == 0 || text(m, p)?.is_some_and(|s| s.eq_ignore_ascii_case("en-US") || s.is_empty()))
}
fn counted_ok(p: u64, n: i32) -> bool {
    p != 0 && (n == -1 || (n > 0 && n as usize <= LIM))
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
fn nls_out(st: &ServicesState, teb: u64, m: &mut GuestMemory, p: u64, n: i32, v: &[u16]) -> R<u64> {
    if n < 0 || (n > 0 && p == 0) {
        return st.fail(teb, 87, 0);
    }
    if n == 0 {
        return Ok(v.len() as u64);
    }
    if (n as usize) < v.len() {
        return st.fail(teb, 122, 0);
    }
    m.write_bytes(p, &bytes(v))
        .map_err(ExitReason::MemoryFault)?;
    Ok(v.len() as u64)
}
#[derive(Clone, Copy)]
struct Resource {
    module: u64,
    data: u64,
    size: u32,
}
#[derive(Default)]
struct Cache {
    resources: BTreeMap<u64, Resource>,
    loaded: BTreeSet<u64>,
    c_name: u64,
    c_names: u64,
    ctype: u64,
}
// Only exact, admitted image bases are accepted. PE32/PE32+ resource directory,
// offsets relative to its root, integer and UTF-16 names, bounded language fallback.
fn find_resource(m: &GuestMemory, base: u64, name: u64, kind: u64) -> R<Option<(u64, Resource)>> {
    let Some((base, size)) = m.phoenix_xxxvi_resource_image_span(base) else {
        return Ok(None);
    };
    let rd16 = |o: u64| -> Option<u16> {
        if o.checked_add(2)? > size {
            return None;
        }
        m.read_u16(base.checked_add(o)?).ok()
    };
    let rd32 = |o: u64| -> Option<u32> {
        if o.checked_add(4)? > size {
            return None;
        }
        m.read_u32(base.checked_add(o)?).ok()
    };
    let parse = || -> Option<(u64, Resource)> {
        if rd16(0)? != 0x5a4d {
            return None;
        }
        let pe = u64::from(rd32(0x3c)?);
        if rd32(pe)? != 0x4550 {
            return None;
        }
        let opt = pe.checked_add(24)?;
        let (num, dirs) = match rd16(opt)? {
            0x20b => (108, 112),
            0x10b => (92, 96),
            _ => return None,
        };
        if u64::from(rd16(pe + 20)?) < dirs + 24 || rd32(opt + num)? < 3 {
            return None;
        }
        let root = u64::from(rd32(opt + dirs + 16)?);
        let span = u64::from(rd32(opt + dirs + 20)?);
        if root == 0 || span < 16 || root.checked_add(span)? > size {
            return None;
        }
        let u16r = |o: u64| -> Option<u16> {
            if o.checked_add(2)? > span {
                return None;
            }
            rd16(root + o)
        };
        let u32r = |o: u64| -> Option<u32> {
            if o.checked_add(4)? > span {
                return None;
            }
            rd32(root + o)
        };
        let matches_name = |entry: u32, query: u64| -> Option<bool> {
            if query <= 0xffff {
                return Some(entry == query as u32);
            }
            if entry & 0x80000000 == 0 {
                return Some(false);
            }
            let off = u64::from(entry & 0x7fffffff);
            let n = u16r(off)? as usize;
            if n > 4096 {
                return None;
            }
            let mut v = Vec::with_capacity(n);
            for i in 0..n {
                v.push(u16r(off + 2 + 2 * i as u64)?);
            }
            let q = wide(m, query, -1).ok()?;
            Some(
                q.len() == v.len()
                    && q.iter()
                        .zip(v)
                        .all(|(a, b)| fold(*a, false) == fold(b, false)),
            )
        };
        let entries = |off: u64| -> Option<Vec<(u32, u32)>> {
            let n = u64::from(u16r(off + 12)?) + u64::from(u16r(off + 14)?);
            if n > 4096 || off.checked_add(16 + 8 * n)? > span {
                return None;
            }
            (0..n)
                .map(|i| Some((u32r(off + 16 + 8 * i)?, u32r(off + 20 + 8 * i)?)))
                .collect()
        };
        let mut dir = 0;
        for q in [kind, name] {
            let (_, v) = entries(dir)?
                .into_iter()
                .find(|(k, _)| matches_name(*k, q) == Some(true))?;
            if v & 0x80000000 == 0 {
                return None;
            }
            dir = u64::from(v & 0x7fffffff);
        }
        let mut langs = entries(dir)?;
        langs.retain(|(k, v)| k & 0x80000000 == 0 && v & 0x80000000 == 0);
        langs.sort_by_key(|(k, _)| match *k {
            0 => 0,
            0x409 => 1,
            9 => 2,
            _ => 3,
        });
        let entry = u64::from(langs.first()?.1);
        if entry.checked_add(16)? > span {
            return None;
        }
        let rva = u64::from(u32r(entry)?);
        let n = u32r(entry + 4)?;
        if rva.checked_add(u64::from(n))? > size {
            return None;
        }
        let data = base.checked_add(rva)?;
        if n > 0 {
            m.validate_access(data, n as usize, "read").ok()?;
        }
        Some((
            base.checked_add(root + entry)?,
            Resource {
                module: base,
                data,
                size: n,
            },
        ))
    };
    Ok(parse())
}
// A cached descriptor is valid only while its original module and data
// extent are still mapped. Resource handles are invalid after module unload.
fn phoenix_xxxvi_resource_current(m: &GuestMemory, h: u64, v: Resource) -> bool {
    let Some((base, span)) = m.phoenix_xxxvi_resource_image_span(v.module) else {
        return false;
    };
    let Some(off) = h.checked_sub(base) else {
        return false;
    };
    if off.checked_add(16).is_none_or(|end| end > span) {
        return false;
    }
    let Ok(rva) = m.read_u32(h) else { return false };
    let Ok(size) = m.read_u32(h + 4) else {
        return false;
    };
    if size != v.size || base.checked_add(u64::from(rva)) != Some(v.data) {
        return false;
    }
    if u64::from(rva)
        .checked_add(u64::from(size))
        .is_none_or(|end| end > span)
    {
        return false;
    }
    size == 0 || m.validate_access(v.data, size as usize, "read").is_ok()
}
fn cell(m: &mut GuestMemory, slot: &mut u64, v: &[u8]) -> R<u64> {
    if *slot != 0 {
        let mut old = vec![0; v.len()];
        if m.read_bytes(*slot, &mut old).is_ok() && old == v {
            return Ok(*slot);
        }
    }
    let p = m
        .map_graphics_allocation(v.len())
        .map_err(ExitReason::MemoryFault)?;
    m.write_bytes(p, v).map_err(ExitReason::MemoryFault)?;
    *slot = p;
    Ok(p)
}
pub(super) fn register(r: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let cache = Arc::new(Mutex::new(Cache::default()));
    macro_rules! bind {
        ($m:expr,$s:expr,$f:expr) => {
            if r.binding($m, $s).is_none() {
                r.register_with_status($m, $s, ServiceStatus::Partial, $f);
            }
        };
    }
    for s in [
        "GetCurrentPackageFamilyName",
        "GetCurrentPackageFullName",
        "GetCurrentPackagePath",
    ] {
        bind!(APP, s, |a, _, m| no_package(m, a.rcx));
    }
    bind!(APP3, "GetCurrentPackagePath2", |a, _, m| {
        if a.rcx as u32 > 2 {
            return Ok(87);
        }
        no_package(m, a.rdx)
    });
    bind!(APP, "PackageFamilyNameFromFullName", |a, _, m| {
        let Some(s) = text(m, a.rcx)?.and_then(|s| full(&s)) else {
            return Ok(87);
        };
        out(m, a.rdx, a.r8, &wz(&s))
    });
    bind!(APP, "PackageNameAndPublisherIdFromFamilyName", |a, _, m| {
        let dst = a.get(4, m).map_err(ExitReason::MemoryFault)?;
        let Some(s) = text(m, a.rcx)? else {
            return Ok(87);
        };
        let Some((name, pubid)) = family(&s) else {
            return Ok(87);
        };
        if a.rdx == 0 || a.r9 == 0 {
            return Ok(87);
        }
        let n = wz(name);
        let p = wz(pubid);
        let nc = m.read_u32(a.rdx).map_err(ExitReason::MemoryFault)?;
        let pc = m.read_u32(a.r9).map_err(ExitReason::MemoryFault)?;
        m.write_u32(a.rdx, n.len() as u32)
            .map_err(ExitReason::MemoryFault)?;
        m.write_u32(a.r9, p.len() as u32)
            .map_err(ExitReason::MemoryFault)?;
        if a.r8 == 0 || dst == 0 || nc < n.len() as u32 || pc < p.len() as u32 {
            return Ok(122);
        }
        m.check_write(a.r8, n.len() * 2)
            .map_err(ExitReason::MemoryFault)?;
        m.check_write(dst, p.len() * 2)
            .map_err(ExitReason::MemoryFault)?;
        m.write_bytes(a.r8, &bytes(&n))
            .map_err(ExitReason::MemoryFault)?;
        m.write_bytes(dst, &bytes(&p))
            .map_err(ExitReason::MemoryFault)?;
        Ok(0)
    });
    bind!(NLS, "GetUserGeoID", |a, _, _| Ok(if a.rcx as u32 == 16 {
        244
    } else {
        u32::MAX as u64
    }));
    let st = Arc::clone(state);
    bind!(NLS, "GetGeoInfoW", move |a, c, m| {
        let lang = a.get(4, m).map_err(ExitReason::MemoryFault)? as u16;
        if a.rcx as u32 != 244 || !matches!(lang, 0 | 9 | 0x409) {
            return st.fail(c.gs_base, 87, 0);
        }
        let v = match a.rdx as u32 {
            1 => "244",
            4 => "US",
            5 => "USA",
            6 => "en-US",
            8 => "United States",
            9 => "United States of America",
            _ => return st.fail(c.gs_base, 87, 0),
        };
        nls_out(&st, c.gs_base, m, a.r8, a.r9 as i32, &wz(v))
    });
    let st = Arc::clone(state);
    bind!(STR, "CompareStringEx", move |a, c, m| {
        let p = a.get(4, m).map_err(ExitReason::MemoryFault)?;
        let n = a.get(5, m).map_err(ExitReason::MemoryFault)? as i32;
        let version = a.get(6, m).map_err(ExitReason::MemoryFault)?;
        let reserved = a.get(7, m).map_err(ExitReason::MemoryFault)?;
        let param = a.get(8, m).map_err(ExitReason::MemoryFault)?;
        if version != 0
            || reserved != 0
            || param != 0
            || a.rdx as u32 & !1 != 0
            || !locale_ok(m, a.rcx)?
            || !counted_ok(a.r8, a.r9 as i32)
            || !counted_ok(p, n)
        {
            return st.fail(c.gs_base, 87, 0);
        }
        let mut x = wide(m, a.r8, a.r9 as i32)?;
        let mut y = wide(m, p, n)?;
        if x.iter().chain(y.iter()).any(|u| *u > 127) {
            return st.fail(c.gs_base, 50, 0);
        }
        if a.rdx & 1 != 0 {
            x.iter_mut()
                .chain(y.iter_mut())
                .for_each(|u| *u = fold(*u, false));
        }
        Ok(match x.cmp(&y) {
            std::cmp::Ordering::Less => 1,
            std::cmp::Ordering::Equal => 2,
            std::cmp::Ordering::Greater => 3,
        })
    });
    let st = Arc::clone(state);
    bind!(NLS, "LCMapStringEx", move |a, c, m| {
        let dst = a.get(4, m).map_err(ExitReason::MemoryFault)?;
        let cap = a.get(5, m).map_err(ExitReason::MemoryFault)? as i32;
        let version = a.get(6, m).map_err(ExitReason::MemoryFault)?;
        let reserved = a.get(7, m).map_err(ExitReason::MemoryFault)?;
        let param = a.get(8, m).map_err(ExitReason::MemoryFault)?;
        if version != 0
            || reserved != 0
            || param != 0
            || !matches!(a.rdx as u32, 0x100 | 0x200)
            || !locale_ok(m, a.rcx)?
            || !counted_ok(a.r8, a.r9 as i32)
        {
            return st.fail(c.gs_base, 87, 0);
        }
        let mut v = wide(m, a.r8, a.r9 as i32)?;
        if v.iter().any(|u| *u > 127) {
            return st.fail(c.gs_base, 50, 0);
        }
        v.iter_mut().for_each(|u| *u = fold(*u, a.rdx == 0x200));
        if a.r9 as i32 == -1 {
            v.push(0);
        }
        nls_out(&st, c.gs_base, m, dst, cap, &v)
    });
    let st = Arc::clone(state);
    let ca = Arc::clone(&cache);
    bind!(FIND, "FindResourceW", move |a, c, m| {
        let Some((h, v)) = find_resource(m, a.rcx, a.rdx, a.r8)? else {
            return st.fail(c.gs_base, 1814, 0);
        };
        ca.lock().expect("resources").resources.insert(h, v);
        Ok(h)
    });
    let st = Arc::clone(state);
    let ca = Arc::clone(&cache);
    bind!(RES, "SizeofResource", move |a, c, m| {
        let ca = ca.lock().expect("resources");
        let base = if a.rcx == 0 {
            m.main_image.map(|i| i.base).unwrap_or(0)
        } else {
            a.rcx
        };
        match ca.resources.get(&a.rdx) {
            Some(v) if v.module == base && phoenix_xxxvi_resource_current(m, a.rdx, *v) => {
                Ok(u64::from(v.size))
            }
            _ => st.fail(c.gs_base, 6, 0),
        }
    });
    let st = Arc::clone(state);
    let ca = Arc::clone(&cache);
    bind!(RES, "LoadResource", move |a, c, m| {
        let mut ca = ca.lock().expect("resources");
        let base = if a.rcx == 0 {
            m.main_image.map(|i| i.base).unwrap_or(0)
        } else {
            a.rcx
        };
        let Some(v) = ca
            .resources
            .get(&a.rdx)
            .copied()
            .filter(|v| v.module == base && phoenix_xxxvi_resource_current(m, a.rdx, *v))
        else {
            return st.fail(c.gs_base, 6, 0);
        };
        ca.loaded.insert(v.data);
        Ok(v.data)
    });
    let ca = Arc::clone(&cache);
    bind!(RES, "LockResource", move |a, _, m| {
        let ca = ca.lock().expect("resources");
        Ok(
            if ca.loaded.contains(&a.rcx)
                && ca
                    .resources
                    .iter()
                    .any(|(&h, v)| v.data == a.rcx && phoenix_xxxvi_resource_current(m, h, *v))
            {
                a.rcx
            } else {
                0
            },
        )
    });
    // C-only locale: reject every requested change to a different locale.
    let ca = Arc::clone(&cache);
    bind!(LOC, "setlocale", move |a, c, m| {
        if a.rcx as u32 > 5 {
            super::crt::set_errno(m, c.gs_base, 22)?;
            return Ok(0);
        }
        if a.rdx != 0
            && (m.read_u8(a.rdx).map_err(ExitReason::MemoryFault)? != b'C'
                || m.read_u8(add(a.rdx, 1)?).map_err(ExitReason::MemoryFault)? != 0)
        {
            return Ok(0);
        }
        cell(m, &mut ca.lock().expect("locale").c_name, b"C\0")
    });
    let ca = Arc::clone(&cache);
    bind!(LOC, "___lc_locale_name_func", move |_, _, m| cell(
        m,
        &mut ca.lock().expect("locale").c_names,
        &[0u8; 48]
    ));
    let ca = Arc::clone(&cache);
    bind!(LOC, "__pctype_func", move |_, _, m| {
        let mut tab = vec![0u16; 384];
        for b in 0..128 {
            let u = b as u8;
            let mut f = super::compare::ctype1(u16::from(u));
            if u == b'\t' {
                f &= !0x40;
            }
            tab[128 + b] = f;
        }
        let p = cell(m, &mut ca.lock().expect("locale").ctype, &bytes(&tab))?;
        add(p, 256)
    });
}

#[cfg(test)]
mod phoenix_xxxvi_tests {
    use super::*;
    use crate::memory::{MainImage, MemoryPermissions};

    fn w16(b: &mut [u8], at: usize, v: u16) {
        b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn w32(b: &mut [u8], at: usize, v: u32) {
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn authored_image() -> Vec<u8> {
        let mut b = vec![0u8; 0x2000];
        w16(&mut b, 0, 0x5a4d);
        w32(&mut b, 0x3c, 0x80);
        w32(&mut b, 0x80, 0x4550);
        w16(&mut b, 0x94, 0xf0);
        let opt = 0x98;
        w16(&mut b, opt, 0x20b);
        w32(&mut b, opt + 108, 16);
        w32(&mut b, opt + 128, 0x1000);
        w32(&mut b, opt + 132, 0x100);
        let root = 0x1000;
        w16(&mut b, root + 14, 1);
        w32(&mut b, root + 16, 10);
        w32(&mut b, root + 20, 0x80000020);
        w16(&mut b, root + 0x20 + 14, 1);
        w32(&mut b, root + 0x30, 101);
        w32(&mut b, root + 0x34, 0x80000040);
        w16(&mut b, root + 0x40 + 14, 1);
        w32(&mut b, root + 0x50, 1033);
        w32(&mut b, root + 0x54, 0x60);
        w32(&mut b, root + 0x60, 0x1800);
        w32(&mut b, root + 0x64, 4);
        b[0x1800..0x1804].copy_from_slice(b"TEST");
        b
    }

    #[test]
    fn phoenix_xxxvi_dll_resource_lookup() {
        let mut m = GuestMemory::new();
        let base = 0x180000000u64;
        let image = authored_image();
        m.map_region_with_data(base, image.len(), MemoryPermissions::READ_WRITE, &image)
            .unwrap();
        // A PE-looking allocation that has not been admitted is not a module.
        assert!(find_resource(&m, base, 101, 10).unwrap().is_none());
        m.reserve_module_image_span(base, base + image.len() as u64)
            .unwrap();
        let (h, v) = find_resource(&m, base, 101, 10)
            .unwrap()
            .expect("authored DLL resource");
        assert_eq!(h, base + 0x1060);
        assert_eq!(v.data, base + 0x1800);
        assert_eq!(v.size, 4);
        assert!(phoenix_xxxvi_resource_current(&m, h, v));
        assert!(find_resource(&m, base + 1, 101, 10).unwrap().is_none());
        assert!(find_resource(&m, 0, 101, 10).unwrap().is_none());
        assert!(find_resource(&m, base, 102, 10).unwrap().is_none());
        assert!(m.release_module_image(base));
        assert!(!phoenix_xxxvi_resource_current(&m, h, v));
        assert!(find_resource(&m, base, 101, 10).unwrap().is_none());
    }

    #[test]
    fn phoenix_xxxvi_null_handle_stays_main_only() {
        let mut m = GuestMemory::new();
        let base = 0x140000000u64;
        let image = authored_image();
        m.map_region_with_data(base, image.len(), MemoryPermissions::READ_WRITE, &image)
            .unwrap();
        m.main_image = Some(MainImage {
            base,
            size: image.len() as u32,
            entry_point: base + 0x200,
        });
        let (h, v) = find_resource(&m, 0, 101, 10).unwrap().unwrap();
        assert_eq!(h, base + 0x1060);
        assert!(phoenix_xxxvi_resource_current(&m, h, v));
        assert!(find_resource(&m, base, 102, 10).unwrap().is_none());
        m.write_u32(h + 4, 0x4000).unwrap();
        assert!(!phoenix_xxxvi_resource_current(&m, h, v));
        assert!(find_resource(&m, base, 101, 10).unwrap().is_none());
    }
}
