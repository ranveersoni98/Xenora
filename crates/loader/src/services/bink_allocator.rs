// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded Bink utility allocation and guest callback routing. No movie decoding.
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "Bink2Scarlett.dll";
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ALLOCS: usize = 256;
#[derive(Default)]
struct Allocator {
    callbacks: Option<(u64, u64)>,
    live: BTreeMap<u64, usize>,
    busy: bool,
    total: usize,
}
impl Allocator {
    fn configure(&mut self, pair: Option<(u64, u64)>) -> Result<(), ExitReason> {
        if self.busy || !self.live.is_empty() {
            return Err(LIMIT);
        }
        self.callbacks = pair;
        Ok(())
    }
    fn admits(&self, n: usize) -> bool {
        !self.busy
            && n != 0
            && self.live.len() < MAX_ALLOCS
            && self.total.checked_add(n).is_some_and(|s| s <= MAX_BYTES)
    }
    fn record(&mut self, p: u64, n: usize) -> Result<(), ExitReason> {
        let end = p.checked_add(n as u64).ok_or(LIMIT)?;
        if p == 0 {
            return Err(LIMIT);
        }
        // Overlap check against the neighbours only, instead of
        // scanning every live allocation. `live` only ever gains
        // intervals through this checked insert, so its intervals are
        // pairwise non-overlapping and sorted by start: an earlier
        // interval ends no later than the predecessor's start, and a
        // later interval starts no earlier than the successor, so if
        // neither neighbour overlaps `[p, end)` nothing does. The
        // disjoint ranges keep a same-start predecessor (the `..=p`
        // range) and the strictly-greater successor distinct,
        // matching the previous full-scan predicate exactly.
        let predecessor_overlaps = self
            .live
            .range(..=p)
            .next_back()
            .is_some_and(|(&q, &size)| p < q.saturating_add(size as u64));
        let successor_overlaps = self
            .live
            .range((std::ops::Bound::Excluded(p), std::ops::Bound::Unbounded))
            .next()
            .is_some_and(|(&q, _)| q < end);
        if predecessor_overlaps || successor_overlaps {
            return Err(LIMIT);
        }
        self.live.insert(p, n);
        self.total += n;
        Ok(())
    }
    fn forget(&mut self, p: u64) -> Result<(), ExitReason> {
        self.total -= self.live.remove(&p).ok_or(LIMIT)?;
        Ok(())
    }
}
#[derive(Clone, Default)]
pub(super) struct Shared(Arc<Mutex<Allocator>>);
impl Shared {
    pub(super) fn reset(&self) -> Result<(), ExitReason> {
        self.0.lock().expect("Bink allocator").configure(None)
    }
}
enum Action {
    Allocate(usize),
    Free(u64),
}
struct Pending {
    shared: Shared,
    action: Action,
    active: bool,
}
impl Drop for Pending {
    fn drop(&mut self) {
        if self.active {
            self.shared.0.lock().expect("Bink allocator").busy = false;
        }
    }
}
impl CallbackTask for Pending {
    fn resume(
        &mut self,
        value: u64,
        _: u64,
        m: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let mut s = self.shared.0.lock().expect("Bink allocator");
        match self.action {
            Action::Allocate(n) => {
                if value != 0 {
                    m.validate_access(value, n, "write")
                        .map_err(ExitReason::MemoryFault)?;
                    s.record(value, n)?;
                }
            }
            Action::Free(p) => {
                s.forget(p)?;
            }
        }
        s.busy = false;
        self.active = false;
        Ok(CallbackStep::Return(match self.action {
            Action::Allocate(_) => value,
            Action::Free(_) => 0,
        }))
    }
}
pub(super) fn register(registry: &mut ImportRegistry) -> Shared {
    let shared = Shared::default();
    // Fallback-only under `Bink2Scarlett.dll` (see bink_workers): an
    // explicit image provider for this module registers no allocator
    // names. The returned handle stays usable as an inert default.
    if registry.is_image_provider(DLL) {
        return shared;
    }
    let s = shared.clone();
    registry.register_with_status(
        DLL,
        "BinkSetMemory",
        ServiceStatus::Partial,
        move |a, _, m| {
            let pair = match (a.rcx, a.rdx) {
                (0, 0) => None,
                (0, _) | (_, 0) => return Err(LIMIT),
                (alloc, free) => {
                    m.fetch_instruction_byte(alloc)
                        .map_err(ExitReason::MemoryFault)?;
                    m.fetch_instruction_byte(free)
                        .map_err(ExitReason::MemoryFault)?;
                    Some((alloc, free))
                }
            };
            s.0.lock().expect("Bink allocator").configure(pair)?;
            Ok(0)
        },
    );
    let s = shared.clone();
    registry.register_callback_task(
        DLL,
        "BinkUtilMalloc",
        ServiceStatus::Partial,
        move |a, _, m, _| {
            let Ok(n) = usize::try_from(a.rcx) else {
                return Ok(CallbackStart::Return(0));
            };
            let mut st = s.0.lock().expect("Bink allocator");
            if !st.admits(n) {
                return Ok(CallbackStart::Return(0));
            }
            if let Some((entry, _)) = st.callbacks {
                st.busy = true;
                return Ok(CallbackStart::Call {
                    task: Box::new(Pending {
                        shared: s.clone(),
                        action: Action::Allocate(n),
                        active: true,
                    }),
                    entry,
                    args: [a.rcx, 0, 0, 0],
                });
            }
            let Ok(p) = m.map_heap_allocation(PROCESS_HEAP, n) else {
                return Ok(CallbackStart::Return(0));
            };
            if let Err(e) = st.record(p, n) {
                m.release_heap_allocation(PROCESS_HEAP, p);
                return Err(e);
            }
            Ok(CallbackStart::Return(p))
        },
    );
    let s = shared.clone();
    registry.register_callback_task(
        DLL,
        "BinkUtilFree",
        ServiceStatus::Partial,
        move |a, _, m, _| {
            let p = a.rcx;
            if p == 0 {
                return Ok(CallbackStart::Return(0));
            }
            let mut st = s.0.lock().expect("Bink allocator");
            if st.busy || !st.live.contains_key(&p) {
                return Err(LIMIT);
            }
            if let Some((_, entry)) = st.callbacks {
                st.busy = true;
                return Ok(CallbackStart::Call {
                    task: Box::new(Pending {
                        shared: s.clone(),
                        action: Action::Free(p),
                        active: true,
                    }),
                    entry,
                    args: [p, 0, 0, 0],
                });
            }
            if !m.release_heap_allocation(PROCESS_HEAP, p) {
                return Err(LIMIT);
            }
            st.forget(p)?;
            Ok(CallbackStart::Return(0))
        },
    );
    shared
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wave36_allocator_ownership() {
        let mut s = Allocator::default();
        assert!(s.admits(8));
        s.record(0x1000, 8).unwrap();
        assert!(s.record(0x1004, 8).is_err());
        assert!(s.configure(Some((1, 2))).is_err());
        s.forget(0x1000).unwrap();
        assert_eq!(s.total, 0);
        assert!(s.forget(0x1000).is_err());
        s.configure(Some((1, 2))).unwrap();
    }
    #[test]
    fn wave36_allocator_overlap_neighbours() {
        let mut s = Allocator::default();
        s.record(0x1000, 8).unwrap();
        s.record(0x2000, 8).unwrap();
        // Overlaps the successor interval only.
        assert!(s.record(0x1ffc, 8).is_err());
        // Overlaps the predecessor interval only.
        assert!(s.record(0x1004, 0x800).is_err());
        // Exactly adjacent on both sides is not an overlap.
        s.record(0x1008, 0xff8).unwrap();
        assert_eq!(s.total, 8 + 8 + 0xff8);
    }
    #[test]
    fn image_provider_selection_skips_allocator_registrations() {
        let mut registry = ImportRegistry::with_image_providers(&[DLL]).unwrap();
        let _shared = register(&mut registry);
        for name in ["BinkSetMemory", "BinkUtilMalloc", "BinkUtilFree"] {
            assert!(
                !registry.has_binding(DLL, name),
                "{name} must not be claimed by the fixture under an image provider"
            );
        }
    }
    #[test]
    fn wave36_allocator_bounds() {
        let mut s = Allocator::default();
        assert!(!s.admits(0));
        assert!(!s.admits(MAX_BYTES + 1));
        s.record(0x1000, MAX_BYTES).unwrap();
        assert!(!s.admits(1));
        s.forget(0x1000).unwrap();
        s.busy = true;
        assert!(!s.admits(1));
        assert!(s.configure(None).is_err());
    }
}
