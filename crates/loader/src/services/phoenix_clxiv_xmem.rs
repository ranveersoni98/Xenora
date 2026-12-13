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

/// `XMemAlloc` attribute alignment: log2 in bits 24-28, with the
/// allocator-default 16-byte floor for codes below 4 (the reference
/// model's decode, also used by the plain handlers in registration.rs).
fn xmem_hook_alignment(attributes: u64) -> u64 {
    1u64 << ((attributes >> 24) & 0x1f).max(4)
}

/// Same bounded synthetic fallback allocation model as the old plain
/// handler, plus the attribute placement the plain handlers honour:
/// alignment above one page goes through the aligned arena search and
/// bit 33 places the block below 4 GiB. Every failure returns null
/// (0), never a trap, so the guest sees an allocation failure it can
/// handle.
fn default_alloc(state: &ServicesState, m: &mut GuestMemory, size: u64, attributes: u64) -> u64 {
    let Some(n) = usize::try_from(size)
        .ok()
        .and_then(|n| n.checked_add(4095))
        .map(|n| n & !4095)
        .filter(|n| *n != 0)
    else {
        return 0;
    };
    if attributes & (1 << 33) != 0 {
        let Ok(base) = m.find_free_span(
            n as u64,
            0x1_0000,
            0x1_0000_0000,
            xmem_hook_alignment(attributes),
        ) else {
            return 0;
        };
        return m
            .map_xmem_allocation(base, n, MemoryPermissions::READ_WRITE)
            .unwrap_or(0);
    }
    if xmem_hook_alignment(attributes) > 4096 {
        return m
            .map_xmem_allocation_aligned(
                n,
                MemoryPermissions::READ_WRITE,
                xmem_hook_alignment(attributes),
            )
            .unwrap_or(0);
    }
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
            // A resume on the wrong thread is Xenora bookkeeping gone
            // wrong, not a guest fault: an allocation answers null and a
            // free answers the void success value.
            eprintln!(
                "[CLXIV] XMem hook resume teb mismatch wanted={:#x} got={teb:#x}; returning null",
                self.teb
            );
            return Ok(CallbackStep::Return(0));
        }
        // A poisoned bookkeeping lock or a hook result Xenora cannot
        // record is an allocation failure the guest must see as null,
        // not a trap of its thread. The same applies to a void free of
        // an untracked pointer: the guest hook already ran, so only
        // Xenora's bookkeeping missed it.
        let Ok(mut s) = self.shared.lock() else {
            return Ok(CallbackStep::Return(0));
        };
        match self.action {
            Action::Alloc { bytes, free } => {
                if value != 0 {
                    let rejected = value
                        .checked_add(bytes as u64)
                        .map(|end| {
                            m.validate_access(value, bytes, "write").is_err()
                                || s.live.len() >= MAX_LIVE
                                || s.live.iter().any(|(&p, v)| {
                                    p < end && value < p.saturating_add(v.bytes as u64)
                                })
                        })
                        .unwrap_or(true);
                    if rejected {
                        eprintln!(
                            "[CLXIV] XMemAlloc hook result unusable value={value:#x} size={bytes:#x}; returning null"
                        );
                        return Ok(CallbackStep::Return(0));
                    }
                    s.live.insert(value, Live { bytes, free });
                }
                eprintln!("[CLXIV] XMemAlloc hook returned={value:#x} size={bytes:#x}");
                Ok(CallbackStep::Return(value))
            }
            Action::Free { ptr } => {
                if s.live.remove(&ptr).is_some() {
                    eprintln!("[CLXIV] XMemFree hook completed ptr={ptr:#x}");
                } else {
                    eprintln!("[CLXIV] XMemFree hook untracked ptr={ptr:#x} ignored");
                }
                Ok(CallbackStep::Return(0))
            }
        }
    }
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    if std::env::var_os("XENORA_CLXIV_XMEM_HOOKS").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    if !registry.can_attach_phoenix_callback("xmem.dll", "XMemAlloc")
        || !registry.can_attach_phoenix_callback("xmem.dll", "XMemFree")
    {
        eprintln!("[CLXIV] XMemAlloc/XMemFree plain handlers missing; hook dispatch not installed");
        return;
    }
    eprintln!("[CLXIV] installed XMemAlloc/XMemFree export dispatch");
    let shared: Shared = Arc::default();
    let s = shared.clone();
    let host = state.clone();
    registry.attach_phoenix_callback("xmem.dll", "XMemAlloc", move |a, teb, m, _| {
        if a.rcx == 0 {
            return Ok(CallbackStart::Return(0));
        }
        // A malformed or half-filled hook table (bad export directory, a
        // single null hook pointer, a hook outside executable memory) must
        // not trap a heavy allocation loop: fall back to the default
        // allocator, which itself answers null on failure.
        let hook_pair = match hooks(m) {
            Ok(pair) => pair,
            Err(error) => {
                eprintln!(
                    "[CLXIV] XMemAlloc hooks unusable error={error:?}; using default allocator"
                );
                None
            }
        };
        let Some((entry, free)) = hook_pair else {
            return Ok(CallbackStart::Return(default_alloc(&host, m, a.rcx, a.rdx)));
        };
        // Allocation failures (unrepresentable size, full live table, a
        // callback already pending on this thread, a poisoned lock)
        // return null rather than trapping the guest thread.
        let Ok(bytes) = usize::try_from(a.rcx) else {
            return Ok(CallbackStart::Return(0));
        };
        let Ok(mut st) = s.lock() else {
            return Ok(CallbackStart::Return(0));
        };
        if st.live.len() >= MAX_LIVE || !st.busy.insert(teb) {
            eprintln!(
                "[CLXIV] XMemAlloc hook unavailable size={:#x} attr={:#x}; returning null",
                a.rcx, a.rdx
            );
            return Ok(CallbackStart::Return(0));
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
        // Freeing null is a no-op, as in the reference model.
        if ptr == 0 {
            return Ok(CallbackStart::Return(0));
        }
        let Ok(mut st) = shared.lock() else {
            return Ok(CallbackStart::Return(0));
        };
        let Some(live) = st.live.get(&ptr).copied() else {
            // Direct Default allocations retain their original owner.
            // A pointer neither table owns is ignored (void return)
            // instead of trapping the guest thread.
            if m.release_xmem_allocation(ptr) {
                return Ok(CallbackStart::Return(0));
            }
            eprintln!("[CLXIV] XMemFree untracked ptr={ptr:#x} ignored");
            return Ok(CallbackStart::Return(0));
        };
        if !st.busy.insert(teb) {
            eprintln!("[CLXIV] XMemFree hook busy ptr={ptr:#x} ignored");
            return Ok(CallbackStart::Return(0));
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

    #[test]
    fn phoenix_clxiv_hook_alignment_decodes_like_reference() {
        assert_eq!(xmem_hook_alignment(0), 16);
        assert_eq!(xmem_hook_alignment(4 << 24), 16);
        assert_eq!(xmem_hook_alignment(12 << 24), 4096);
        assert_eq!(xmem_hook_alignment(16 << 24), 65_536);
        assert_eq!(xmem_hook_alignment(21 << 24), 2 * 1024 * 1024);
        // Object-type and 32-bit fields do not leak into alignment.
        assert_eq!(xmem_hook_alignment((7 << 29) | (1 << 33)), 16);
    }

    #[test]
    fn phoenix_clxiv_default_alloc_honours_alignment_and_32bit() {
        let state = Arc::new(ServicesState::new(Arc::new(
            crate::services::MockClock::new(0),
        )));
        let mut m = GuestMemory::new();
        assert_eq!(default_alloc(&state, &mut m, 0, 0), 0);
        assert_eq!(default_alloc(&state, &mut m, u64::MAX, 0), 0);
        let aligned = default_alloc(&state, &mut m, 0x1000, 16 << 24);
        assert!(aligned != 0 && aligned % 65_536 == 0, "{aligned:#x}");
        let low = default_alloc(&state, &mut m, 0x1000, (16 << 24) | (1 << 33));
        assert!(
            low >= 0x1_0000 && low < 0x1_0000_0000 && low % 65_536 == 0,
            "{low:#x}"
        );
        // Default alignment keeps the sequential bump placement.
        assert_eq!(default_alloc(&state, &mut m, 0x1000, 0), 0x2_0000_0000);
    }

    #[test]
    fn phoenix_clxiv_default_alloc_failure_shapes_return_null() {
        let state = Arc::new(ServicesState::new(Arc::new(
            crate::services::MockClock::new(0),
        )));
        let mut m = GuestMemory::new();
        // Unaffordable sizes fail closed as null on every placement path.
        assert_eq!(default_alloc(&state, &mut m, 1 << 62, 0), 0);
        assert_eq!(default_alloc(&state, &mut m, 1 << 62, 16 << 24), 0);
        assert_eq!(default_alloc(&state, &mut m, 1 << 62, 1 << 33), 0);
        // The maximum alignment code (2 GiB) either places a correctly
        // aligned block or fails as null; it never traps.
        for attr in [31 << 24, (31 << 24) | (1 << 33)] {
            let placed = default_alloc(&state, &mut m, 0x1000, attr);
            assert!(
                placed == 0 || placed % (1 << 31) == 0,
                "attr={attr:#x} placed={placed:#x}"
            );
            if attr & (1 << 33) != 0 && placed != 0 {
                assert!(placed < 0x1_0000_0000, "{placed:#x}");
            }
        }
    }

    #[test]
    fn phoenix_clxiv_resume_on_wrong_teb_returns_null_not_a_trap() {
        let mut m = image();
        let shared: Shared = Arc::default();
        let mut alloc = Pending {
            shared: shared.clone(),
            teb: 7,
            action: Action::Alloc {
                bytes: 64,
                free: 0x1000,
            },
        };
        assert!(matches!(
            alloc.resume(0x12340800, 9, &mut m).unwrap(),
            CallbackStep::Return(0)
        ));
        assert!(shared.lock().unwrap().live.is_empty());
        let mut free = Pending {
            shared: shared.clone(),
            teb: 7,
            action: Action::Free { ptr: 0x12340800 },
        };
        assert!(matches!(
            free.resume(0, 9, &mut m).unwrap(),
            CallbackStep::Return(0)
        ));
    }

    #[test]
    fn phoenix_clxiv_hook_failures_return_null_instead_of_trapping() {
        let mut m = image();
        let shared: Shared = Arc::default();
        shared.lock().unwrap().live.insert(
            0x12340800,
            Live {
                bytes: 4096,
                free: 0x1000,
            },
        );
        // A hook result overlapping a live block is an allocation
        // failure (null), not a guest trap; the live table is unchanged.
        let mut overlap = Pending {
            shared: shared.clone(),
            teb: 7,
            action: Action::Alloc {
                bytes: 64,
                free: 0x1000,
            },
        };
        assert!(matches!(
            overlap.resume(0x12340800, 7, &mut m).unwrap(),
            CallbackStep::Return(0)
        ));
        assert_eq!(shared.lock().unwrap().live.len(), 1);
        // A hook result outside guest memory is likewise null.
        let mut bogus = Pending {
            shared: shared.clone(),
            teb: 7,
            action: Action::Alloc {
                bytes: 64,
                free: 0x1000,
            },
        };
        assert!(matches!(
            bogus.resume(0x7777_0000, 7, &mut m).unwrap(),
            CallbackStep::Return(0)
        ));
        // Freeing an untracked pointer through the hook bookkeeping is
        // a tolerated void no-op, and the live block survives it.
        let mut untracked = Pending {
            shared: shared.clone(),
            teb: 7,
            action: Action::Free { ptr: 0x12340900 },
        };
        assert!(matches!(
            untracked.resume(0, 7, &mut m).unwrap(),
            CallbackStep::Return(0)
        ));
        assert_eq!(shared.lock().unwrap().live.len(), 1);
    }
}
