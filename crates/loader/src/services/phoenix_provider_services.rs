// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-local provisioned records, classic ETW capture and COM factory bridge.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::{GuestMemory, MemoryError};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
#[derive(Clone, Debug)]
pub struct ClassicTraceRecord {
    pub flags: u32,
    pub guid: [u8; 16],
    pub number: u16,
    pub payload: Vec<u8>,
    pub sequence: u64,
    pub timestamp: u64,
    pub process: u32,
    pub thread: u32,
}
#[derive(Default)]
struct TraceSession {
    capacity: usize,
    sequence: u64,
    records: VecDeque<ClassicTraceRecord>,
    enable_flags199: u32,
    enable_level199: u8,
}
type NsiKey = ([u8; 24], u32, Vec<u8>);
#[derive(Default)]
pub(super) struct Providers {
    traces: BTreeMap<u64, TraceSession>,
    nsi: BTreeMap<NsiKey, [Vec<u8>; 3]>,
    delay: BTreeMap<(String, String), u64>,
    factory: Option<u64>,
}
impl ServicesState {
    /// Explicit guest-local trace consumer. No fabricated logger handles.
    pub fn provision_classic_trace(&self, handle: u64, capacity: usize) -> bool {
        if handle == 0 || capacity == 0 || capacity > 256 {
            return false;
        }
        let mut p = self.phoenix_providers.lock().expect("guest providers");
        if p.traces.len() >= 16 || p.traces.contains_key(&handle) {
            return false;
        }
        p.traces.insert(
            handle,
            TraceSession {
                capacity,
                ..Default::default()
            },
        );
        true
    }
    pub fn drain_classic_trace(
        &self,
        handle: u64,
    ) -> Vec<(u32, [u8; 16], u16, Vec<u8>, u64, u64, u32, u32)> {
        let mut p = self.phoenix_providers.lock().expect("guest providers");
        p.traces
            .get_mut(&handle)
            .map(|s| {
                s.records
                    .drain(..)
                    .map(|r| {
                        (
                            r.flags,
                            r.guid,
                            r.number,
                            r.payload,
                            r.sequence,
                            r.timestamp,
                            r.process,
                            r.thread,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    /// Install a specific NSI table row, using its x64 NPI_MODULEID, table and key.
    /// The provider is responsible for the actual Windows record layout.
    pub fn provision_nsi_row(
        &self,
        module: [u8; 24],
        table: u32,
        key: &[u8],
        rw: &[u8],
        dynamic: &[u8],
        fixed: &[u8],
    ) -> bool {
        if u16::from_le_bytes([module[0], module[1]]) != 24
            || key.is_empty()
            || key.len() > 1024
            || [rw, dynamic, fixed].into_iter().any(|b| b.len() > 16384)
        {
            return false;
        }
        let mut p = self.phoenix_providers.lock().expect("guest providers");
        let k = (module, table, key.to_vec());
        if p.nsi.len() >= 128 && !p.nsi.contains_key(&k) {
            return false;
        }
        p.nsi
            .insert(k, [rw.to_vec(), dynamic.to_vec(), fixed.to_vec()]);
        true
    }
    /// The embedding runtime may install an executable guest fallback for an
    /// exact DLL/export pair. It must not point at a host function address.
    pub fn provision_delay_hook(&self, dll: &str, symbol: &str, entry: u64) -> bool {
        if dll.is_empty()
            || symbol.is_empty()
            || dll.len() > 259
            || symbol.len() > 259
            || entry == 0
        {
            return false;
        }
        let mut p = self.phoenix_providers.lock().expect("guest providers");
        let k = (dll.to_ascii_lowercase(), symbol.to_owned());
        if p.delay.len() >= 128 && !p.delay.contains_key(&k) {
            return false;
        }
        p.delay.insert(k, entry);
        true
    }
    pub(super) fn phoenix_delay_hook(&self, dll: &str, symbol: &str) -> Option<u64> {
        self.phoenix_providers
            .lock()
            .expect("guest providers")
            .delay
            .get(&(dll.to_ascii_lowercase(), symbol.to_owned()))
            .copied()
    }
    /// Install a genuine guest-side factory provider. The caller retains its
    /// lifetime, and the factory's own QueryInterface owns returned references.
    /// This is not a DXGI implementation or an adapter enumeration simulator.
    pub fn set_guest_dxgi_factory(&self, object: Option<u64>) {
        self.phoenix_providers
            .lock()
            .expect("guest providers")
            .factory = object.filter(|p| *p != 0);
    }
}
fn trace(
    st: &ServicesState,
    a: &Win64Args,
    teb: u64,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let flags = a.rdx as u32;
    // GUID, sequence, timestamp and system-info flags. Component-ID and
    // extensions are not modeled.
    if flags & !0x2b != 0 {
        return Ok(87);
    }
    if !st
        .phoenix_providers
        .lock()
        .expect("guest providers")
        .traces
        .contains_key(&a.rcx)
    {
        return Ok(6);
    }
    let mut guid = [0; 16];
    if flags & 2 != 0 {
        if a.r8 == 0 {
            return Ok(87);
        }
        m.read_bytes(a.r8, &mut guid).map_err(fault)?;
    }
    let mut payload = Vec::new();
    let mut terminated = false;
    for i in 0..64 {
        let ptr = a.get(4 + i * 2, m).map_err(fault)?;
        let len = a.get(5 + i * 2, m).map_err(fault)?;
        if ptr == 0 {
            if len != 0 {
                return Ok(87);
            }
            terminated = true;
            break;
        }
        if len > 8192 || len as usize > 8192 - payload.len() {
            return Ok(234);
        }
        let start = payload.len();
        payload.resize(start + len as usize, 0);
        m.read_bytes(ptr, &mut payload[start..]).map_err(fault)?;
    }
    if !terminated {
        return Ok(87);
    }
    let mut p = st.phoenix_providers.lock().expect("guest providers");
    let Some(session) = p.traces.get_mut(&a.rcx) else {
        return Ok(6);
    };
    if session.records.len() >= session.capacity {
        return Ok(8);
    }
    session.sequence = session.sequence.saturating_add(1);
    session.records.push_back(ClassicTraceRecord {
        flags,
        guid,
        number: a.r9 as u16,
        payload,
        sequence: if flags & 1 != 0 { session.sequence } else { 0 },
        timestamp: if flags & 8 != 0 {
            st.clock.performance_count()
        } else {
            0
        },
        process: if flags & 32 != 0 { st.process_id } else { 0 },
        thread: if flags & 32 != 0 {
            st.thread_id_of(teb)
        } else {
            0
        },
    });
    Ok(0)
}
fn nsi(st: &ServicesState, a: &Win64Args, m: &mut GuestMemory) -> Result<u64, ExitReason> {
    if a.rcx as u32 != 1 || a.rdx == 0 || a.r9 == 0 {
        return Ok(87);
    }
    let key_len = a.get(4, m).map_err(fault)? as u32 as usize;
    if key_len == 0 || key_len > 1024 {
        return Ok(87);
    }
    let mut module = [0; 24];
    m.read_bytes(a.rdx, &mut module).map_err(fault)?;
    if u16::from_le_bytes([module[0], module[1]]) != 24 {
        return Ok(87);
    }
    let mut key = vec![0; key_len];
    m.read_bytes(a.r9, &mut key).map_err(fault)?;
    let p = st.phoenix_providers.lock().expect("guest providers");
    let Some(row) = p.nsi.get(&(module, a.r8 as u32, key)) else {
        return Ok(1168);
    };
    let mut outputs = [(0u64, 0usize); 3];
    for i in 0..3 {
        let ptr = a.get(5 + i * 2, m).map_err(fault)?;
        let len = a.get(6 + i * 2, m).map_err(fault)? as u32 as usize;
        if len == 0 && ptr == 0 {
            continue;
        }
        if ptr == 0 || len != row[i].len() {
            return Ok(87);
        }
        m.check_write(ptr, len).map_err(fault)?;
        outputs[i] = (ptr, len);
    }
    for i in 0..3 {
        for j in 0..i {
            let (a, n) = outputs[i];
            let (b, k) = outputs[j];
            if n > 0 && k > 0 && a < b.saturating_add(k as u64) && b < a.saturating_add(n as u64) {
                return Ok(87);
            }
        }
    }
    for i in 0..3 {
        let (ptr, len) = outputs[i];
        if len > 0 {
            m.write_bytes(ptr, &row[i]).map_err(fault)?;
        }
    }
    Ok(0)
}
struct FactoryTask {
    out: u64,
}
impl CallbackTask for FactoryTask {
    fn resume(
        &mut self,
        result: u64,
        _: u64,
        m: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let hr = result as u32;
        if hr & 0x8000_0000 != 0 {
            m.write_u64(self.out, 0).map_err(fault)?;
        } else if m.read_u64(self.out).map_err(fault)? == 0 {
            return Err(LIMIT);
        }
        Ok(CallbackStep::Return(u64::from(hr)))
    }
}
pub(super) fn try_guest_dxgi_factory_start(
    state: &ServicesState,
    iid_addr: u64,
    out: u64,
    m: &mut GuestMemory,
) -> Result<Option<CallbackStart>, ExitReason> {
    let Some(object) = state
        .phoenix_providers
        .lock()
        .expect("guest providers")
        .factory
    else {
        return Ok(None);
    };
    let vtable = m.read_u64(object).map_err(fault)?;
    let entry = m.read_u64(vtable).map_err(fault)?;
    m.fetch_instruction_byte(entry).map_err(fault)?;
    Ok(Some(CallbackStart::Call {
        task: Box::new(FactoryTask { out }),
        entry,
        args: [object, iid_addr, out, 0],
    }))
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let st = Arc::clone(state);
    registry.register_with_status(
        "advapi32.dll",
        "TraceMessage",
        ServiceStatus::Partial,
        move |a, c, m| trace(&st, a, c.gs_base, m),
    );
    registry.alias(
        "api-ms-win-eventing-classicprovider-l1-1-0.dll",
        "advapi32.dll",
        "TraceMessage",
    );
    let st = Arc::clone(state);
    registry.register_with_status(
        "nsi.dll",
        "NsiGetAllParameters",
        ServiceStatus::Partial,
        move |a, _, m| nsi(&st, a, m),
    );
}

// PHOENIX 199: guest-local trace controller configuration.
impl ServicesState {
    pub fn configure_classic_trace199(&self, handle: u64, flags: u32, level: u8) -> bool {
        let mut p = self.phoenix_providers.lock().expect("guest providers");
        let Some(s) = p.traces.get_mut(&handle) else {
            return false;
        };
        s.enable_flags199 = flags;
        s.enable_level199 = level;
        true
    }
    pub(super) fn classic_trace_settings199(&self, handle: u64) -> Option<(u32, u8)> {
        self.phoenix_providers
            .lock()
            .expect("guest providers")
            .traces
            .get(&handle)
            .map(|s| (s.enable_flags199, s.enable_level199))
    }
}
