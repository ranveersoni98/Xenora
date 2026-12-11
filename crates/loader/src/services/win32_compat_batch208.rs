// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX 208: handles for the existing nonprivileged synthetic identity.
//! No host tokens, new identities, privilege assignment or authorization grants.
use super::{CURRENT_THREAD, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use std::{collections::BTreeMap, sync::Arc};
const MODULE: &str = "api-ms-win-security-base-l1-1-0.dll";
const QUERY: u32 = 8;
const DUPLICATE: u32 = 2;
const IMPERSONATE: u32 = 4;
const RIGHTS: u32 = QUERY | DUPLICATE | IMPERSONATE;
#[derive(Clone, Copy)]
struct Token {
    access: u32,
    kind: u32,
    level: u32,
}
#[derive(Default)]
pub(super) struct Tokens208 {
    next: u64,
    handles: BTreeMap<u64, Token>,
    threads: BTreeMap<u64, Token>,
}
impl Tokens208 {
    fn insert(&mut self, t: Token) -> Option<u64> {
        if self.handles.len() >= 256 {
            return None;
        }
        self.next = self.next.checked_add(1).filter(|v| *v <= u32::MAX as u64)?;
        let h = 0x544f_0000_0000_0000 | self.next;
        self.handles.insert(h, t);
        Some(h)
    }
    fn get(&self, h: u64) -> Option<Token> {
        if h == super::advapi::MACHINE_TOKEN {
            Some(Token {
                access: RIGHTS,
                kind: 1,
                level: 2,
            })
        } else {
            self.handles.get(&h).copied()
        }
    }
    pub(super) fn close(&mut self, h: u64) -> bool {
        self.handles.remove(&h).is_some()
    }
    pub(super) fn retire(&mut self, teb: u64) {
        self.threads.remove(&teb);
    }
}
/// Mint a fresh, independently closable primary token for
/// `OpenProcessToken` on the current process. The requested access must
/// be a subset of the modelled rights (or 0 / TOKEN_QUERY, meaning the
/// full modelled set); anything else is ERROR_ACCESS_DENIED (5) and a
/// full table is ERROR_NOT_ENOUGH_MEMORY (8).
pub(super) fn open_machine_token(s: &ServicesState, access: u32) -> Result<u64, u32> {
    let mut t = s.tokens208.lock().expect("guest tokens");
    let Some(rights) = requested(RIGHTS, access) else {
        return Err(5);
    };
    t.insert(Token {
        access: rights,
        kind: 1,
        level: 2,
    })
    .ok_or(8)
}
/// Mint a fresh impersonation token for `DuplicateToken`: a distinct,
/// closable handle every time (never the source handle again), with the
/// impersonation level validated (0..=3, and not above a source
/// impersonation token's level).
pub(super) fn duplicate_token_handle(
    s: &ServicesState,
    token: u64,
    level: u32,
) -> Result<u64, u32> {
    if level > 3 {
        return Err(87);
    }
    let mut t = s.tokens208.lock().expect("guest tokens");
    let Some(src) = t.get(token) else {
        return Err(6);
    };
    if src.access & DUPLICATE == 0 {
        return Err(5);
    }
    if src.kind == 2 && level > src.level {
        return Err(1346);
    }
    t.insert(Token {
        access: src.access,
        kind: 2,
        level,
    })
    .ok_or(8)
}
/// Whether a handle names a token this registry knows: the synthetic
/// machine token or a live minted handle.
pub(super) fn known_token(s: &ServicesState, h: u64) -> bool {
    s.tokens208.lock().expect("guest tokens").get(h).is_some()
}
pub(super) fn close_token_handle(s: &ServicesState, h: u64) -> bool {
    s.tokens208.lock().expect("guest tokens").close(h)
}
fn requested(source: u32, want: u32) -> Option<u32> {
    let rights = if want == 0 || want == 0x02000000 {
        source
    } else {
        want
    };
    (rights & !source == 0).then_some(rights)
}
fn duplicate(
    s: &ServicesState,
    a: &Win64Args,
    teb: u64,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let kind = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
    let out = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let level = a.r9 as u32;
    if !matches!(kind, 1 | 2) || level > 3 || out == 0 || !m.can_write(out, 8) {
        return s.fail(teb, 87, 0);
    }
    if a.r8 != 0 || level == 3 {
        return s.fail(teb, 50, 0);
    }
    let mut t = s.tokens208.lock().expect("guest tokens");
    let Some(src) = t.get(a.rcx) else {
        return s.fail(teb, 6, 0);
    };
    if src.access & DUPLICATE == 0 {
        return s.fail(teb, 5, 0);
    }
    if src.kind == 2 && level > src.level {
        return s.fail(teb, 1346, 0);
    }
    // Never create a primary token from an impersonation token in this model.
    if src.kind == 2 && kind == 1 {
        return s.fail(teb, 50, 0);
    }
    let Some(access) = requested(src.access, a.rdx as u32) else {
        return s.fail(teb, 5, 0);
    };
    let Some(h) = t.insert(Token {
        access,
        kind,
        level,
    }) else {
        return s.fail(teb, 8, 0);
    };
    if let Err(e) = m.write_u64(out, h) {
        t.close(h);
        return Err(ExitReason::MemoryFault(e));
    }
    Ok(1)
}
pub(super) fn open_current(
    s: &ServicesState,
    a: &Win64Args,
    teb: u64,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r9 == 0 || !m.can_write(a.r9, 8) {
        return s.fail(teb, 998, 0);
    }
    if a.rcx != CURRENT_THREAD {
        return s.fail(teb, 50, 0);
    }
    let mut t = s.tokens208.lock().expect("guest tokens");
    let Some(src) = t.threads.get(&teb).copied() else {
        return s.fail(teb, 1008, 0);
    };
    let Some(access) = requested(src.access, a.rdx as u32) else {
        return s.fail(teb, 5, 0);
    };
    let Some(h) = t.insert(Token { access, ..src }) else {
        return s.fail(teb, 8, 0);
    };
    if let Err(e) = m.write_u64(a.r9, h) {
        t.close(h);
        return Err(ExitReason::MemoryFault(e));
    }
    Ok(1)
}
pub(super) fn information(
    s: &ServicesState,
    m: &mut GuestMemory,
    teb: u64,
    token: u64,
    class: u64,
    out: u64,
    len: u64,
    ret: u64,
) -> Result<u64, ExitReason> {
    let Some(t) = s
        .tokens208
        .lock()
        .expect("guest tokens")
        .handles
        .get(&token)
        .copied()
    else {
        return s.fail(teb, 6, 0);
    };
    if t.access & QUERY == 0 {
        return s.fail(teb, 5, 0);
    }
    if class == 1 {
        return super::advapi::get_token_information_typed(
            s,
            m,
            teb,
            super::advapi::MACHINE_TOKEN,
            class,
            out,
            len,
            ret,
        );
    }
    let val = match class {
        8 => t.kind,
        9 if t.kind == 2 => t.level,
        _ => return s.fail(teb, 87, 0),
    };
    if ret == 0 || !m.can_write(ret, 4) {
        return s.fail(teb, 998, 0);
    }
    if (len as u32) < 4 {
        m.write_u32(ret, 4).map_err(ExitReason::MemoryFault)?;
        return s.fail(teb, 122, 0);
    }
    if out == 0 || !m.can_write(out, 4) {
        return s.fail(teb, 998, 0);
    }
    m.write_u32(ret, 4).map_err(ExitReason::MemoryFault)?;
    m.write_u32(out, val).map_err(ExitReason::MemoryFault)?;
    Ok(1)
}
pub(super) fn membership(
    s: &ServicesState,
    m: &mut GuestMemory,
    teb: u64,
    token: u64,
    sid: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    let Some(t) = s
        .tokens208
        .lock()
        .expect("guest tokens")
        .handles
        .get(&token)
        .copied()
    else {
        return s.fail(teb, 6, 0);
    };
    if t.access & QUERY == 0 {
        return s.fail(teb, 5, 0);
    }
    if t.kind != 2 || t.level == 0 {
        return s.fail(teb, 1346, 0);
    }
    super::advapi::check_token_membership_typed(s, m, teb, super::advapi::MACHINE_TOKEN, sid, out)
}
pub(super) fn register(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = s.clone();
    r.register_with_status(
        "advapi32.dll",
        "DuplicateTokenEx",
        ServiceStatus::Partial,
        move |a, c, m| duplicate(&st, a, c.gs_base, m),
    );
    let st = s.clone();
    r.register_with_status(
        "advapi32.dll",
        "ImpersonateLoggedOnUser",
        ServiceStatus::Partial,
        move |a, c, _| {
            let mut t = st.tokens208.lock().expect("guest tokens");
            // Only independently duplicated, explicitly limited local tokens.
            let Some(src) = t.handles.get(&a.rcx).copied() else {
                return st.fail(c.gs_base, 6, 0);
            };
            let need = QUERY
                | if src.kind == 1 {
                    DUPLICATE
                } else {
                    IMPERSONATE
                };
            if src.access & need != need {
                return st.fail(c.gs_base, 5, 0);
            }
            if src.kind == 2 && src.level < 2 {
                return st.fail(c.gs_base, 1346, 0);
            }
            if t.threads.len() >= 256 && !t.threads.contains_key(&c.gs_base) {
                return st.fail(c.gs_base, 8, 0);
            }
            t.threads.insert(
                c.gs_base,
                Token {
                    kind: 2,
                    level: 2,
                    ..src
                },
            );
            Ok(1)
        },
    );
    let st = s.clone();
    r.register_with_status(
        "advapi32.dll",
        "RevertToSelf",
        ServiceStatus::Partial,
        move |_, c, _| {
            st.tokens208.lock().expect("guest tokens").retire(c.gs_base);
            Ok(1)
        },
    );
    for name in [
        "DuplicateTokenEx",
        "ImpersonateLoggedOnUser",
        "RevertToSelf",
    ] {
        r.try_alias(MODULE, "advapi32.dll", name)
            .expect("token208 alias");
    }
}
