// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental XMem executable-export callback routing.
//! The Default imports never dispatch hooks. No title-specific addresses.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry};
use crate::memory::{GuestMemory, MemoryPermissions};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, atomic::Ordering};

const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const HOOK_NAME: &[u8] = b"__XMemAllocationHooks__\0";
const MAX_EXPORTS: u32 = 65536;
const MAX_LIVE: usize = 65536;

// Resolve only a data export in the mapped main image, not a forwarded export.
// Use relocated memory contents, never preferred-base pointers from disk.
fn export_slot(m: &GuestMemory) -> Result<Option<u64>, ExitReason> {
    let Some(image) = m.main_image else {
        return Ok(None);
    };
    let addr = |rva: u64, n: u64| -> Result<u64, ExitReason> {
        if rva.checked_add(n).is_none_or(|e| e > u64::from(image.size)) {
            return Err(LIMIT);
        }
        image.base.checked_add(rva).ok_or(LIMIT)
    };
    let u16_at = |rva| m.read_u16(addr(rva, 2)?).map_err(ExitReason::MemoryFault);
    let u32_at = |rva| m.read_u32(addr(rva, 4)?).map_err(ExitReason::MemoryFault);
    if u16_at(0)? != 0x5a4d {
        return Err(LIMIT);
    }
    let nt = u64::from(u32_at(0x3c)?);
    if u32_at(nt)? != 0x4550 || u16_at(nt + 24)? != 0x20b {
        return Err(LIMIT);
    }
    if u16_at(nt + 20)? < 120 || u32_at(nt + 24 + 108)? == 0 {
        return Ok(None);
    }
    let exp = u64::from(u32_at(nt + 24 + 112)?);
    let len = u64::from(u32_at(nt + 24 + 116)?);
    if exp == 0 || len == 0 {
        return Ok(None);
    }
    if len < 40 {
        return Err(LIMIT);
    }
    addr(exp, len)?;
    let funcs = u32_at(exp + 20)?;
    let names = u32_at(exp + 24)?;
    if funcs > MAX_EXPORTS || names > MAX_EXPORTS {
        return Err(LIMIT);
    }
    let ft = u64::from(u32_at(exp + 28)?);
    let nt = u64::from(u32_at(exp + 32)?);
    let ot = u64::from(u32_at(exp + 36)?);
    addr(ft, u64::from(funcs) * 4)?;
    addr(nt, u64::from(names) * 4)?;
    addr(ot, u64::from(names) * 2)?;
    for i in 0..u64::from(names) {
        let nr = u64::from(u32_at(nt + 4 * i)?);
        if addr(nr, HOOK_NAME.len() as u64).is_err() {
            continue;
        }
        let mut raw = [0u8; 24];
        let name = &mut raw[..HOOK_NAME.len()];
        if m.read_bytes(addr(nr, name.len() as u64)?, name).is_err() || name != HOOK_NAME {
            continue;
        }
        let ordinal = u32::from(u16_at(ot + 2 * i)?);
        if ordinal >= funcs {
            return Err(LIMIT);
        }
        let rva = u64::from(u32_at(ft + 4 * u64::from(ordinal))?);
        if rva == 0 || (exp..exp + len).contains(&rva) {
            return Err(LIMIT);
        }
        return addr(rva, 16).map(Some);
    }
    Ok(None)
}

pub(super) fn hooks(m: &GuestMemory) -> Result<Option<(u64, u64)>, ExitReason> {
    let Some(slot) = export_slot(m)? else {
        return Ok(None);
    };
    let alloc = m.read_u64(slot).map_err(ExitReason::MemoryFault)?;
    let free = m.read_u64(slot + 8).map_err(ExitReason::MemoryFault)?;
    match (alloc, free) {
        (0, 0) => Ok(None),
        (0, _) | (_, 0) => Err(LIMIT),
        _ => {
            m.fetch_instruction_byte(alloc)
                .map_err(ExitReason::MemoryFault)?;
            m.fetch_instruction_byte(free)
                .map_err(ExitReason::MemoryFault)?;
            Ok(Some((alloc, free)))
        }
    }
}

