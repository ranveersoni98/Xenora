// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-local message data. Admission does not establish signature or certificate trust.
use super::ServicesState;
use crate::{
    cpu::ExitReason,
    imports::{ImportRegistry, ServiceStatus},
};
use std::{collections::BTreeMap, sync::Arc};
#[derive(Default)]
pub(super) struct Messages202 {
    next: u64,
    live: BTreeMap<u64, BTreeMap<(u32, u32), Vec<u8>>>,
}
impl ServicesState {
    /// An embedding decoder may supply actual, already decoded byte-only message parameters.
    /// No nested guest pointers, verification, signature generation, or implicit credentials.
    pub fn provision_message202(&self, params: BTreeMap<(u32, u32), Vec<u8>>) -> Option<u64> {
        if params.is_empty()
            || params.len() > 128
            || params.iter().any(|(&(kind, index), v)| {
                !matches!(kind, 1 | 2 | 3 | 5 | 11) || index > 128 || v.len() > 1024 * 1024
            })
            || params.values().map(Vec::len).sum::<usize>() > 4 * 1024 * 1024
        {
            return None;
        }
        // Only expose raw buffer-shaped parameters. DWORD-valued results require four bytes.
        if params
            .iter()
            .any(|(&(k, _), v)| matches!(k, 1 | 5 | 11) && v.len() != 4)
        {
            return None;
        }
        let mut t = self.messages202.lock().expect("guest messages");
        if t.live.len() >= 64 {
            return None;
        }
        t.next = t.next.checked_add(1)?;
        let id = 0x7fe2_0200_0000u64.checked_add(t.next)?;
        t.live.insert(id, params);
        Some(id)
    }
}
pub(super) fn register(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = s.clone();
    if r.binding("crypt32.dll", "CryptMsgGetParam").is_none() {
        r.register_with_status(
            "crypt32.dll",
            "CryptMsgGetParam",
            ServiceStatus::Partial,
            move |a, c, m| {
                let len = a.get(4, m).map_err(ExitReason::MemoryFault)?;
                if len == 0 {
                    return st.fail(c.gs_base, 87, 0);
                }
                m.check_write(len, 4).map_err(ExitReason::MemoryFault)?;
                let t = st.messages202.lock().expect("guest messages");
                let Some(msg) = t.live.get(&a.rcx) else {
                    return st.fail(c.gs_base, 6, 0);
                };
                let Some(data) = msg.get(&(a.rdx as u32, a.r8 as u32)) else {
                    return st.fail(c.gs_base, 0x80091004, 0);
                };
                let cap = if a.r9 == 0 {
                    0
                } else {
                    m.read_u32(len).map_err(ExitReason::MemoryFault)? as usize
                };
                if a.r9 != 0 && cap < data.len() {
                    m.write_u32(len, data.len() as u32)
                        .map_err(ExitReason::MemoryFault)?;
                    return st.fail(c.gs_base, 234, 0);
                }
                if a.r9 != 0 && !data.is_empty() {
                    m.check_write(a.r9, data.len())
                        .map_err(ExitReason::MemoryFault)?;
                    m.write_bytes(a.r9, data).map_err(ExitReason::MemoryFault)?;
                }
                m.write_u32(len, data.len() as u32)
                    .map_err(ExitReason::MemoryFault)?;
                Ok(1)
            },
        );
    }
    let st = s.clone();
    if r.binding("crypt32.dll", "CryptMsgClose").is_none() {
        r.register_with_status(
            "crypt32.dll",
            "CryptMsgClose",
            ServiceStatus::Partial,
            move |a, c, _| {
                if a.rcx == 0 {
                    return Ok(1);
                }
                if st
                    .messages202
                    .lock()
                    .expect("guest messages")
                    .live
                    .remove(&a.rcx)
                    .is_some()
                {
                    Ok(1)
                } else {
                    st.fail(c.gs_base, 6, 0)
                }
            },
        );
    }
}
