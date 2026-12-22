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

/// XMem hook diagnostics are opt-in: `XENORA_CLXIV_XMEM_TRACE` (any value
/// except `0`) enables them. Unset keeps the CLI's stderr free of loader
/// traces, while `XENORA_CLXIV_XMEM_HOOKS` alone only decides whether the
/// hook dispatch is installed.
macro_rules! xmem_trace {
    ($($arg:tt)*) => {
        if trace_enabled() {
            eprintln!($($arg)*);
        }
    };
}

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
            xmem_trace!(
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
                        xmem_trace!(
                            "[CLXIV] XMemAlloc hook result unusable value={value:#x} size={bytes:#x}; returning null"
                        );
                        return Ok(CallbackStep::Return(0));
                    }
                    s.live.insert(value, Live { bytes, free });
                }
                xmem_trace!("[CLXIV] XMemAlloc hook returned={value:#x} size={bytes:#x}");
                Ok(CallbackStep::Return(value))
            }
            Action::Free { ptr } => {
                if s.live.remove(&ptr).is_some() {
                    xmem_trace!("[CLXIV] XMemFree hook completed ptr={ptr:#x}");
                } else {
                    xmem_trace!("[CLXIV] XMemFree hook untracked ptr={ptr:#x} ignored");
                }
                Ok(CallbackStep::Return(0))
            }
        }
    }
}

/// Title-hook dispatch installs by default, matching the reference
/// clones (native-victory-macos, the GDK reference-neonframes), which dispatch
/// through `__XMemAllocationHooks__` unconditionally and fall back to
/// their default allocator when the table is absent. Existing run
/// scripts set `XENORA_CLXIV_XMEM_HOOKS=1`; that value stays accepted.
/// Only the explicit opt-out `=0` disables installation, leaving the
/// plain `XMemAlloc`/`XMemFree` handlers in charge.
fn hooks_enabled(value: Option<&std::ffi::OsStr>) -> bool {
    value != Some(std::ffi::OsStr::new("0"))
}

/// Trace flag decoding: any present value except exactly `0` enables it.
fn trace_enabled_value(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value != std::ffi::OsStr::new("0"))
}

