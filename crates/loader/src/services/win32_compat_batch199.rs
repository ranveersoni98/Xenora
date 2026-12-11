// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-local COM cancellation, SID construction and RPC exception classification.
use super::ServicesState;
use crate::{
    cpu::ExitReason,
    imports::{ImportRegistry, ServiceStatus},
    memory::MemoryError,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
const COM: &str = "api-ms-win-core-com-l1-1-0.dll";
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
pub(super) fn register(r: &mut ImportRegistry, state: &Arc<ServicesState>) {
    macro_rules! bind {
        ($m:expr,$n:expr,$f:expr) => {
            if r.binding($m, $n).is_none() {
                r.register_with_status($m, $n, ServiceStatus::Partial, $f);
            }
        };
    }
    let st = Arc::clone(state);
    bind!("ntdll.dll", "RtlDllShutdownInProgress", move |_, _, _| Ok(
        u64::from(st.process_shutdown_started())
    ));
    bind!("rpcrt4.dll", "I_RpcExceptionFilter", |a, _, _| Ok(
        if matches!(
            a.rcx as u32,
            0xc0000005
                | 0xc0000194
                | 0xc00000aa
                | 0x80000002
                | 0xc0000096
                | 0xc000001d
                | 0x80000003
                | 0xc00000fd
                | 0xc0000235
                | 0xc0000006
                | 0xc0000420
                | 0xc0000409
                | 0x80000001
                | 0xc00002c9
        ) {
            0
        } else {
            1
        }
    ));
    // Build a SID, not a security token: never grant rights or consult host accounts.
    let st = Arc::clone(state);
    bind!(
        "api-ms-win-security-base-l1-1-0.dll",
        "CreateWellKnownSid",
        move |a, c, m| {
            let sid = match a.rcx as u32 {
                0 => vec![1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], // Null
                1 => vec![1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0], // World
                2 => vec![1, 1, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0], // Local
                3 => vec![1, 1, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0], // Creator owner
                4 => vec![1, 1, 0, 0, 0, 0, 0, 3, 1, 0, 0, 0], // Creator group
                k @ (8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 18 | 19 | 20 | 22 | 23
                | 24 | 25) => {
                    let rid: u32 = match k {
                        8 => 1,
                        9 => 2,
                        10 => 3,
                        11 => 4,
                        12 => 6,
                        13 => 7,
                        14 => 8,
                        15 => 9,
                        16 => 10,
                        17 => 11,
                        18 => 12,
                        19 => 13,
                        20 => 14,
                        22 => 18,
                        23 => 19,
                        24 => 20,
                        25 => 32,
                        _ => unreachable!(),
                    };
                    let mut v = vec![1, 1, 0, 0, 0, 0, 0, 5];
                    v.extend(rid.to_le_bytes());
                    v
                }
                k @ 26..=30 => {
                    let rid: u32 = 544 + (k - 26);
                    let mut v = vec![1, 2, 0, 0, 0, 0, 0, 5];
                    v.extend(32u32.to_le_bytes());
                    v.extend(rid.to_le_bytes());
                    v
                }
                _ => return st.fail(c.gs_base, 87, 0),
            };
            if a.rdx != 0 || a.r9 == 0 || !m.can_write(a.r9, 4) {
                return st.fail(c.gs_base, 87, 0);
            }
            let cap = m.read_u32(a.r9).map_err(fault)? as usize;
            if a.r8 == 0 || cap < sid.len() {
                m.write_u32(a.r9, sid.len() as u32).map_err(fault)?;
                return st.fail(c.gs_base, 122, 0);
            }
            m.check_write(a.r8, sid.len()).map_err(fault)?;
            m.write_bytes(a.r8, &sid).map_err(fault)?;
            m.write_u32(a.r9, sid.len() as u32).map_err(fault)?;
            Ok(1)
        }
    );
    // Cancellation configuration is apartment-membership scoped. No outbound
    // DCOM transport exists, so CoCancelCall cannot report a cancellation.
    let counts = Arc::new(Mutex::new(BTreeMap::<(u64, u64), u32>::new()));
    let t = Arc::clone(&counts);
    let st = Arc::clone(state);
    bind!(COM, "CoEnableCallCancellation", move |a, c, _| {
        if a.rcx != 0 {
            return Ok(0x80070057);
        }
        let Some((_, id)) = st.com.lock().expect("COM").membership(c.gs_base) else {
            return Ok(0x800401f0);
        };
        let mut t = t.lock().expect("cancellation");
        t.retain(|(teb, member), _| *teb != c.gs_base || *member == id);
        let n = t.entry((c.gs_base, id)).or_default();
        let Some(next) = n.checked_add(1) else {
            return Ok(0x8007000e);
        };
        *n = next;
        Ok(0)
    });
    let t = Arc::clone(&counts);
    let st = Arc::clone(state);
    bind!(COM, "CoDisableCallCancellation", move |a, c, _| {
        if a.rcx != 0 {
            return Ok(0x80070057);
        }
        let Some((_, id)) = st.com.lock().expect("COM").membership(c.gs_base) else {
            return Ok(0x800401f0);
        };
        let mut t = t.lock().expect("cancellation");
        let key = (c.gs_base, id);
        let Some(n) = t.get_mut(&key) else {
            return Ok(0x80010140);
        };
        *n -= 1;
        if *n == 0 {
            t.remove(&key);
        }
        Ok(0)
    });
    let t = Arc::clone(&counts);
    let st = Arc::clone(state);
    bind!(COM, "CoCancelCall", move |a, c, _| {
        if a.rcx as u32 != 0 && a.rcx as u32 != st.thread_id_of(c.gs_base) {
            return Ok(0x80004002);
        }
        let Some((_, id)) = st.com.lock().expect("COM").membership(c.gs_base) else {
            return Ok(0x800401f0);
        };
        if !t
            .lock()
            .expect("cancellation")
            .contains_key(&(c.gs_base, id))
        {
            return Ok(0x80010140);
        }
        Ok(0x80004002)
    });
}