// Same bounded synthetic fallback allocation model as the old plain handler.
fn default_alloc(state: &ServicesState, m: &mut GuestMemory, size: u64) -> u64 {
    let Some(n) = usize::try_from(size)
        .ok()
        .and_then(|n| n.checked_add(4095))
        .map(|n| n & !4095)
        .filter(|n| *n != 0)
    else {
        return 0;
    };
    let Ok(base) = state
        .next_alloc_addr
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |at| {
            at.checked_add(n as u64)
        })
    else {
        return 0;
    };
    m.map_xmem_allocation(base, n, MemoryPermissions::READ_WRITE)
        .unwrap_or(0)
}

#[derive(Clone, Copy)]
struct Live {
    bytes: usize,
    free: u64,
}
#[derive(Default)]
struct State {
    live: BTreeMap<u64, Live>,
    busy: BTreeSet<u64>,
}
type Shared = Arc<Mutex<State>>;
#[derive(Clone, Copy)]
enum Action {
    Alloc { bytes: usize, free: u64 },
    Free { ptr: u64 },
}
struct Pending {
    shared: Shared,
    teb: u64,
    action: Action,
}
impl Drop for Pending {
    fn drop(&mut self) {
        if let Ok(mut s) = self.shared.lock() {
            s.busy.remove(&self.teb);
        }
    }
}
impl CallbackTask for Pending {
    fn resume(
        &mut self,
        value: u64,
        teb: u64,
        m: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if teb != self.teb {
            return Err(LIMIT);
        }
        let mut s = self.shared.lock().map_err(|_| LIMIT)?;
        match self.action {
            Action::Alloc { bytes, free } => {
                if value != 0 {
                    m.validate_access(value, bytes, "write")
                        .map_err(ExitReason::MemoryFault)?;
                    let end = value.checked_add(bytes as u64).ok_or(LIMIT)?;
                    if s.live.len() >= MAX_LIVE
                        || s.live
                            .iter()
                            .any(|(&p, v)| p < end && value < p.saturating_add(v.bytes as u64))
                    {
                        return Err(LIMIT);
                    }
                    s.live.insert(value, Live { bytes, free });
                }
                eprintln!("[CLXIV] XMemAlloc hook returned={value:#x} size={bytes:#x}");
                Ok(CallbackStep::Return(value))
            }
            Action::Free { ptr } => {
                s.live.remove(&ptr).ok_or(LIMIT)?;
                eprintln!("[CLXIV] XMemFree hook completed ptr={ptr:#x}");
                Ok(CallbackStep::Return(0))
            }
        }
    }
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    if std::env::var_os("XENORA_CLXIV_XMEM_HOOKS").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    assert!(registry.can_attach_phoenix_callback("xmem.dll", "XMemAlloc"));
    assert!(registry.can_attach_phoenix_callback("xmem.dll", "XMemFree"));
    eprintln!("[CLXIV] installed XMemAlloc/XMemFree export dispatch");
    let shared: Shared = Arc::default();
    let s = shared.clone();
    let host = state.clone();
    registry.attach_phoenix_callback("xmem.dll", "XMemAlloc", move |a, teb, m, _| {
        if a.rcx == 0 {
            return Ok(CallbackStart::Return(0));
        }
        let Some((entry, free)) = hooks(m)? else {
            return Ok(CallbackStart::Return(default_alloc(&host, m, a.rcx)));
        };
        let bytes = usize::try_from(a.rcx).map_err(|_| LIMIT)?;
        let mut st = s.lock().map_err(|_| LIMIT)?;
        if st.live.len() >= MAX_LIVE || !st.busy.insert(teb) {
            return Err(LIMIT);
        }
        eprintln!(
            "[CLXIV] XMemAlloc hook entry={entry:#x} size={:#x} attr={:#x} teb={teb:#x}",
            a.rcx, a.rdx
        );
        Ok(CallbackStart::Call {
            entry,
            args: [a.rcx, a.rdx, 0, 0],
            task: Box::new(Pending {
                shared: s.clone(),
                teb,
                action: Action::Alloc { bytes, free },
            }),
        })
    });
    registry.attach_phoenix_callback("xmem.dll", "XMemFree", move |a, teb, m, _| {
        let ptr = a.rcx;
        let mut st = shared.lock().map_err(|_| LIMIT)?;
        let Some(live) = st.live.get(&ptr).copied() else {
            // Direct Default allocations retain their original owner.
            return if m.release_xmem_allocation(ptr) {
                Ok(CallbackStart::Return(0))
            } else {
                Err(LIMIT)
            };
        };
        if !st.busy.insert(teb) {
            return Err(LIMIT);
        }
        eprintln!(
            "[CLXIV] XMemFree hook entry={:#x} ptr={ptr:#x} attr={:#x}",
            live.free, a.rdx
        );
        Ok(CallbackStart::Call {
            entry: live.free,
            args: [ptr, a.rdx, 0, 0],
            task: Box::new(Pending {
                shared: shared.clone(),
                teb,
                action: Action::Free { ptr },
            }),
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MainImage;
    fn image() -> GuestMemory {
        let mut m = GuestMemory::new();
        let base = 0x12340000;
        m.map_region_with_data(base, 4096, MemoryPermissions::READ_WRITE, &[0u8; 4096])
            .unwrap();
        m.main_image = Some(MainImage {
            base,
            size: 4096,
            entry_point: base + 0x500,
        });
        m.write_u16(base, 0x5a4d).unwrap();
        m.write_u32(base + 0x3c, 0x80).unwrap();
        m.write_u32(base + 0x80, 0x4550).unwrap();
        m.write_u16(base + 0x94, 240).unwrap();
        m.write_u16(base + 0x98, 0x20b).unwrap();
        m.write_u32(base + 0x98 + 108, 16).unwrap();
        m.write_u32(base + 0x98 + 112, 0x200).unwrap();
        m.write_u32(base + 0x98 + 116, 0x100).unwrap();
        for (off, val) in [(20, 1), (24, 1), (28, 0x240), (32, 0x244), (36, 0x248)] {
            m.write_u32(base + 0x200 + off, val).unwrap();
        }
        m.write_u32(base + 0x240, 0x400).unwrap();
        m.write_u32(base + 0x244, 0x260).unwrap();
        for (i, b) in HOOK_NAME.iter().enumerate() {
            m.write_u8(base + 0x260 + i as u64, *b).unwrap();
        }
        m
    }
    #[test]
    fn phoenix_clxiv_export_lookup() {
        let mut m = image();
        assert_eq!(export_slot(&m).unwrap(), Some(0x12340400));
        assert!(hooks(&m).unwrap().is_none());
        m.write_u64(0x12340400, 0x12340500).unwrap();
        assert!(hooks(&m).is_err());
    }
    #[test]
    fn phoenix_clxiv_reject_forwarder_and_bad_ordinal() {
        let mut m = image();
        m.write_u32(0x12340240, 0x280).unwrap();
        assert!(export_slot(&m).is_err());
        m.write_u32(0x12340240, 0x400).unwrap();
        m.write_u16(0x12340248, 1).unwrap();
        assert!(export_slot(&m).is_err());
    }
    #[test]
    fn phoenix_clxiv_callback_ownership() {
        let mut m = image();
        let shared: Shared = Arc::default();
        shared.lock().unwrap().busy.insert(1);
        let mut p = Pending {
            shared: shared.clone(),
            teb: 1,
            action: Action::Alloc {
                bytes: 64,
                free: 0x1000,
            },
        };
        assert!(matches!(
            p.resume(0x12340800, 1, &mut m).unwrap(),
            CallbackStep::Return(0x12340800)
        ));
        drop(p);
        assert!(!shared.lock().unwrap().busy.contains(&1));
        let mut f = Pending {
            shared: shared.clone(),
            teb: 1,
            action: Action::Free { ptr: 0x12340800 },
        };
        assert!(matches!(
            f.resume(0, 1, &mut m).unwrap(),
            CallbackStep::Return(0)
        ));
        assert!(shared.lock().unwrap().live.is_empty());
    }
}