fn trace_enabled() -> bool {
    // Under test the flag is read fresh so a test can set and clear it; in
    // the dispatch path it is cached after the first probe.
    #[cfg(test)]
    {
        trace_enabled_value(std::env::var_os("XENORA_CLXIV_XMEM_TRACE").as_deref())
    }
    #[cfg(not(test))]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            trace_enabled_value(std::env::var_os("XENORA_CLXIV_XMEM_TRACE").as_deref())
        })
    }
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    if !hooks_enabled(std::env::var_os("XENORA_CLXIV_XMEM_HOOKS").as_deref()) {
        xmem_trace!(
            "[CLXIV] XMemAlloc/XMemFree hook dispatch disabled by XENORA_CLXIV_XMEM_HOOKS=0"
        );
        return;
    }
    if !registry.can_attach_phoenix_callback("xmem.dll", "XMemAlloc")
        || !registry.can_attach_phoenix_callback("xmem.dll", "XMemFree")
    {
        xmem_trace!(
            "[CLXIV] XMemAlloc/XMemFree plain handlers missing; hook dispatch not installed"
        );
        return;
    }
    xmem_trace!("[CLXIV] installed XMemAlloc/XMemFree export dispatch");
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
                xmem_trace!(
                    "[CLXIV] XMemAlloc hooks unusable error={error:?}; using default allocator"
                );
                None
            }
        };
        let Some((entry, free)) = hook_pair else {
            return Ok(CallbackStart::Return(default_alloc(&host, m, a.rcx, a.rdx)));
        };
        // Unrepresentable sizes return null. A full live table, a hook
        // callback already pending on this thread (a re-entrant call
        // from inside the title hook itself, e.g. arena growth), or a
        // poisoned bookkeeping lock fall back to the default allocator
        // instead of returning null: the reference model (`XMemAlloc`
        // in the native clones) answers through the hook when one is
        // installed and through the system allocator otherwise, never
        // null for an ordinary size, and a null here makes the title
        // arena report exhaustion for a block the system allocator
        // could have supplied.
        let Ok(bytes) = usize::try_from(a.rcx) else {
            return Ok(CallbackStart::Return(0));
        };
        let hook_busy = match s.lock() {
            Ok(mut st) => {
                if st.live.len() >= MAX_LIVE || st.busy.contains(&teb) {
                    true
                } else {
                    st.busy.insert(teb);
                    false
                }
            }
            Err(_) => true,
        };
        if hook_busy {
            xmem_trace!(
                "[CLXIV] XMemAlloc hook unavailable size={:#x} attr={:#x}; using default allocator",
                a.rcx,
                a.rdx
            );
            return Ok(CallbackStart::Return(default_alloc(&host, m, a.rcx, a.rdx)));
        }
        xmem_trace!(
            "[CLXIV] XMemAlloc hook entry={entry:#x} size={:#x} attr={:#x} teb={teb:#x}",
            a.rcx,
            a.rdx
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
            xmem_trace!("[CLXIV] XMemFree untracked ptr={ptr:#x} ignored");
            return Ok(CallbackStart::Return(0));
        };
        if !st.busy.insert(teb) {
            // Re-entrant free from inside a pending hook callback on
            // this thread: the hook cannot be nested, so the title
            // arena keeps the block, but Xenora's tracking entry is
            // dropped. Keeping it would make a later hook allocation
            // that legitimately reuses the address look like an
            // overlap and be rejected with null.
            st.live.remove(&ptr);
            xmem_trace!("[CLXIV] XMemFree hook busy ptr={ptr:#x} tracking dropped");
            return Ok(CallbackStart::Return(0));
        }
        xmem_trace!(
            "[CLXIV] XMemFree hook entry={:#x} ptr={ptr:#x} attr={:#x}",
            live.free,
            a.rdx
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
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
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

    #[test]
    fn phoenix_clxiv_hooks_enabled_by_default_with_zero_opt_out() {
        // Unset installs dispatch (the reference-clone behaviour), the
        // value existing run scripts set keeps installing, and only the
        // explicit opt-out disables it.
        assert!(hooks_enabled(None));
        assert!(hooks_enabled(Some(std::ffi::OsStr::new("1"))));
        assert!(!hooks_enabled(Some(std::ffi::OsStr::new("0"))));
    }

    #[test]
    fn phoenix_clxiv_trace_is_opt_in() {
        // Diagnostics stay off unless a trace value other than `0` is set.
        assert!(!trace_enabled_value(None));
        assert!(!trace_enabled_value(Some(std::ffi::OsStr::new("0"))));
        assert!(trace_enabled_value(Some(std::ffi::OsStr::new("1"))));
        assert!(trace_enabled_value(Some(std::ffi::OsStr::new("xmem"))));
    }

    #[test]
    fn phoenix_clxiv_register_keeps_stderr_empty_by_default() {
        // Installing the hook dispatch is a normal path, not a diagnostic:
        // with no trace switch set it must not write to the CLI's stderr.
        let _guard = env_lock();
        let hooks = set_env("XENORA_CLXIV_XMEM_HOOKS", None);
        let trace = set_env("XENORA_CLXIV_XMEM_TRACE", None);
        let (mut registry, state) = plain_xmem_registry();
        let stderr = capture_stderr(|| register(&mut registry, &state));
        restore_env("XENORA_CLXIV_XMEM_TRACE", trace);
        restore_env("XENORA_CLXIV_XMEM_HOOKS", hooks);
        assert_eq!(stderr, "", "default XMem hook registration wrote stderr");
        // Silent does not mean skipped: both callbacks are installed.
        assert!(!registry.can_attach_phoenix_callback("xmem.dll", "XMemAlloc"));
        assert!(!registry.can_attach_phoenix_callback("xmem.dll", "XMemFree"));
    }

    /// Serialize the tests that set XMem environment variables or redirect
    /// stderr: cargo runs tests on several threads in one process, and a
    /// leaked value or an interleaved write would flip another test's
    /// observation. The previous value is restored before the guard drops.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_env(name: &str, value: Option<&str>) -> Option<std::ffi::OsString> {
        let previous = std::env::var_os(name);
        match value {
            Some(v) => unsafe { std::env::set_var(name, v) },
            None => unsafe { std::env::remove_var(name) },
        }
        previous
    }

    fn restore_env(name: &str, previous: Option<std::ffi::OsString>) {
        match previous {
            Some(v) => unsafe { std::env::set_var(name, v) },
            None => unsafe { std::env::remove_var(name) },
        }
    }

    fn with_xmem_hooks_env<T>(value: Option<&str>, body: impl FnOnce() -> T) -> T {
        let _guard = env_lock();
        let previous = set_env("XENORA_CLXIV_XMEM_HOOKS", value);
        let out = body();
        restore_env("XENORA_CLXIV_XMEM_HOOKS", previous);
        out
    }

    /// Run `body` with file descriptor 2 redirected into a temporary file and
    /// return everything it wrote to stderr. Callers hold [`env_lock`] so no
    /// other test writes while the descriptor is redirected.
    fn capture_stderr(body: impl FnOnce()) -> String {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "xenora-clxiv-stderr-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let saved = unsafe { libc::dup(2) };
        assert!(saved >= 0, "dup of stderr failed");
        assert_eq!(unsafe { libc::dup2(file.as_raw_fd(), 2) }, 2);
        body();
        assert_eq!(unsafe { libc::dup2(saved, 2) }, 2);
        unsafe { libc::close(saved) };
        drop(file);
        let mut out = String::new();
        std::fs::File::open(&path)
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let _ = std::fs::remove_file(&path);
        out
    }

    fn plain_xmem_registry() -> (ImportRegistry, Arc<ServicesState>) {
        let state = Arc::new(ServicesState::new(Arc::new(
            crate::services::MockClock::new(0),
        )));
        let mut registry = ImportRegistry::new();
        registry.register("xmem.dll", "XMemAlloc", |_, _, _| Ok(0));
        registry.register("xmem.dll", "XMemFree", |_, _, _| Ok(0));
        (registry, state)
    }

    fn try_register(value: Option<&str>) -> ImportRegistry {
        let (mut registry, state) = plain_xmem_registry();
        with_xmem_hooks_env(value, || register(&mut registry, &state));
        registry
    }

    #[test]
    fn phoenix_clxiv_register_installs_by_default_unless_opted_out() {
        // Unset: both plain handlers gain the hook callback.
        let registry = try_register(None);
        assert!(!registry.can_attach_phoenix_callback("xmem.dll", "XMemAlloc"));
        assert!(!registry.can_attach_phoenix_callback("xmem.dll", "XMemFree"));
        // `=1` (existing run scripts) still installs.
        let registry = try_register(Some("1"));
        assert!(!registry.can_attach_phoenix_callback("xmem.dll", "XMemAlloc"));
        assert!(!registry.can_attach_phoenix_callback("xmem.dll", "XMemFree"));
        // `=0`: nothing installs; both plain handlers stay attachable.
        let registry = try_register(Some("0"));
        assert!(registry.can_attach_phoenix_callback("xmem.dll", "XMemAlloc"));
        assert!(registry.can_attach_phoenix_callback("xmem.dll", "XMemFree"));
    }

    #[test]
    fn phoenix_clxiv_default_install_dispatches_through_title_hooks() {
        let registry = try_register(None);
        let mut m = image();
        // Executable page holding the two title hook routines.
        m.map_region_with_data(
            0x1234_5000,
            4096,
            MemoryPermissions::READ_EXECUTE,
            &[0u8; 4096],
        )
        .unwrap();
        m.write_u64(0x1234_0400, 0x1234_5000).unwrap();
        m.write_u64(0x1234_0408, 0x1234_5010).unwrap();
        let args = Win64Args {
            rcx: 0x100,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        let start = registry
            .start_callback_task(
                "xmem.dll",
                &ImportName::Name("XMemAlloc".into()),
                &args,
                7,
                &mut m,
                0,
            )
            .unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args: call_args,
        } = start
        else {
            panic!("expected a call into the title alloc hook");
        };
        assert_eq!(entry, 0x1234_5000);
        assert_eq!(call_args, [0x100, 0, 0, 0]);
        // The hook returns a writable block inside the mapped image page;
        // resume records it as hook-owned, so its free dispatches to the
        // title's free hook rather than the plain fallback.
        assert!(matches!(
            task.resume(0x1234_0800, 7, &mut m).unwrap(),
            CallbackStep::Return(0x1234_0800)
        ));
        // Dispatch drops the completed task (clearing its busy flag)
        // before the guest runs again; mirror that before the free.
        drop(task);
        let free_args = Win64Args {
            rcx: 0x1234_0800,
            ..args
        };
        let start = registry
            .start_callback_task(
                "xmem.dll",
                &ImportName::Name("XMemFree".into()),
                &free_args,
                7,
                &mut m,
                0,
            )
            .unwrap();
        assert!(matches!(
            start,
            CallbackStart::Call {
                entry: 0x1234_5010,
                args: [0x1234_0800, 0, 0, 0],
                ..
            }
        ));
    }

    #[test]
    fn phoenix_clxiv_missing_or_broken_hook_table_falls_back_to_default_alloc() {
        let registry = try_register(None);
        let args = Win64Args {
            rcx: 0x1000,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        // Missing table (zeroed hook slot): the default allocator answers
        // with a mapped block instead of trapping or calling guest code.
        let mut m = image();
        let start = registry
            .start_callback_task(
                "xmem.dll",
                &ImportName::Name("XMemAlloc".into()),
                &args,
                7,
                &mut m,
                0,
            )
            .unwrap();
        let CallbackStart::Return(ptr) = start else {
            panic!("missing hook table must fall back, not call guest code");
        };
        assert!(
            ptr != 0 && m.validate_access(ptr, 0x1000, "write").is_ok(),
            "{ptr:#x}"
        );
        // Freeing that fallback block through the installed dispatch
        // releases it via the plain path and answers the void success.
        let free_args = Win64Args { rcx: ptr, ..args };
        assert!(matches!(
            registry
                .start_callback_task(
                    "xmem.dll",
                    &ImportName::Name("XMemFree".into()),
                    &free_args,
                    7,
                    &mut m,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
        // Broken table (alloc pointer set, free pointer null): same
        // null-safe fallback to the default allocator, never a trap.
        let mut m = image();
        m.write_u64(0x1234_0400, 0x1234_5000).unwrap();
        let start = registry
            .start_callback_task(
                "xmem.dll",
                &ImportName::Name("XMemAlloc".into()),
                &args,
                7,
                &mut m,
                0,
            )
            .unwrap();
        assert!(matches!(start, CallbackStart::Return(ptr) if ptr != 0));
    }

    #[test]
    fn phoenix_clxiv_reentrant_alloc_falls_back_to_default_allocator() {
        // A second XMemAlloc on a thread whose hook callback is still
        // pending (the title hook growing its arena through the import)
        // must be answered by the default allocator, not null: the
        // reference model never returns null for an ordinary size.
        let registry = try_register(None);
        let mut m = image();
        m.map_region_with_data(
            0x1234_5000,
            4096,
            MemoryPermissions::READ_EXECUTE,
            &[0u8; 4096],
        )
        .unwrap();
        m.write_u64(0x1234_0400, 0x1234_5000).unwrap();
        m.write_u64(0x1234_0408, 0x1234_5010).unwrap();
        let args = Win64Args {
            rcx: 0x100,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        let first = registry
            .start_callback_task(
                "xmem.dll",
                &ImportName::Name("XMemAlloc".into()),
                &args,
                7,
                &mut m,
                0,
            )
            .unwrap();
        let CallbackStart::Call { mut task, .. } = first else {
            panic!("expected the first alloc to dispatch to the title hook");
        };
        // The first callback is still pending, so this thread is busy.
        let second = registry
            .start_callback_task(
                "xmem.dll",
                &ImportName::Name("XMemAlloc".into()),
                &args,
                7,
                &mut m,
                0,
            )
            .unwrap();
        assert!(
            matches!(second, CallbackStart::Return(ptr) if ptr != 0),
            "re-entrant alloc must fall back to a default block, not null"
        );
        drop(task);
    }

    #[test]
    fn phoenix_clxiv_busy_free_drops_tracking() {
        // A free arriving while the same thread's hook callback is
        // pending cannot nest the hook; the tracking entry is dropped
        // so a later hook allocation reusing the address is not
        // rejected as an overlap.
        let registry = try_register(None);
        let mut m = image();
        m.map_region_with_data(
            0x1234_5000,
            4096,
            MemoryPermissions::READ_EXECUTE,
            &[0u8; 4096],
        )
        .unwrap();
        m.write_u64(0x1234_0400, 0x1234_5000).unwrap();
        m.write_u64(0x1234_0408, 0x1234_5010).unwrap();
        let args = Win64Args {
            rcx: 0x100,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        let CallbackStart::Call { mut task, .. } = registry
            .start_callback_task(
                "xmem.dll",
                &ImportName::Name("XMemAlloc".into()),
                &args,
                7,
                &mut m,
                0,
            )
            .unwrap()
        else {
            panic!("expected the alloc to dispatch to the title hook");
        };
        assert!(matches!(
            task.resume(0x1234_0800, 7, &mut m).unwrap(),
            CallbackStep::Return(0x1234_0800)
        ));
        // `task` is still alive, so the thread is busy: this free must
        // drop tracking without dispatching the free hook.
        let free_args = Win64Args {
            rcx: 0x1234_0800,
            ..args
        };
        let busy_free = registry
            .start_callback_task(
                "xmem.dll",
                &ImportName::Name("XMemFree".into()),
                &free_args,
                7,
                &mut m,
                0,
            )
            .unwrap();
        assert!(matches!(busy_free, CallbackStart::Return(0)));
        drop(task);
        // Tracking was dropped: a second free takes the untracked path
        // (still a plain return, never a hook dispatch for this ptr).
        let again = registry
            .start_callback_task(
                "xmem.dll",
                &ImportName::Name("XMemFree".into()),
                &free_args,
                7,
                &mut m,
                0,
            )
            .unwrap();
        assert!(matches!(again, CallbackStart::Return(0)));
    }
}
