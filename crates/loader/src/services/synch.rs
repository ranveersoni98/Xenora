// SPDX-License-Identifier: GPL-3.0-or-later

//! Critical sections, slim reader/writer locks, condition variables, address
//! waits, one-time initialization, interlocked lists and thread-local storage.
//!
//! Ownership is keyed by the calling guest TEB. An operation that has to wait
//! for another guest thread blocks through the attached scheduler. Without one,
//! blocking lock operations report a runtime-limit fault and an address wait
//! that would block returns `ERROR_NOT_SUPPORTED`. The synchronization state is
//! locked before the thread table.

pub(super) use super::threads::SrwMode;
use super::threads::{AddressWait, ConditionSleep, Pending, RunState, SleepLock, SleepPhase};
use super::{ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, ServicesState};
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry};
use crate::memory::{GuestMemory, MemoryError};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const ERROR_GEN_FAILURE: u32 = 31;
const ERROR_TIMEOUT: u32 = 1460;

/// Env-gated diagnostic for critical-section transitions in the guest Bink
/// heap range. Off in normal runs; set `XENORA_SYNC_TRACE=1` to capture the
/// first 2000 events for sections in `0x18070_0000..=0x18090_0000`.
pub(super) fn sync_trace_wanted(address: u64) -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_SYNC_TRACE").is_some())
        && (0x18070_0000..=0x18090_0000).contains(&address)
        && COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 2000
}

/// `RTL_CRITICAL_SECTION` on x64 (winnt.h): DebugInfo, LockCount,
/// RecursionCount, OwningThread, LockSemaphore, SpinCount.
pub(super) const CS_SIZE: usize = 40;
const CS_LOCK_COUNT: u64 = 8;
const CS_RECURSION: u64 = 12;
const CS_OWNER: u64 = 16;
const CS_SPIN: u64 = 32;
const CS_SPIN_MASK: u64 = 0x00ff_ffff;
/// Cooperative spins a contended blocking enter spends before it parks.
/// One spin here is not a guest PAUSE iteration: it ends the waiter's
/// turn (`GuestYield` after `hooks.yield_turn()`), so the owning guest
/// thread — which shares this host thread under the cooperative
/// scheduler — gets whole quanta to reach its release. The guest spin
/// count (`SetCriticalSectionSpinCount`; the MSVC shape carries 4000)
/// is therefore capped at this many scheduler turns: past the cap the
/// waiter parks through `Pending::Section` and the release wakes it,
/// instead of burning turn after turn on a holder that stays blocked
/// for reasons of its own. A zero guest spin count keeps the immediate
/// park exactly as before.
const CS_MAX_COOPERATIVE_SPINS: u64 = 32;
const CRITICAL_SECTION_NO_DEBUG_INFO: u32 = 0x0100_0000;
const MAX_CRITICAL_SECTIONS: usize = 4096;

const MAX_SRW_LOCKS: usize = 4096;
const MAX_PENDING_INIT_ONCE: usize = 4096;
/// Owner of a lock whose thread ended while holding it. Never a TEB address.
const ENDED_THREAD: u64 = u64::MAX;
const CONDITION_VARIABLE_LOCKMODE_SHARED: u32 = 1;

const INIT_ONCE_CHECK_ONLY: u32 = 1;
const INIT_ONCE_ASYNC: u32 = 2;
const INIT_ONCE_INIT_FAILED: u32 = 4;
const INIT_ONCE_CTX_RESERVED_MASK: u64 = 3;
/// Opaque `INIT_ONCE` values. Completion stores the context with this bit set,
/// as the context's two reserved low bits allow.
const INIT_ONCE_PENDING: u64 = 1;
const INIT_ONCE_COMPLETE: u64 = 2;

/// `SLIST_HEADER` on x64 is 16 bytes: Depth:16, Sequence:48 in the first
/// quadword and Reserved:4, NextEntry:60 (address >> 4) in the second.
const SLIST_ALIGNMENT: u64 = 16;
const SLIST_MAX_DEPTH: u64 = 0xffff;

/// TLS_MINIMUM_AVAILABLE (64) plus the documented expansion slots.
const TLS_MAX_INDEXES: u32 = 1088;
const TLS_OUT_OF_INDEXES: u64 = u32::MAX as u64;
/// FLS_MAXIMUM_AVAILABLE in the MinGW-w64 winnt.h.
const FLS_MAX_INDEXES: u32 = 128;
const FLS_OUT_OF_INDEXES: u64 = u32::MAX as u64;

pub(super) fn unsupported<T>() -> Result<T, ExitReason> {
    Err(ExitReason::IllegalInstruction(0xFE))
}

/// Wait for another guest thread: through the scheduler, or not at all.
pub(super) fn blocked<T>(state: &ServicesState) -> Result<T, ExitReason> {
    if state.hooks.is_attached() {
        Err(ExitReason::GuestBlocked)
    } else {
        unsupported()
    }
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

struct CriticalSection {
    owner: Option<u64>,
    recursion: u32,
    spin: u64,
}

#[derive(Default)]
struct SrwLock {
    exclusive: Option<u64>,
    shared: BTreeMap<u64, u32>,
}

impl SrwLock {
    fn is_free(&self) -> bool {
        self.exclusive.is_none() && self.shared.is_empty()
    }
}

struct FlsSlot {
    callback: u64,
}

struct FlsCleanup {
    callback: u64,
    values: std::vec::IntoIter<u64>,
}

impl CallbackTask for FlsCleanup {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        Ok(match self.values.next() {
            Some(value) => CallbackStep::Call {
                entry: self.callback,
                args: [value, 0, 0, 0],
            },
            None => CallbackStep::Return(1),
        })
    }
}

/// Give a failed one-time initialization to the oldest parked waiter
/// (docs/runtime/threads.md: "A thread that waits for another thread's
/// one-time initialization becomes the initializer if that one fails").
/// Ownership moves to the waiter while its park entry stays; on its retry
/// the service sees itself as the owner and runs the initializer instead of
/// waiting again. Ordered by the thread's park sequence, the order the
/// scheduler dispatches waiters in.
fn hand_init_once_to_waiter(synch: &mut Synch, state: &ServicesState, once: u64) {
    let mut table = state.threads.lock().expect("guest thread table");
    let mut waiters: Vec<u64> = table
        .waits
        .iter()
        .filter_map(|(&teb, pending)| match pending {
            Pending::InitOnce { once: parked } if *parked == once => Some(teb),
            _ => None,
        })
        .collect();
    waiters.sort_by_key(|teb| {
        table
            .threads
            .values()
            .find(|thread| thread.teb == *teb)
            .and_then(|thread| match thread.run {
                RunState::Blocked(sequence) => Some(sequence),
                _ => None,
            })
            .unwrap_or(u64::MAX)
    });
    if let Some(&waiter) = waiters.first() {
        synch.init_once_pending.insert(once, waiter);
        synch.init_once_handoff.insert(once, waiter);
    } else {
        synch.init_once_handoff.remove(&once);
    }
}

/// `InitOnceExecuteOnce` after its initializer returns. The initializer wrote
/// its context to the service's scratch word.
struct InitOnceExecution {
    state: Arc<ServicesState>,
    once: u64,
    context: u64,
    scratch: u64,
}

impl CallbackTask for InitOnceExecution {
    fn resume(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let succeeded = result as u32 != 0;
        let produced = memory.read_u64(self.scratch).map_err(fault)?;
        let mut synch = self
            .state
            .synch
            .lock()
            .expect("guest synchronization state");
        synch.init_once_pending.remove(&self.once);
        let failed = !succeeded || produced & INIT_ONCE_CTX_RESERVED_MASK != 0;
        if failed {
            // A failed initialization goes to the waiter first
            // (docs/runtime/threads.md): the oldest parked waiter takes
            // ownership instead of the failing caller, which loops at once
            // and would otherwise begin it again before the waiter runs.
            hand_init_once_to_waiter(&mut synch, &self.state, self.once);
        }
        self.state.wake_blocked();
        if failed {
            memory.write_u64(self.once, 0).map_err(fault)?;
            drop(synch);
            if succeeded {
                self.state.set_last_error(teb, ERROR_INVALID_PARAMETER);
            }
            return Ok(CallbackStep::Return(0));
        }
        memory
            .write_u64(self.once, produced | INIT_ONCE_COMPLETE)
            .map_err(fault)?;
        if self.context != 0 {
            memory.write_u64(self.context, produced).map_err(fault)?;
        }
        Ok(CallbackStep::Return(1))
    }
}

#[derive(Default)]
pub(super) struct Synch {
    sections: BTreeMap<u64, CriticalSection>,
    /// Cooperative spins already spent by (TEB, section) in the current
    /// contended blocking-enter episode. Cleared when the waiter either
    /// acquires or parks, so the next episode starts a fresh budget.
    section_spins: BTreeMap<(u64, u64), u32>,
    srw: BTreeMap<u64, SrwLock>,
    init_once_pending: BTreeMap<u64, u64>,
    /// One-time initialization handed to a waiter after the previous
    /// initializer failed: `once -> waiter TEB`. The waiter runs the
    /// initializer on its retry; the entry is taken when it does and
    /// cleared with the pending entry on completion.
    init_once_handoff: BTreeMap<u64, u64>,
    tls_allocated: BTreeMap<u32, ()>,
    tls_values: BTreeMap<(u64, u32), u64>,
    fls_slots: BTreeMap<u32, FlsSlot>,
    fls_values: BTreeMap<(u64, u32), u64>,
}

impl Synch {
    fn tls_value(&self, teb: u64, index: u32) -> Option<u64> {
        if !self.tls_allocated.contains_key(&index) {
            return None;
        }
        Some(self.tls_values.get(&(teb, index)).copied().unwrap_or(0))
    }

    pub(super) fn has_thread_fls_callbacks(&self, teb: u64) -> bool {
        self.fls_values
            .range((teb, 0)..=(teb, u32::MAX))
            .any(|(&(_, index), _)| {
                self.fls_slots
                    .get(&index)
                    .is_some_and(|slot| slot.callback != 0)
            })
    }

    /// Take one snapshot of the exiting thread's values in slot order.
    pub(super) fn take_thread_fls_callbacks(&mut self, teb: u64) -> Vec<(u64, u64)> {
        let slots = &self.fls_slots;
        self.fls_values
            .extract_if((teb, 0)..=(teb, u32::MAX), |_, _| true)
            .filter_map(|((_, index), value)| {
                let entry = slots.get(&index)?.callback;
                (entry != 0).then_some((entry, value))
            })
            .collect()
    }

    /// Drop the thread-local values of a guest thread that has ended, without
    /// running FLS callbacks. Locks it held stay held: its TEB address may be
    /// reused, and the next thread there must not own them.
    pub(super) fn retire_thread(&mut self, teb: u64) {
        self.section_spins.retain(|&(owner, _), _| owner != teb);
        self.tls_values.retain(|&(owner, _), _| owner != teb);
        self.fls_values.retain(|&(owner, _), _| owner != teb);
        for section in self.sections.values_mut() {
            if section.owner == Some(teb) {
                section.owner = Some(ENDED_THREAD);
            }
        }
        for lock in self.srw.values_mut() {
            if lock.exclusive == Some(teb) {
                lock.exclusive = Some(ENDED_THREAD);
            }
            if let Some(count) = lock.shared.remove(&teb) {
                let held = lock.shared.entry(ENDED_THREAD).or_default();
                *held = held.saturating_add(count);
            }
        }
        for owner in self.init_once_pending.values_mut() {
            if *owner == teb {
                *owner = ENDED_THREAD;
            }
        }
    }

    fn section(&mut self, address: u64) -> Result<&mut CriticalSection, ExitReason> {
        // Using an uninitialized critical section is undefined; report it.
        self.sections.get_mut(&address).map_or_else(unsupported, Ok)
    }
}

/// Write the documented observable fields: LockCount is -1 when free and -2
/// when held with no waiters, and OwningThread holds the owner's thread ID.
fn mirror_section(
    memory: &mut GuestMemory,
    address: u64,
    section: &CriticalSection,
    thread_id: u32,
) -> Result<(), ExitReason> {
    let (lock_count, owner) = match section.owner {
        Some(_) => (-2i32, u64::from(thread_id)),
        None => (-1, 0),
    };
    memory
        .write_u32(address + CS_LOCK_COUNT, lock_count as u32)
        .map_err(fault)?;
    memory
        .write_u32(address + CS_RECURSION, section.recursion)
        .map_err(fault)?;
    memory.write_u64(address + CS_OWNER, owner).map_err(fault)
}

fn mirror_section_shared(
    memory: &crate::memory::SharedMemory<'_>,
    address: u64,
    section: &CriticalSection,
    thread_id: u32,
) -> Result<(), ExitReason> {
    let (lock_count, owner) = match section.owner {
        Some(_) => (-2i32, u64::from(thread_id)),
        None => (-1, 0),
    };
    let start = address
        .checked_add(CS_LOCK_COUNT)
        .ok_or_else(|| fault(MemoryError::Overflow))?;
    let mut buf = [0u8; 16];
    buf[0..4].copy_from_slice(&(lock_count as u32).to_le_bytes());
    buf[4..8].copy_from_slice(&section.recursion.to_le_bytes());
    buf[8..16].copy_from_slice(&owner.to_le_bytes());
    memory.write_bytes(start, &buf).map_err(fault)
}

pub(super) fn initialize_section(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    spin: u64,
) -> Result<bool, ExitReason> {
    if address == 0 {
        return Err(fault(MemoryError::UnmappedAddress(0)));
    }
    address
        .checked_add(CS_SIZE as u64)
        .ok_or(fault(MemoryError::Overflow))?;
    let mut synch = state.synch.lock().expect("guest synchronization state");
    match synch.sections.get(&address) {
        Some(existing) if existing.owner.is_some() => return unsupported(),
        None if synch.sections.len() >= MAX_CRITICAL_SECTIONS => return Ok(false),
        _ => {}
    }
    if sync_trace_wanted(address) {
        eprintln!("[sync] init addr={address:#x} spin={spin}");
    }
    let mut image = [0u8; CS_SIZE];
    image[CS_LOCK_COUNT as usize..CS_RECURSION as usize].copy_from_slice(&(-1i32).to_le_bytes());
    image[CS_SPIN as usize..].copy_from_slice(&(spin & CS_SPIN_MASK).to_le_bytes());
    memory.write_bytes(address, &image).map_err(fault)?;
    synch
        .section_spins
        .retain(|&(_, section), _| section != address);
    synch.sections.insert(
        address,
        CriticalSection {
            owner: None,
            recursion: 0,
            spin: spin & CS_SPIN_MASK,
        },
    );
    Ok(true)
}

/// Preflight the observable fields before changing host ownership or recursion.
fn preflight_section_mirror(memory: &GuestMemory, address: u64) -> Result<(), ExitReason> {
    let start = address
        .checked_add(CS_LOCK_COUNT)
        .ok_or_else(|| fault(MemoryError::Overflow))?;
    memory.check_write(start, 16).map_err(fault)
}

/// Outcome of one enter attempt under the synch lock.
enum SectionEnter {
    Acquired,
    /// Another guest thread owns the section; carries the section's
    /// guest spin count so the blocking path can decide between a
    /// cooperative yield-spin and the park.
    Contended {
        spin: u64,
    },
    /// Blocking-path decision only (never returned by
    /// `enter_section_locked`): contention, but spin budget remains, so
    /// the caller ends its turn and the same call re-runs next turn.
    YieldTurn,
}

/// Acquire for `teb` under a synch hold the caller already owns, so a
/// caller that must also park can observe contention and register the
/// park before releasing that hold (see `enter_critical_section`).
fn enter_section_locked(
    synch: &mut Synch,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
    thread_id: u32,
) -> Result<SectionEnter, ExitReason> {
    if !synch.sections.contains_key(&address) {
        lazy_init_section(synch, memory, address)?;
    }
    let section = synch.section(address)?;
    match section.owner {
        Some(owner) if owner != teb => {
            return Ok(SectionEnter::Contended { spin: section.spin });
        }
        Some(_) if section.recursion >= i32::MAX as u32 => return unsupported(),
        _ => {}
    }
    preflight_section_mirror(memory, address)?;
    section.owner = Some(teb);
    section.recursion += 1;
    mirror_section(memory, address, section, thread_id)?;
    Ok(SectionEnter::Acquired)
}

/// Register a default section for a statically shaped guest cell.
/// Statically declared critical sections are never passed through
/// `InitializeCriticalSection`; their cell is zero-initialized by the
/// loader image, with LockCount (-1 = free) the one field an initialized
/// static carries. That exact shape — every byte zero except the -1 at
/// `CS_LOCK_COUNT` — is accepted and registered with spin 0. Anything
/// else (garbage, a live-looking cell, an unreadable address) keeps the
/// documented unsupported fault for an uninitialized section.
fn lazy_init_section(
    synch: &mut Synch,
    memory: &GuestMemory,
    address: u64,
) -> Result<(), ExitReason> {
    let mut image = [0u8; CS_SIZE];
    if memory.read_bytes(address, &mut image).is_err() {
        return unsupported();
    }
    let lock_count = i32::from_le_bytes(
        image[CS_LOCK_COUNT as usize..CS_RECURSION as usize]
            .try_into()
            .expect("lock-count field width"),
    );
    let static_shape = lock_count == -1
        && image[..CS_LOCK_COUNT as usize]
            .iter()
            .all(|&byte| byte == 0)
        && image[CS_RECURSION as usize..].iter().all(|&byte| byte == 0);
    if !static_shape {
        return unsupported();
    }
    synch.sections.insert(
        address,
        CriticalSection {
            owner: None,
            recursion: 0,
            spin: 0,
        },
    );
    Ok(())
}

fn enter_section_locked_shared(
    synch: &mut Synch,
    memory: &crate::memory::SharedMemory<'_>,
    address: u64,
    teb: u64,
    thread_id: u32,
) -> Result<SectionEnter, ExitReason> {
    if !synch.sections.contains_key(&address) {
        lazy_init_section_shared(synch, memory, address)?;
    }
    let section = synch.section(address)?;
    match section.owner {
        Some(owner) if owner != teb => {
            if sync_trace_wanted(address) {
                eprintln!(
                    "[sync] enter-contended addr={address:#x} teb={teb:#x} owner={owner:#x} rec={}",
                    section.recursion
                );
            }
            return Ok(SectionEnter::Contended { spin: section.spin });
        }
        Some(_) if section.recursion >= i32::MAX as u32 => return unsupported(),
        _ => {}
    }
    let mirror = CriticalSection {
        owner: Some(teb),
        recursion: section.recursion + 1,
        spin: section.spin,
    };
    mirror_section_shared(memory, address, &mirror, thread_id)?;
    section.owner = Some(teb);
    section.recursion += 1;
    if sync_trace_wanted(address) {
        eprintln!(
            "[sync] enter addr={address:#x} teb={teb:#x} rec={}",
            section.recursion
        );
    }
    Ok(SectionEnter::Acquired)
}

fn lazy_init_section_shared(
    synch: &mut Synch,
    memory: &crate::memory::SharedMemory<'_>,
    address: u64,
) -> Result<(), ExitReason> {
    let mut image = [0u8; CS_SIZE];
    if memory.read_bytes(address, &mut image).is_err() {
        return unsupported();
    }
    let lock_count = i32::from_le_bytes(
        image[CS_LOCK_COUNT as usize..CS_RECURSION as usize]
            .try_into()
            .expect("lock-count field width"),
    );
    let static_shape = lock_count == -1
        && image[..CS_LOCK_COUNT as usize]
            .iter()
            .all(|&byte| byte == 0)
        && image[CS_RECURSION as usize..].iter().all(|&byte| byte == 0);
    if !static_shape {
        return unsupported();
    }
    synch.sections.insert(
        address,
        CriticalSection {
            owner: None,
            recursion: 0,
            spin: 0,
        },
    );
    Ok(())
}

/// Acquire for `teb`. Returns false when another guest thread owns it.
pub(super) fn enter_section(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
) -> Result<bool, ExitReason> {
    let thread_id = state.thread_id_of(teb);
    let mut synch = state.synch.lock().expect("guest synchronization state");
    Ok(matches!(
        enter_section_locked(&mut synch, memory, address, teb, thread_id)?,
        SectionEnter::Acquired
    ))
}

pub(super) fn leave_section(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
) -> Result<(), ExitReason> {
    let thread_id = state.thread_id_of(teb);
    let mut synch = state.synch.lock().expect("guest synchronization state");
    let section = synch.section(address)?;
    if section.owner != Some(teb) {
        return unsupported();
    }
    preflight_section_mirror(memory, address)?;
    section.recursion -= 1;
    let freed = section.recursion == 0;
    if freed {
        section.owner = None;
    }
    mirror_section(memory, address, section, thread_id)?;
    drop(synch);
    // Wake only on the transition to free, mirroring ReleaseMutex: a
    // partial release (recursion still held by this thread) gives a
    // waiter nothing to take, and a woken waiter would only re-park.
    if freed {
        state.wake_blocked();
    }
    Ok(())
}

/// Recursion entries `teb` holds on the section, when it owns the section.
fn section_recursion(state: &ServicesState, address: u64, teb: u64) -> Option<u32> {
    let synch = state.synch.lock().expect("guest synchronization state");
    synch
        .sections
        .get(&address)
        .filter(|section| section.owner == Some(teb) && section.recursion > 0)
        .map(|section| section.recursion)
}

/// Release every recursion entry `teb` holds on the section under a synch
/// hold the caller already owns, returning how many entries were released:
/// `SleepConditionVariableCS` releases the whole recursion count, not one
/// entry.
fn release_section_entries_locked(
    synch: &mut Synch,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
) -> Result<u32, ExitReason> {
    let section = synch.section(address)?;
    if section.owner != Some(teb) || section.recursion == 0 {
        return unsupported();
    }
    preflight_section_mirror(memory, address)?;
    let recursion = section.recursion;
    section.owner = None;
    section.recursion = 0;
    // The section is free, so the mirror writes a zero owner field and the
    // owning thread id is not needed.
    mirror_section(memory, address, section, 0)?;
    Ok(recursion)
}

fn release_section_entries_locked_shared(
    synch: &mut Synch,
    memory: &crate::memory::SharedMemory<'_>,
    address: u64,
    teb: u64,
) -> Result<u32, ExitReason> {
    let section = synch.section(address)?;
    if section.owner != Some(teb) || section.recursion == 0 {
        return unsupported();
    }
    let recursion = section.recursion;
    section.owner = None;
    section.recursion = 0;
    mirror_section_shared(memory, address, section, 0)?;
    Ok(recursion)
}

#[allow(dead_code)]
pub(super) fn delete_section(state: &ServicesState, address: u64) -> Result<(), ExitReason> {
    let mut synch = state.synch.lock().expect("guest synchronization state");
    if synch.sections.remove(&address).is_none() {
        return unsupported();
    }
    synch
        .section_spins
        .retain(|&(_, section), _| section != address);
    Ok(())
}

/// Check that a pointer-sized synchronization object is readable and writable.
fn check_word(memory: &mut GuestMemory, address: u64) -> Result<u64, ExitReason> {
    if address == 0 {
        return Err(fault(MemoryError::UnmappedAddress(0)));
    }
    let value = memory.read_u64(address).map_err(fault)?;
    memory.write_u64(address, value).map_err(fault)?;
    Ok(value)
}

fn check_word_shared(
    memory: &crate::memory::SharedMemory<'_>,
    address: u64,
) -> Result<u64, ExitReason> {
    if address == 0 {
        return Err(fault(MemoryError::UnmappedAddress(0)));
    }
    let value = memory.read_u64(address).map_err(fault)?;
    memory.write_u64(address, value).map_err(fault)?;
    Ok(value)
}

/// Acquire without blocking. Returns false when the lock is unavailable.
pub(super) fn try_acquire_srw(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
    mode: SrwMode,
) -> Result<bool, ExitReason> {
    check_word(memory, address)?;
    let mut synch = state.synch.lock().expect("guest synchronization state");
    if !synch.srw.contains_key(&address) && synch.srw.len() >= MAX_SRW_LOCKS {
        return unsupported();
    }
    let lock = synch.srw.entry(address).or_default();
    let acquired = match mode {
        SrwMode::Exclusive if lock.is_free() => {
            lock.exclusive = Some(teb);
            true
        }
        SrwMode::Shared if lock.exclusive.is_none() => {
            let count = lock.shared.entry(teb).or_default();
            if *count == u32::MAX {
                return unsupported();
            }
            *count += 1;
            true
        }
        _ => false,
    };
    if lock.is_free() {
        synch.srw.remove(&address);
    }
    Ok(acquired)
}

/// Release one SRW entry under a synch hold the caller already owns.
/// Returns whether the lock became free: only the free transition can let a
/// parked waiter proceed (a shared waiter that could run while another
/// reader still holds is never parked), so only it needs a wake.
fn release_srw_locked(
    synch: &mut Synch,
    address: u64,
    teb: u64,
    mode: SrwMode,
) -> Result<bool, ExitReason> {
    let Some(lock) = synch.srw.get_mut(&address) else {
        return unsupported();
    };
    match mode {
        SrwMode::Exclusive if lock.exclusive == Some(teb) => lock.exclusive = None,
        SrwMode::Shared => match lock.shared.get_mut(&teb) {
            Some(count) if *count > 1 => *count -= 1,
            Some(_) => {
                lock.shared.remove(&teb);
            }
            None => return unsupported(),
        },
        SrwMode::Exclusive => return unsupported(),
    }
    let freed = lock.is_free();
    if freed {
        synch.srw.remove(&address);
    }
    Ok(freed)
}

pub(super) fn release_srw(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
    mode: SrwMode,
) -> Result<(), ExitReason> {
    check_word(memory, address)?;
    let freed = {
        let mut synch = state.synch.lock().expect("guest synchronization state");
        release_srw_locked(&mut synch, address, teb, mode)?
    };
    if freed {
        state.wake_blocked();
    }
    Ok(())
}

/// Acquire without blocking for the guest try services, refusing to barge
/// ahead of a thread already parked on the lock.
///
/// Windows' SRW lock word carries a waiters bit, so `TryAcquireSRWLock*`
/// fails while anyone waits even when the lock itself is momentarily free;
/// without that, a releaser's `TryAcquire` between its release and the
/// parked waiter's dispatch takes the lock back, and a guest that (per the
/// documented try result) keeps its old ownership assumptions can then
/// self-deadlock waiting for a lock it still owns exclusively. The
/// reader/writer order among waiters is still not imposed: an exclusive try
/// only checks that someone waits, and a shared try only checks for a
/// waiting writer, exactly the two cases where ignoring the queue would
/// starve a parked thread.
pub(super) fn try_acquire_srw_fair(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
    mode: SrwMode,
) -> Result<bool, ExitReason> {
    {
        let table = state.threads.lock().expect("guest thread table");
        let behind = match mode {
            SrwMode::Exclusive => table.any_srw_waiter(address, teb),
            SrwMode::Shared => table.writer_waits(address, teb, u64::MAX),
        };
        if behind {
            return Ok(false);
        }
    }
    try_acquire_srw(state, memory, address, teb, mode)
}

/// Acquire a slim lock, or block the calling guest thread until it is available.
/// A reader waits behind a writer that was waiting first, so a stream of
/// overlapping readers cannot keep a writer out; a writer likewise waits
/// behind a writer that was waiting first, so a Ready barger on the free
/// moment cannot strand the oldest parked writer forever (see `take_srw`).
pub(super) fn acquire_srw(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
    mode: SrwMode,
) -> Result<u64, ExitReason> {
    let ticket = parked_srw_ticket(state, teb, address, mode);
    if take_srw(state, memory, address, teb, mode, ticket)? {
        if ticket.is_some() {
            let mut table = state.threads.lock().expect("guest thread table");
            table.waits.remove(&teb);
        }
        return Ok(0);
    }
    if !state.hooks.is_attached() {
        return unsupported();
    }
    if ticket.is_none() {
        let mut table = state.threads.lock().expect("guest thread table");
        let pending = Pending::Srw {
            lock: address,
            mode,
            ticket: table.ticket(),
            deadline: None,
        };
        table.waits.insert(teb, pending);
    }
    Err(ExitReason::GuestBlocked)
}

/// Acquire a slim lock with a wake deadline, or block the calling guest thread
/// until it is available or the deadline passes. The retry reports whether the
/// deadline expired so the service can convert the wake into its timed-out
/// result instead of blocking again.
pub(super) fn acquire_srw_timed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
    mode: SrwMode,
    deadline: u64,
) -> Result<LockOutcome, ExitReason> {
    let ticket = parked_srw_ticket(state, teb, address, mode);
    if take_srw(state, memory, address, teb, mode, ticket)? {
        if ticket.is_some() {
            let mut table = state.threads.lock().expect("guest thread table");
            table.waits.remove(&teb);
        }
        return Ok(LockOutcome::Acquired);
    }
    if state.clock.performance_count() >= deadline {
        if ticket.is_some() {
            let mut table = state.threads.lock().expect("guest thread table");
            table.waits.remove(&teb);
        }
        return Ok(LockOutcome::TimedOut);
    }
    if !state.hooks.is_attached() {
        return unsupported();
    }
    if ticket.is_none() {
        let mut table = state.threads.lock().expect("guest thread table");
        let pending = Pending::Srw {
            lock: address,
            mode,
            ticket: table.ticket(),
            deadline: Some(deadline),
        };
        table.waits.insert(teb, pending);
    }
    Err(ExitReason::GuestBlocked)
}

pub(super) enum LockOutcome {
    Acquired,
    TimedOut,
}

/// Acquire without blocking, behind any writer that has waited longer. No ticket
/// means the caller has not waited yet.
///
/// The ticket queue binds both modes, not only shared-behind-writer: a
/// blocking exclusive acquire also waits behind an older parked exclusive
/// waiter, and a fresh exclusive caller (no ticket yet) waits behind every
/// parked exclusive waiter. Before this, the exclusive arm ignored every
/// ticket, so on the one free moment between a holder's release and the
/// parked writer's probe-dispatched retry, any Ready guest thread running a
/// blocking exclusive acquire (or a younger parked writer) took the lock
/// clean out from under the oldest waiter — and a spinner doing so every
/// 32-turn retry window strands that waiter indefinitely under the
/// cooperative scheduler, the SRW twin of the critical-section barging the
/// `Pending::Section` park registration fixed for sections. The reference
/// native host (`host_posix` sync) keeps the same invariant in the lock word
/// itself: a waiter marks the WAITERS bit before sleeping
/// (`srw_wait`, refused on an available lock) and release wakes only a
/// word that carries waiters, so a registered waiter can never be silently
/// overtaken by a later arrival that never checked the queue. `TryAcquire`
/// services keep barging exactly as documented: they call
/// `try_acquire_srw` directly and never pass through here.
fn take_srw(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    teb: u64,
    mode: SrwMode,
    ticket: Option<u64>,
) -> Result<bool, ExitReason> {
    let behind = {
        let table = state.threads.lock().expect("guest thread table");
        // The uncontended case has no parked wait at all: skip the
        // per-thread scan. (Our own pending entry never counts as an older
        // writer, so the empty and self-only cases agree.)
        !table.waits.is_empty() && table.writer_waits(address, teb, ticket.unwrap_or(u64::MAX))
    };
    let acquired = !behind && try_acquire_srw(state, memory, address, teb, mode)?;
    Ok(acquired)
}

/// This thread's place in the slim-lock queue when it is already parked for
/// exactly this lock and mode. A pending for anything else is not this
/// call's reservation and must not influence its fairness decision.
fn parked_srw_ticket(state: &ServicesState, teb: u64, address: u64, mode: SrwMode) -> Option<u64> {
    let table = state.threads.lock().expect("guest thread table");
    match table.waits.get(&teb) {
        Some(Pending::Srw {
            lock,
            mode: parked,
            ticket,
            ..
        }) if *lock == address && *parked == mode => Some(*ticket),
        _ => None,
    }
}

/// Whether `teb` could acquire the slim lock at `address` in `mode` right
/// now, without acquiring it: the scheduler's wake probe for a parked SRW
/// waiter, mirroring `section_owner_is_free` for critical sections. The
/// fairness rule matches `take_srw` in both modes (a shared acquire waits
/// behind an older writer, and an exclusive acquire waits behind an older
/// parked exclusive waiter — see `take_srw`); the retry's own `take_srw`
/// stays authoritative, so a race here costs one counted instruction,
/// never a wrong acquisition. The writer check and the lock-state check
/// are separate acquisitions (thread table, then synch), never nested,
/// matching `take_srw`'s lock order.
pub(crate) fn srw_can_acquire(
    state: &ServicesState,
    address: u64,
    teb: u64,
    mode: SrwMode,
    ticket: u64,
) -> bool {
    if state
        .threads
        .lock()
        .expect("guest thread table")
        .writer_waits(address, teb, ticket)
    {
        return false;
    }
    let synch = state.synch.lock().expect("guest synchronization state");
    match synch.srw.get(&address) {
        None => true,
        Some(lock) => match mode {
            SrwMode::Exclusive => lock.is_free(),
            SrwMode::Shared => lock.exclusive.is_none(),
        },
    }
}

pub(super) fn holds_srw(state: &ServicesState, address: u64, teb: u64, mode: SrwMode) -> bool {
    let synch = state.synch.lock().expect("guest synchronization state");
    synch.srw.get(&address).is_some_and(|lock| match mode {
        SrwMode::Exclusive => lock.exclusive == Some(teb),
        SrwMode::Shared => lock.shared.contains_key(&teb),
    })
}

/// Read an aligned `SLIST_HEADER` as (depth, sequence, first entry).
fn read_slist(memory: &GuestMemory, header: u64) -> Result<(u64, u64, u64), ExitReason> {
    if header == 0 || !header.is_multiple_of(SLIST_ALIGNMENT) {
        return unsupported();
    }
    let low = memory.read_u64(header).map_err(fault)?;
    let high = memory.read_u64(header + 8).map_err(fault)?;
    Ok((low & 0xffff, low >> 16, (high >> 4) << 4))
}

fn write_slist(
    memory: &mut GuestMemory,
    header: u64,
    depth: u64,
    sequence: u64,
    first: u64,
) -> Result<(), ExitReason> {
    let low = (depth & 0xffff) | (sequence << 16);
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&low.to_le_bytes());
    bytes[8..].copy_from_slice(&first.to_le_bytes());
    memory.write_bytes(header, &bytes).map_err(fault)
}

pub(super) fn register(_registry: &mut ImportRegistry, _state: &Arc<ServicesState>) {}

/// `InitializeCriticalSection`: initialize the caller's cell with no spin
/// count. Reinitializing live state is the documented unsupported case.
pub(super) fn initialize_critical_section(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
) -> Result<(), ExitReason> {
    if !initialize_section(state, memory, address, 0)? {
        return unsupported();
    }
    Ok(())
}

/// `InitializeCriticalSectionAndSpinCount`: the same initialization carrying
/// the caller's spin count, Boolean-success as the contract documents.
pub(super) fn initialize_critical_section_and_spin_count(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
    spin: u32,
) -> Result<u32, ExitReason> {
    if !initialize_section(state, memory, address, spin as u64 & 0xffff_ffff)? {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    }
    Ok(1)
}

/// `InitializeCriticalSectionEx`: the flags-validating form of the same
/// initialization.
pub(super) fn initialize_critical_section_ex(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
    spin: u32,
    flags: u32,
) -> Result<u32, ExitReason> {
    if flags & !CRITICAL_SECTION_NO_DEBUG_INFO != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if !initialize_section(state, memory, address, spin as u64 & 0xffff_ffff)? {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    }
    Ok(1)
}

/// Enter a section, or park the caller inside the guest wait machinery
/// when another thread owns it. Contention first spends the section's
/// spin budget (capped at `CS_MAX_COOPERATIVE_SPINS`) as cooperative
/// turn yields: each spin ends the caller's turn via `GuestYield` after
/// `hooks.yield_turn()` — the same mechanism `SwitchToThread` and
/// `Sleep(0)` use — so the owning guest thread, sharing this host
/// thread under the cooperative scheduler, runs to its release instead
/// of waiting out the waiter's quantum. Spinning on this host thread
/// without yielding would be priority inversion by spin: the owner
/// could not run at all until the waiter's slice ended. Once the
/// budget is spent (or the guest spin count is zero, the common
/// `InitializeCriticalSection` shape) the caller parks below exactly
/// as before. This is the one contended-enter path for
/// `EnterCriticalSection` and for the MSVC `_Mtxlock`/`_Lockit` services
/// in `msvc_lockit.rs`, which must not park through the bare
/// `enter_section` + `blocked` pair: without the registration below the
/// scheduler's readiness probe (`WaitProbe::Section`, fed by
/// `section_owner_is_free`) reports the waiter not-ready forever, so the
/// readiness-confirmed wake bypass never fires and a spinning Ready
/// third thread can barge the section at every 32-turn retry window —
/// a deterministic park-forever under the cooperative scheduler. The
/// reference model has no analogue: its `take` marks the shared lock
/// word waiters-present before sleeping, so release always wakes a
/// registered waiter directly.
pub(super) fn enter_section_blocking(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
) -> Result<(), ExitReason> {
    let thread_id = state.thread_id_of(teb);
    // Check-and-park under one synch hold (lock order synch -> threads, as
    // the module header documents): the Pending::Section registration
    // lands before the synch lock is released, so a racing
    // LeaveCriticalSection cannot free the section and fire its wake
    // between the contention check and the park. The woken waiter still
    // re-enters under the synch lock on retry, so exactly one waiter
    // takes the section.
    let outcome = {
        let mut synch = state.synch.lock().expect("guest synchronization state");
        match enter_section_locked(&mut synch, memory, address, teb, thread_id)? {
            SectionEnter::Acquired => {
                synch.section_spins.remove(&(teb, address));
                SectionEnter::Acquired
            }
            SectionEnter::Contended { spin } => {
                // Spin-then-park, decided under the synch hold for the
                // same race reason as the park registration: a racing
                // release cannot free the section between the contention
                // check and the yield/park decision. Without an attached
                // scheduler there is no turn to yield to, so the park
                // below keeps its existing unsupported fault.
                let budget = spin.min(CS_MAX_COOPERATIVE_SPINS);
                let spent = synch
                    .section_spins
                    .get(&(teb, address))
                    .copied()
                    .unwrap_or(0);
                if state.hooks.is_attached() && u64::from(spent) < budget {
                    synch.section_spins.insert((teb, address), spent + 1);
                    SectionEnter::YieldTurn
                } else {
                    synch.section_spins.remove(&(teb, address));
                    // Register the park only when a scheduler is attached
                    // to consume it: without one, `blocked` below faults
                    // and a stale Pending::Section would make the thread
                    // probe as section-parked if a scheduler attaches
                    // later, with no enter call outstanding to clear it.
                    if state.hooks.is_attached() {
                        let mut table = state.threads.lock().expect("guest thread table");
                        table.waits.insert(teb, Pending::Section { lock: address });
                    }
                    SectionEnter::Contended { spin }
                }
            }
            // `enter_section_locked` never yields; only the decision
            // above constructs this arm's outcome.
            SectionEnter::YieldTurn => unreachable!("locked enter never yields a turn"),
        }
    };
    match outcome {
        // End the caller's turn with the call uncompleted (RIP stays on
        // the trampoline, as for `GuestBlocked`): the scheduler requeues
        // the thread at the back — `take_switch` consumes the yield —
        // runs the owner, and re-runs this same call on the waiter's
        // next turn.
        SectionEnter::YieldTurn => {
            state.hooks.yield_turn();
            Err(ExitReason::GuestYield)
        }
        SectionEnter::Contended { .. } => blocked(state),
        SectionEnter::Acquired => {
            let mut table = state.threads.lock().expect("guest thread table");
            if matches!(table.waits.get(&teb), Some(Pending::Section { lock }) if *lock == address)
            {
                table.waits.remove(&teb);
            }
            Ok(())
        }
    }
}

/// `EnterCriticalSection`: enter, or park the caller inside the guest wait
/// machinery when another thread owns the section.
pub(super) fn enter_critical_section(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
) -> Result<(), ExitReason> {
    enter_section_blocking(state, memory, teb, address)
}

pub(super) fn enter_critical_section_shared(
    state: &ServicesState,
    memory: &crate::memory::SharedMemory<'_>,
    teb: u64,
    address: u64,
) -> Result<(), ExitReason> {
    let thread_id = state.thread_id_of(teb);
    let outcome = {
        let mut synch = state.synch.lock().expect("guest synchronization state");
        match enter_section_locked_shared(&mut synch, memory, address, teb, thread_id)? {
            SectionEnter::Acquired => {
                synch.section_spins.remove(&(teb, address));
                SectionEnter::Acquired
            }
            SectionEnter::Contended { spin } => {
                let budget = spin.min(CS_MAX_COOPERATIVE_SPINS);
                let spent = synch
                    .section_spins
                    .get(&(teb, address))
                    .copied()
                    .unwrap_or(0);
                if state.hooks.is_attached() && u64::from(spent) < budget {
                    synch.section_spins.insert((teb, address), spent + 1);
                    SectionEnter::YieldTurn
                } else {
                    synch.section_spins.remove(&(teb, address));
                    if state.hooks.is_attached() {
                        let mut table = state.threads.lock().expect("guest thread table");
                        table.waits.insert(teb, Pending::Section { lock: address });
                    }
                    SectionEnter::Contended { spin }
                }
            }
            SectionEnter::YieldTurn => unreachable!("locked enter never yields a turn"),
        }
    };
    match outcome {
        SectionEnter::YieldTurn => {
            state.hooks.yield_turn();
            Err(ExitReason::GuestYield)
        }
        SectionEnter::Contended { .. } => blocked(state),
        SectionEnter::Acquired => {
            let mut table = state.threads.lock().expect("guest thread table");
            if matches!(table.waits.get(&teb), Some(Pending::Section { lock }) if *lock == address)
            {
                table.waits.remove(&teb);
            }
            Ok(())
        }
    }
}

/// Whether `teb` could acquire the section at `address` right now (free, or
/// already owned by `teb` recursively). Unknown sections report not-ready.
pub(crate) fn section_owner_is_free(state: &ServicesState, address: u64, teb: u64) -> bool {
    let synch = state.synch.lock().expect("guest synchronization state");
    match synch.sections.get(&address) {
        Some(section) => section.owner.is_none() || section.owner == Some(teb),
        None => false,
    }
}

/// Scheduler-facing accessor: guest thread ID of the thread currently
/// owning the critical section at `lock_addr`, if any. Returns `None`
/// when the section is free, unknown, or its owner thread has ended
/// (the `ENDED_THREAD` sentinel left by `retire_thread` has no live ID).
/// The owner TEB is read under the synch lock and mapped to an ID via
/// `ServicesState::thread_id_of` after the lock is dropped.
pub(crate) fn section_owner_thread(state: &ServicesState, lock_addr: u64) -> Option<u32> {
    let owner_teb = {
        let synch = state.synch.lock().expect("guest synchronization state");
        synch
            .sections
            .get(&lock_addr)
            .and_then(|section| section.owner)
    };
    match owner_teb {
        Some(teb) if teb != ENDED_THREAD => Some(state.thread_id_of(teb)),
        _ => None,
    }
}

/// Scheduler-facing accessor: guest thread ID of the thread performing
/// the pending one-time initialization at `once_addr`, if any. Returns
/// `None` when no initialization is pending there, or the performing
/// thread has ended (`ENDED_THREAD` sentinel). Reads
/// `init_once_pending` under the synch lock, then maps the owner TEB
/// via `ServicesState::thread_id_of`.
pub(crate) fn init_once_owner(state: &ServicesState, once_addr: u64) -> Option<u32> {
    let owner_teb = {
        let synch = state.synch.lock().expect("guest synchronization state");
        synch.init_once_pending.get(&once_addr).copied()
    };
    match owner_teb {
        Some(teb) if teb != ENDED_THREAD => Some(state.thread_id_of(teb)),
        _ => None,
    }
}

/// `TryEnterCriticalSection`: the non-blocking Boolean twin.
pub(super) fn try_enter_critical_section(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
) -> Result<u32, ExitReason> {
    Ok(u32::from(enter_section(state, memory, address, teb)?))
}

/// `LeaveCriticalSection`: release one entry of the caller's ownership.
pub(super) fn leave_critical_section(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    address: u64,
) -> Result<(), ExitReason> {
    leave_section(state, memory, address, teb)
}

pub(super) fn leave_critical_section_shared(
    state: &ServicesState,
    memory: &crate::memory::SharedMemory<'_>,
    teb: u64,
    address: u64,
) -> Result<(), ExitReason> {
    let thread_id = state.thread_id_of(teb);
    let mut synch = state.synch.lock().expect("guest synchronization state");
    let section = synch.section(address)?;
    if section.owner != Some(teb) {
        if sync_trace_wanted(address) {
            eprintln!(
                "[sync] leave-unowned addr={address:#x} teb={teb:#x} owner={:?} rec={}",
                section.owner, section.recursion
            );
        }
        return unsupported();
    }
    let next_recursion = section.recursion - 1;
    let freed = next_recursion == 0;
    let next_owner = if freed { None } else { section.owner };
    let mirror = CriticalSection {
        owner: next_owner,
        recursion: next_recursion,
        spin: section.spin,
    };
    mirror_section_shared(memory, address, &mirror, thread_id)?;
    section.recursion = next_recursion;
    section.owner = next_owner;
    if sync_trace_wanted(address) {
        eprintln!(
            "[sync] leave addr={address:#x} teb={teb:#x} freed={freed} rec={next_recursion}"
        );
    }
    drop(synch);
    if freed {
        state.wake_blocked();
    }
    Ok(())
}

/// `DeleteCriticalSection`: drop the section state. Deleting a section that
/// was never initialized is the documented unsupported case.
pub(super) fn delete_critical_section(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
) -> Result<(), ExitReason> {
    let mut synch = state.synch.lock().expect("guest synchronization state");
    if !synch.sections.contains_key(&address) {
        return unsupported();
    }
    // A free section otherwise looks exactly like a static initializer.
    // Invalidate that marker before removing the record so a write fault
    // leaves ownership and spin bookkeeping intact.
    let lock = address
        .checked_add(CS_LOCK_COUNT)
        .ok_or_else(|| fault(MemoryError::Overflow))?;
    memory.write_u32(lock, 0).map_err(fault)?;
    synch.sections.remove(&address);
    synch
        .section_spins
        .retain(|&(_, section), _| section != address);
    Ok(())
}

/// `SetCriticalSectionSpinCount`: replace the spin count, answering the
/// previous one exactly as the contract documents.
pub(super) fn set_critical_section_spin_count(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    spin: u32,
) -> Result<u32, ExitReason> {
    let spin_address = address
        .checked_add(CS_SPIN)
        .ok_or_else(|| fault(MemoryError::Overflow))?;
    memory.check_write(spin_address, 8).map_err(fault)?;
    let (previous, spin) = {
        let mut synch = state.synch.lock().expect("guest synchronization state");
        let section = synch.section(address)?;
        let previous = section.spin;
        section.spin = spin as u64 & 0xffff_ffff & CS_SPIN_MASK;
        (previous, section.spin)
    };
    memory.write_u64(spin_address, spin).map_err(fault)?;
    Ok(previous as u32)
}

/// `InitializeSRWLock`: zero the caller's cell. A lock with live state is
/// the documented unsupported reinitialization; a free one reinitializes.
pub(super) fn initialize_srw(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
) -> Result<(), ExitReason> {
    check_word(memory, address)?;
    let synch = state.synch.lock().expect("guest synchronization state");
    if synch.srw.get(&address).is_some_and(|lock| !lock.is_free()) {
        return unsupported();
    }
    memory.write_u64(address, 0).map_err(fault)?;
    Ok(())
}

/// `InitializeConditionVariable`: zero the caller's cell.
pub(super) fn initialize_condition_variable(
    memory: &mut GuestMemory,
    address: u64,
) -> Result<(), ExitReason> {
    check_word(memory, address)?;
    memory.write_u64(address, 0).map_err(fault)?;
    Ok(())
}

/// `WakeConditionVariable`/`WakeAllConditionVariable`: wake one or every
/// sleeper parked on the variable.
pub(super) fn wake_condition_variable(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    all: bool,
) -> Result<(), ExitReason> {
    check_word(memory, address)?;
    state.wake_condition(address, all);
    Ok(())
}

pub(super) fn wake_all_condition_variable_shared(
    state: &ServicesState,
    memory: &crate::memory::SharedMemory<'_>,
    address: u64,
) -> Result<(), ExitReason> {
    check_word_shared(memory, address)?;
    state.wake_condition(address, true);
    Ok(())
}

/// `SleepConditionVariableCS`: sleep on the variable, releasing every
/// recursion entry of the caller's critical section and reacquiring the
/// same count before returning, as the Win32 contract requires.
pub(super) fn sleep_condition_variable_cs(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    variable: u64,
    section: u64,
    timeout: u32,
) -> Result<u64, ExitReason> {
    if let Some(result) = resume_sleep(state, memory, teb) {
        return result;
    }
    check_word(memory, variable)?;
    if section_recursion(state, section, teb).is_none() {
        return unsupported();
    }
    let lock = SleepLock::Section(section);
    sleep_condition(state, memory, teb, variable, lock, timeout)
}

/// Shared fast path for `SleepConditionVariableCS`: avoids
/// `ExclusiveWindow::enter()` when running under direct 1:1 host threads.
pub(super) fn sleep_condition_variable_cs_shared(
    state: &ServicesState,
    memory: &crate::memory::SharedMemory<'_>,
    teb: u64,
    variable: u64,
    section: u64,
    timeout: u32,
) -> Result<u64, ExitReason> {
    if let Some(result) = resume_sleep_section_shared(state, memory, teb, variable) {
        if sync_trace_wanted(section) || sync_trace_wanted(variable) {
            eprintln!(
                "[sync] sleep-resume var={variable:#x} sec={section:#x} teb={teb:#x} result={result:?}"
            );
        }
        return result;
    }
    if sync_trace_wanted(section) || sync_trace_wanted(variable) {
        let state_of_section = {
            let synch = state.synch.lock().expect("guest synchronization state");
            synch
                .sections
                .get(&section)
                .map(|s| (s.owner, s.recursion))
        };
        let pending = {
            let table = state.threads.lock().expect("guest thread table");
            table.waits.contains_key(&teb)
        };
        eprintln!(
            "[sync] sleep-enter var={variable:#x} sec={section:#x} teb={teb:#x} timeout={timeout} pending={pending} section={state_of_section:?}"
        );
    }
    check_word_shared(memory, variable)?;
    if section_recursion(state, section, teb).is_none() {
        eprintln!(
            "[sync] sleep-unowned var={variable:#x} sec={section:#x} teb={teb:#x}"
        );
        return unsupported();
    }
    if timeout == 0 {
        return state.fail(teb, ERROR_TIMEOUT, 0);
    }
    if !state.hooks.is_attached() {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let lock = SleepLock::Section(section);
    let deadline = state.deadline(timeout);
    {
        let mut synch = state.synch.lock().expect("guest synchronization state");
        let recursion = release_section_entries_locked_shared(&mut synch, memory, section, teb)?;
        let mut table = state.threads.lock().expect("guest thread table");
        let sleep = ConditionSleep {
            variable,
            lock,
            recursion,
            deadline,
            phase: SleepPhase::Asleep,
            ticket: table.ticket(),
        };
        table.waits.insert(teb, Pending::Condition(sleep));
        if sync_trace_wanted(section) || sync_trace_wanted(variable) {
            eprintln!(
                "[sync] sleep-park var={variable:#x} sec={section:#x} teb={teb:#x} rec={recursion}"
            );
        }
    }
    state.wake_blocked();
    Err(ExitReason::GuestBlocked)
}

fn resume_sleep_section_shared(
    state: &ServicesState,
    memory: &crate::memory::SharedMemory<'_>,
    teb: u64,
    variable: u64,
) -> Option<Result<u64, ExitReason>> {
    let sleep = {
        let mut table = state.threads.lock().expect("guest thread table");
        let Some(Pending::Condition(sleep)) = table.waits.get(&teb) else {
            return None;
        };
        let mut sleep = *sleep;
        if !matches!(sleep.lock, SleepLock::Section(_)) {
            return Some(Err(ExitReason::MemoryFault(
                MemoryError::PermissionViolation {
                    address: variable,
                    required: "dense-shared",
                },
            )));
        }
        if sleep.phase == SleepPhase::Asleep {
            let now = state.clock.performance_count();
            if sleep.deadline.is_none_or(|deadline| now < deadline) {
                return Some(Err(ExitReason::GuestBlocked));
            }
            sleep.phase = SleepPhase::TimedOut;
            sleep.ticket = table.end_sleep(teb, sleep.phase);
        }
        if sync_trace_wanted(variable) {
            eprintln!(
                "[sync] sleep-retry var={variable:#x} teb={teb:#x} phase={:?}",
                sleep.phase
            );
        }
        sleep
    };
    let SleepLock::Section(address) = sleep.lock else {
        unreachable!("checked SleepLock::Section above");
    };
    let thread_id = state.thread_id_of(teb);
    let taken = {
        let mut synch = state.synch.lock().expect("guest synchronization state");
        let mut taken = Ok(true);
        for _ in 0..sleep.recursion.max(1) {
            match enter_section_locked_shared(&mut synch, memory, address, teb, thread_id) {
                Ok(SectionEnter::Acquired) => {}
                Ok(SectionEnter::Contended { .. } | SectionEnter::YieldTurn) => {
                    taken = Ok(false);
                    break;
                }
                Err(reason) => {
                    taken = Err(reason);
                    break;
                }
            }
        }
        taken
    };
    match taken {
        Err(reason) => return Some(Err(reason)),
        Ok(false) => return Some(Err(ExitReason::GuestBlocked)),
        Ok(true) => {}
    }
    let mut table = state.threads.lock().expect("guest thread table");
    table.waits.remove(&teb);
    drop(table);
    Some(match sleep.phase {
        SleepPhase::TimedOut => state.fail(teb, ERROR_TIMEOUT, 0),
        SleepPhase::Asleep | SleepPhase::Woken => Ok(1),
    })
}

/// `SleepConditionVariableSRW`: sleep on the variable, releasing the caller's
/// SRW entry in the mode the flags carry.
pub(super) fn sleep_condition_variable_srw(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    variable: u64,
    lock_address: u64,
    timeout: u32,
    flags: u32,
) -> Result<u64, ExitReason> {
    if let Some(result) = resume_sleep(state, memory, teb) {
        return result;
    }
    check_word(memory, variable)?;
    if flags & !CONDITION_VARIABLE_LOCKMODE_SHARED != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let mode = if flags == 0 {
        SrwMode::Exclusive
    } else {
        SrwMode::Shared
    };
    if !holds_srw(state, lock_address, teb, mode) {
        return unsupported();
    }
    let lock = SleepLock::Srw(lock_address, mode);
    sleep_condition(state, memory, teb, variable, lock, timeout)
}

/// Release the lock and sleep on a condition variable. Sleeping on a
/// critical section releases every recursion entry; the stored count is
/// reacquired on resume. The release and the sleeper's registration happen
/// under one synchronization-state hold: a waker acquires this lock before
/// it can signal, so no wake can land in a window where the lock is already
/// released but the sleeper is not yet on the variable (such a wake would be
/// lost and the sleeper could wait forever). A zero timeout reports the
/// timeout without releasing: the caller keeps its ownership.
pub(super) fn sleep_condition(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    variable: u64,
    lock: SleepLock,
    timeout: u32,
) -> Result<u64, ExitReason> {
    if timeout == 0 {
        return state.fail(teb, ERROR_TIMEOUT, 0);
    }
    if !state.hooks.is_attached() {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if let SleepLock::Srw(address, _) = lock {
        check_word(memory, address)?;
    }
    let deadline = state.deadline(timeout);
    {
        let mut synch = state.synch.lock().expect("guest synchronization state");
        let recursion = match lock {
            SleepLock::Section(address) => {
                release_section_entries_locked(&mut synch, memory, address, teb)?
            }
            SleepLock::Srw(address, mode) => {
                release_srw_locked(&mut synch, address, teb, mode)?;
                1
            }
        };
        let mut table = state.threads.lock().expect("guest thread table");
        let sleep = ConditionSleep {
            variable,
            lock,
            recursion,
            deadline,
            phase: SleepPhase::Asleep,
            ticket: table.ticket(),
        };
        table.waits.insert(teb, Pending::Condition(sleep));
    }
    state.wake_blocked();
    Err(ExitReason::GuestBlocked)
}

/// Continue the condition-variable sleep this thread is blocked in, if any. It
/// ends, woken or timed out, only with the lock held again.
pub(super) fn resume_sleep(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
) -> Option<Result<u64, ExitReason>> {
    let sleep = {
        let mut table = state.threads.lock().expect("guest thread table");
        let Some(Pending::Condition(sleep)) = table.waits.get(&teb) else {
            return None;
        };
        let mut sleep = *sleep;
        if sleep.phase == SleepPhase::Asleep {
            let now = state.clock.performance_count();
            if sleep.deadline.is_none_or(|deadline| now < deadline) {
                return Some(Err(ExitReason::GuestBlocked));
            }
            sleep.phase = SleepPhase::TimedOut;
            // Take the queue place `end_sleep` assigns: the sleeper's
            // pre-sleep ticket predates every waiter that queued while it
            // slept, and using it in the SRW fairness check below would let
            // the timed-out sleeper barge ahead of them
            // (docs/runtime/threads.md: the sleep "queues for the lock behind
            // the threads already waiting").
            sleep.ticket = table.end_sleep(teb, sleep.phase);
        }
        sleep
    };
    let taken = match sleep.lock {
        SleepLock::Section(address) => {
            // Reacquire every entry the sleep released: the first entry
            // waits for a free section, the rest are recursive reentries
            // by the owner and succeed immediately.
            let mut taken = Ok(true);
            for _ in 0..sleep.recursion.max(1) {
                match enter_section(state, memory, address, teb) {
                    Ok(true) => {}
                    Ok(false) => {
                        taken = Ok(false);
                        break;
                    }
                    Err(reason) => {
                        taken = Err(reason);
                        break;
                    }
                }
            }
            taken
        }
        SleepLock::Srw(address, mode) => {
            take_srw(state, memory, address, teb, mode, Some(sleep.ticket))
        }
    };
    match taken {
        Err(reason) => return Some(Err(reason)),
        Ok(false) => return Some(Err(ExitReason::GuestBlocked)),
        Ok(true) => {}
    }
    let mut table = state.threads.lock().expect("guest thread table");
    table.waits.remove(&teb);
    drop(table);
    Some(match sleep.phase {
        SleepPhase::TimedOut => state.fail(teb, ERROR_TIMEOUT, 0),
        SleepPhase::Asleep | SleepPhase::Woken => Ok(1),
    })
}

/// Opt-in address-wait trace (`XENORA_FUTEX_TRACE=1`), for discriminating
/// a guest futex wait that completed on a genuine value change from one
/// that completed on timeout, or a wake that was correctly re-blocked
/// because the watched word never moved. Sampled like the event trace:
/// the first 200 transitions per `(kind, address)`, then every 10,000th,
/// so a churny lock futex cannot flood the log. Off by default; the
/// gate is read once and the off path allocates nothing.
fn futex_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_FUTEX_TRACE").is_some_and(|v| v == "1"))
}

const FUTEX_TRACE_PARK: u8 = 0;
const FUTEX_TRACE_IMMEDIATE: u8 = 1;
const FUTEX_TRACE_VALUE_CHANGED: u8 = 2;
const FUTEX_TRACE_WOKEN_UNCHANGED: u8 = 3;
const FUTEX_TRACE_TIMEOUT: u8 = 4;
const FUTEX_TRACE_WAKE: u8 = 5;

/// Whether the `count`-th transition (1-based) for one `(kind, address)`
/// pair is logged: the first 200, then every 10,000th.
fn futex_trace_due(count: u64) -> bool {
    count <= 200 || count % 10_000 == 0
}

/// Bound on distinct `(kind, address)` trace counters (RAM2 leak hunt,
/// S29: ~100 B per distinct address, unbounded over a long run). At
/// saturation the map is cleared before inserting the new key, so memory
/// stays bounded while tracing continues; counts restart at 1, which only
/// restarts the diagnostic first-200 window — the returned bool gates an
/// `eprintln!` only, never guest behavior. Existing keys keep counting
/// normally below saturation.
const FUTEX_TRACE_MAX_KEYS: usize = 4096;

/// Advance the counter for `(kind, address)` and return its new value,
/// clearing `counts` first when a new key would exceed `max_keys`.
fn futex_trace_count_next(
    counts: &mut BTreeMap<(u8, u64), u64>,
    kind: u8,
    address: u64,
    max_keys: usize,
) -> u64 {
    let key = (kind, address);
    if !counts.contains_key(&key) && counts.len() >= max_keys {
        counts.clear();
    }
    let count = counts.entry(key).or_default();
    *count = count.saturating_add(1);
    *count
}

fn futex_trace_wanted(kind: u8, address: u64) -> bool {
    if !futex_trace_enabled() {
        return false;
    }
    static COUNTS: OnceLock<Mutex<BTreeMap<(u8, u64), u64>>> = OnceLock::new();
    let counts = COUNTS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut counts = counts.lock().expect("futex trace counters");
    let count = futex_trace_count_next(&mut counts, kind, address, FUTEX_TRACE_MAX_KEYS);
    futex_trace_due(count)
}

/// Little-endian word formed by the first `width` bytes (width 1, 2, 4 or 8).
fn futex_word(bytes: &[u8; 8], width: usize) -> u64 {
    let mut word = 0u64;
    for (index, byte) in bytes[..width].iter().enumerate() {
        word |= u64::from(*byte) << (index * 8);
    }
    word
}

/// Host address of the 4-byte aligned word containing the guest word at
/// `address`, when that whole word lies in one writable dense region.
/// Returns `(host, aligned)`; `aligned` is the guest address the word
/// registry is keyed by, so a store to any of the contained bytes (or a
/// `WakeByAddress` on any of them) overlaps the entry.
fn dense_word_host(memory: &GuestMemory, address: u64, width: usize) -> Option<(usize, u64)> {
    if width > 4 {
        return None;
    }
    let aligned = address & !3;
    let (host, guest_base, _) = memory.dense_write_span(aligned, 4)?;
    let offset = usize::try_from(aligned.checked_sub(guest_base)?).ok()?;
    Some((host.wrapping_add(offset) as usize, aligned))
}

/// The Mach ULW word a guest address wait parks on. The guard keeps the
/// [`crate::host_threads::WordWatch`] entry registered for the whole park.
struct WordPark {
    watch: &'static crate::host_threads::WordWatch,
    guard: Option<crate::host_threads::WordWatchGuard>,
    host: usize,
    aligned: u64,
    expected: u32,
}

/// Bounded ULW slice: long enough to catch a real release, short enough that
/// a token-serialized executor is not held indefinitely when the release
/// cannot run. A slice that ends without a change falls back to the
/// cooperative retry (`GuestBlocked`); even under the concurrent executor the
/// park is bounded (see [`ADDRESS_WORD_PERSISTENT_SLICES`]), so a parked slice
/// cannot hold its wave.
const ADDRESS_WORD_SLICE: Duration = Duration::from_millis(100);

/// How many bounded ULW slices a persistent address park may spend before it
/// hands the wait back to the scheduler. A wave waits for every started
/// slice, so a slice that keeps parking holds the wave and the guest thread
/// that would store its word is never dispatched; two slices (200 ms) keep
/// the Mach wait for a release that lands during the park without letting a
/// parked slice hold its wave indefinitely.
const ADDRESS_WORD_PERSISTENT_SLICES: u32 = 2;

/// `WaitOnAddress` on a dense 1/2/4-byte word: park through Mach ULW on the
/// containing 4-byte host word and re-check the guest wait state after every
/// slice.
///
/// Apple documents `os_sync_wait_on_address` as an atomic compare-and-wait:
/// a value that already differs returns immediately, but a
/// `os_sync_wake_by_address_*` issued before the waiter reaches the kernel
/// finds no waiter and is not remembered
/// (<https://developer.apple.com/documentation/os/os_sync_wait_on_address>,
/// <https://developer.apple.com/documentation/os/os_sync_wake_by_address_all>).
/// The pending entry is therefore inserted and the word registered under
/// the thread table lock (the waker takes the same lock) and the `woken`
/// flag is re-read after each slice, so a wake that lands between the
/// registration and the kernel wait delays the waiter by one slice instead
/// of losing it.
fn park_and_recheck_address(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    address: u64,
    width: usize,
    compare: [u8; 8],
    mut park: WordPark,
) -> Result<bool, ExitReason> {
    // A slice that ends without a wake or a value change hands the wait back
    // to the scheduler unless another guest thread can run during the park.
    let persistent = crate::scheduler::concurrent_execution();
    // A slice parked on a guest word must not hold its wave: the wave waits
    // for every started slice to complete, and the guest thread that would
    // store the word is only dispatched after this one returns. Bound the
    // persistent park; the woken flag and the word are still re-checked above
    // after every slice, so a release that lands during the park is never
    // lost - it only ends the wait one scheduler round-trip later.
    let mut slices = 0u32;
    loop {
        let (deadline, woken) = {
            let table = state.threads.lock().expect("guest thread table");
            match table.waits.get(&teb) {
                Some(Pending::Address(wait)) => (wait.deadline, wait.woken),
                _ => return Ok(true),
            }
        };
        if woken {
            let mut table = state.threads.lock().expect("guest thread table");
            table.waits.remove(&teb);
            return Ok(true);
        }
        let remaining =
            deadline.map(|deadline| deadline.saturating_sub(state.clock.performance_count()));
        // Under the concurrent executor the wave worker hands this blocked
        // slice back and parks on the word itself via `park_blocked_slice`
        // (woken directly by the store/`WakeByAddress` path), instead of
        // sleeping up to two 100 ms ULW slices inside the slice and stalling
        // the whole wave. Non-concurrent runs keep the bounded in-slice wait
        // below.
        if persistent {
            return Err(ExitReason::GuestBlocked);
        }
        if remaining == Some(0) {
            let mut table = state.threads.lock().expect("guest thread table");
            table.waits.remove(&teb);
            drop(table);
            return state.fail(teb, ERROR_TIMEOUT, false);
        }
        let slice = remaining
            .map(|ticks| Duration::from_nanos(ticks.saturating_mul(100)).min(ADDRESS_WORD_SLICE))
            .unwrap_or(ADDRESS_WORD_SLICE);
        // SAFETY: `dense_word_host` proved the containing 4-byte word is a
        // live, aligned dense-region word, and the guard keeps the registry
        // entry (and therefore the region storage) valid for the park.
        let word = unsafe { &*(park.host as *const AtomicU32) };
        let _ = crate::host_threads::wait_on_u32(word, park.expected, Some(slice));

        let mut table = state.threads.lock().expect("guest thread table");
        let wait = match table.waits.get(&teb) {
            Some(Pending::Address(wait)) => *wait,
            _ => return Ok(true),
        };
        let mut current = [0u8; 8];
        if let Err(error) = memory.read_bytes(address, &mut current[..width]) {
            table.waits.remove(&teb);
            return Err(fault(error));
        }
        if current[..width] != compare[..width] {
            table.waits.remove(&teb);
            return Ok(true);
        }
        if wait.woken {
            // The wake may have been issued before the kernel wait began
            // (and is then not remembered by ULW): the flag is the record.
            table.waits.remove(&teb);
            return Ok(true);
        }
        if wait
            .deadline
            .is_some_and(|deadline| state.clock.performance_count() >= deadline)
        {
            table.waits.remove(&teb);
            drop(table);
            return state.fail(teb, ERROR_TIMEOUT, false);
        }
        // A store to a neighbouring byte of the containing word wakes us
        // without changing the compared bytes. Refresh the expected word so
        // the next ULW wait compares against the current value instead of
        // returning immediately on a mismatch.
        let expected = match memory.read_u32(park.aligned) {
            Ok(expected) => expected,
            Err(error) => {
                table.waits.remove(&teb);
                return Err(fault(error));
            }
        };
        if expected != park.expected {
            park.expected = expected;
            let old = park.guard.take();
            park.guard = Some(park.watch.watch(park.aligned, park.host, expected));
            drop(old);
        }
        drop(table);
        slices += 1;
        if !persistent || slices >= ADDRESS_WORD_PERSISTENT_SLICES {
            return Err(ExitReason::GuestBlocked);
        }
    }
}

/// `WaitOnAddress`: TRUE when the address no longer holds the compared value,
/// FALSE with the last error when the wait expires or never starts. The first
/// entry of a resumed thread only completes the wait it parked in.
pub(super) fn wait_on_address(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    address: u64,
    compare: u64,
    size: u64,
    timeout: u32,
) -> Result<bool, ExitReason> {
    if let Some(result) = resume_address_wait(state, memory, teb) {
        return result.map(|woken| woken == 1);
    }
    if !matches!(size, 1 | 2 | 4 | 8) {
        return state.fail(teb, ERROR_INVALID_PARAMETER, false);
    }

    let width = size as usize;
    let mut value = [0; 8];
    let mut comparing = [0; 8];
    memory
        .read_bytes(address, &mut value[..width])
        .map_err(fault)?;
    memory
        .read_bytes(compare, &mut comparing[..width])
        .map_err(fault)?;
    if value != comparing {
        if futex_trace_wanted(FUTEX_TRACE_IMMEDIATE, address) {
            eprintln!(
                "[futex-trace] immediate teb={teb:#x} addr={address:#x} width={width} compare={:#x} current={:#x} gen={}",
                futex_word(&comparing, width),
                futex_word(&value, width),
                state.hooks.wake_generation()
            );
        }
        return Ok(true);
    }

    if timeout == 0 {
        return state.fail(teb, ERROR_TIMEOUT, false);
    }
    if !state.hooks.is_attached() {
        return state.fail(teb, ERROR_NOT_SUPPORTED, false);
    }

    let mut table = state.threads.lock().expect("guest thread table");
    // Re-check under the thread table: WakeByAddress takes the same lock, so a
    // store that landed before the waker scanned the table is seen here, and a
    // store after this check is followed by a wake that finds the park below.
    // Without this, a value change between the read above and the park would
    // be lost and the waiter could sleep forever.
    let mut current = [0; 8];
    memory
        .read_bytes(address, &mut current[..width])
        .map_err(fault)?;
    if current != comparing {
        drop(table);
        if futex_trace_wanted(FUTEX_TRACE_IMMEDIATE, address) {
            eprintln!(
                "[futex-trace] immediate teb={teb:#x} addr={address:#x} width={width} compare={:#x} current={:#x} gen={}",
                futex_word(&comparing, width),
                futex_word(&current, width),
                state.hooks.wake_generation()
            );
        }
        return Ok(true);
    }
    let pending = AddressWait {
        address,
        deadline: state.deadline(timeout),
        ticket: table.ticket(),
        woken: false,
        compare: comparing,
        size: width as u8,
    };
    table.waits.insert(teb, Pending::Address(pending));
    // Dense 1/2/4-byte words park through Mach ULW by default: register the
    // containing host word while the thread table is still held, so a
    // `WakeByAddress` (which takes the same lock and then wakes the registry)
    // cannot pass between the pending insert and the registration.
    let park = if width <= 4 {
        match (
            dense_word_host(memory, address, width),
            crate::host_threads::WordWatch::global(),
        ) {
            (Some((host, aligned)), Some(watch)) => {
                memory.read_u32(aligned).ok().map(|expected| WordPark {
                    watch,
                    guard: Some(watch.watch(aligned, host, expected)),
                    host,
                    aligned,
                    expected,
                })
            }
            _ => None,
        }
    } else {
        None
    };
    drop(table);
    if futex_trace_wanted(FUTEX_TRACE_PARK, address) {
        eprintln!(
            "[futex-trace] park teb={teb:#x} addr={address:#x} width={width} compare={:#x} timeout={timeout} gen={}",
            futex_word(&comparing, width),
            state.hooks.wake_generation()
        );
    }
    match park {
        Some(park) => park_and_recheck_address(state, memory, teb, address, width, comparing, park),
        None => Err(ExitReason::GuestBlocked),
    }
}

/// `WakeByAddressSingle` and `WakeByAddressAll`: wake one or every wait parked
/// on the address. Waking never fails, as the contract documents.
pub(super) fn wake_by_address(state: &ServicesState, address: u64, all: bool) {
    if futex_trace_wanted(FUTEX_TRACE_WAKE, address) {
        eprintln!(
            "[futex-trace] wake addr={address:#x} all={all} gen={}",
            state.hooks.wake_generation()
        );
    }
    state.wake_address(address, all);
}

fn resume_address_wait(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
) -> Option<Result<u64, ExitReason>> {
    let wait = {
        let table = state.threads.lock().expect("guest thread table");
        match table.waits.get(&teb) {
            Some(Pending::Address(wait)) => *wait,
            _ => return None,
        }
    };
    // Re-read the watched word: a host-side publication (fence cell sync
    // by the graphics pump) completes the wait even when no guest
    // WakeByAddress call arrives. This mirrors the reference model
    // (store-then-WakeByAddressAll at publication, re-read after wake).
    let width = wait.size as usize;
    let mut current = [0u8; 8];
    if let Err(error) = memory.read_bytes(wait.address, &mut current[..width]) {
        return Some(Err(fault(error)));
    }
    if current[..width] != wait.compare[..width] {
        let mut table = state.threads.lock().expect("guest thread table");
        table.waits.remove(&teb);
        drop(table);
        if futex_trace_wanted(FUTEX_TRACE_VALUE_CHANGED, wait.address) {
            eprintln!(
                "[futex-trace] value-changed teb={teb:#x} addr={:#x} width={width} compare={:#x} current={:#x} woken={} gen={}",
                wait.address,
                futex_word(&wait.compare, width),
                futex_word(&current, width),
                wait.woken,
                state.hooks.wake_generation()
            );
        }
        return Some(Ok(1));
    }
    if wait.woken {
        // A wake always returns the waiter to the guest, even when the word
        // still holds the compared value: the caller re-checks and re-waits.
        // Clearing the flag and re-blocking here silently consumed the wake
        // (the Wine trace of the title's wait manager shows thousands of
        // RtlWaitOnAddress returns, each followed by a fresh wait), and a
        // setter landing between the re-read and the re-park lost its signal.
        // A woken waiter still honors a bounded wait's deadline: `wake_address`
        // never marks an expired waiter, so a set flag proves the wake was
        // issued before the deadline even when this retry runs after it.
        // The pending entry is consumed so the guest's next WaitOnAddress
        // starts a fresh registration.
        let mut table = state.threads.lock().expect("guest thread table");
        table.waits.remove(&teb);
        drop(table);
        if futex_trace_wanted(FUTEX_TRACE_WOKEN_UNCHANGED, wait.address) {
            eprintln!(
                "[futex-trace] woken-unchanged-return teb={teb:#x} addr={:#x} width={width} value={:#x} gen={}",
                wait.address,
                futex_word(&current, width),
                state.hooks.wake_generation()
            );
        }
        return Some(Ok(1));
    }
    // Bounded waits expire on the injected clock: a waiter that was neither
    // woken nor observed a changed word by its deadline reports the timeout
    // to the guest, which re-checks and may re-wait (the title polls with
    // 13 ms and 5 s bounds far more often than it is woken).
    if wait
        .deadline
        .is_none_or(|deadline| state.clock.performance_count() < deadline)
    {
        return Some(Err(ExitReason::GuestBlocked));
    }
    // The reads above (the pending copy, the watched word, the clock) are not
    // taken under the thread-table hold, so a wake or a store can land between
    // them and this timeout decision. Re-check both under the same hold
    // `wake_address` takes before it marks a waiter: a wake flag set there was
    // issued before the deadline (`wake_address` never marks an expired
    // waiter) and a changed word completes the wait, so neither may be
    // silently turned into a timeout.
    let mut table = state.threads.lock().expect("guest thread table");
    let wait = match table.waits.get(&teb) {
        Some(Pending::Address(wait)) => *wait,
        // Another path already consumed the entry; its outcome stands.
        _ => return Some(Ok(1)),
    };
    let width = wait.size as usize;
    let mut current = [0u8; 8];
    if let Err(error) = memory.read_bytes(wait.address, &mut current[..width]) {
        table.waits.remove(&teb);
        return Some(Err(fault(error)));
    }
    if wait.woken || current[..width] != wait.compare[..width] {
        table.waits.remove(&teb);
        return Some(Ok(1));
    }
    table.waits.remove(&teb);
    drop(table);
    if futex_trace_wanted(FUTEX_TRACE_TIMEOUT, wait.address) {
        eprintln!(
            "[futex-trace] timeout-complete teb={teb:#x} addr={:#x} width={width} value={:#x} gen={}",
            wait.address,
            futex_word(&current, width),
            state.hooks.wake_generation()
        );
    }
    Some(state.fail(teb, ERROR_TIMEOUT, 0))
}

/// Block until another thread's one-time initialization ends. Waiting for the
/// calling thread's own, or for one the runtime did not begin, is a guest error.
/// Callers hold the synch lock: the `Pending::InitOnce` registration lands
/// under that hold (lock order synch -> threads, as in
/// `enter_section_blocking`), so a racing `InitOnceComplete` cannot publish
/// completion and fire its wake between the pending check and the park, and
/// the scheduler's `WaitProbe::InitOnce` probe (fed by `init_once_owner`)
/// can confirm the waiter once completion lands — the same rescue a
/// generation bump consumed during the park would otherwise deny an
/// INFINITE waiter. Without an attached scheduler there is no probe to
/// register for, and `blocked` keeps its unsupported fault.
fn wait_for_once<T>(
    state: &ServicesState,
    owner: Option<&u64>,
    teb: u64,
    once: u64,
) -> Result<T, ExitReason> {
    match owner {
        Some(&owner) if owner != teb => {
            if state.hooks.is_attached() {
                let mut table = state.threads.lock().expect("guest thread table");
                table.waits.insert(teb, Pending::InitOnce { once });
            }
            blocked(state)
        }
        _ => unsupported(),
    }
}

/// Drop a `Pending::InitOnce` park for `once` after the caller observes
/// completion on its retry, mirroring the section park cleanup in
/// `enter_section_blocking`.
fn clear_init_once_park(state: &ServicesState, teb: u64, once: u64) {
    let mut table = state.threads.lock().expect("guest thread table");
    if matches!(table.waits.get(&teb), Some(Pending::InitOnce { once: parked }) if *parked == once)
    {
        table.waits.remove(&teb);
    }
}

pub(super) fn init_once_begin_initialize(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    once: u64,
    flags: u32,
    pending: u64,
    context: u64,
) -> Result<u32, ExitReason> {
    if flags & !(INIT_ONCE_CHECK_ONLY | INIT_ONCE_ASYNC) != 0 || pending == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    // INIT_ONCE_ASYNC (2) cannot be combined with INIT_ONCE_CHECK_ONLY (1):
    // a check-only call never starts or waits on an initialization.
    if flags & INIT_ONCE_ASYNC != 0 && flags & INIT_ONCE_CHECK_ONLY != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    // Validate the cell without the read-modify-write `check_word` does: under
    // a concurrent executor that write-back could clobber a completion
    // published between the read and the write.
    memory.check_write(once, 8).map_err(fault)?;
    let mut synch = state.synch.lock().expect("guest synchronization state");
    // Read the cell under the same lock every transition of it takes: an
    // unlocked read can be stale (another thread began or completed in
    // between), and a stale zero would let two threads begin the same
    // initialization. The pending map is authoritative for "in progress"
    // even when this thread's memory view has not observed the cell write.
    let mut value = memory.read_u64(once).map_err(fault)?;
    if value & INIT_ONCE_CTX_RESERVED_MASK == 0 && synch.init_once_pending.contains_key(&once) {
        value = INIT_ONCE_PENDING;
    }
    let pending_here = synch.init_once_pending.contains_key(&once);
    match value & INIT_ONCE_CTX_RESERVED_MASK {
        INIT_ONCE_COMPLETE => {
            memory.check_write(pending, 4).map_err(fault)?;
            if context != 0 {
                memory.check_write(context, 8).map_err(fault)?;
                memory
                    .write_u64(context, value & !INIT_ONCE_CTX_RESERVED_MASK)
                    .map_err(fault)?;
            }
            memory.write_u32(pending, 0).map_err(fault)?;
            clear_init_once_park(state, teb, once);
            Ok(1)
        }
        _ if flags & INIT_ONCE_CHECK_ONLY != 0
            && (value == 0 || (value == INIT_ONCE_PENDING && pending_here)) =>
        {
            state.fail(teb, ERROR_GEN_FAILURE, 0)
        }
        0 if value == 0 => {
            if synch.init_once_pending.len() >= MAX_PENDING_INIT_ONCE {
                return unsupported();
            }
            memory.write_u32(pending, 1).map_err(fault)?;
            memory.write_u64(once, INIT_ONCE_PENDING).map_err(fault)?;
            synch.init_once_pending.insert(once, teb);
            Ok(1)
        }
        // Async begin while another thread's initialization is in flight:
        // succeed at once without parking and without taking ownership
        // (*fPending = FALSE), exactly as the documented contract states.
        // The synchronous arm below parks instead.
        INIT_ONCE_PENDING
            if value == INIT_ONCE_PENDING && pending_here && flags & INIT_ONCE_ASYNC != 0 =>
        {
            memory.check_write(pending, 4).map_err(fault)?;
            memory.write_u32(pending, 0).map_err(fault)?;
            Ok(1)
        }
        INIT_ONCE_PENDING if value == INIT_ONCE_PENDING => {
            if synch.init_once_handoff.get(&once) == Some(&teb) {
                // Ownership was handed to this waiter after the previous
                // initializer failed: run the initialization ourselves.
                synch.init_once_handoff.remove(&once);
                memory.check_write(pending, 4).map_err(fault)?;
                memory.write_u32(pending, 1).map_err(fault)?;
                clear_init_once_park(state, teb, once);
                Ok(1)
            } else {
                wait_for_once(state, synch.init_once_pending.get(&once), teb, once)
            }
        }
        _ => unsupported(),
    }
}

/// `InitOnceComplete`: finish the pending initialization the caller owns,
/// publishing the context or failing back to the zero state.
pub(super) fn init_once_complete(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    once: u64,
    flags: u32,
    context: u64,
) -> Result<u32, ExitReason> {
    if flags & !(INIT_ONCE_ASYNC | INIT_ONCE_INIT_FAILED) != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    // INIT_ONCE_ASYNC is accepted here alongside INIT_ONCE_INIT_FAILED: it
    // only records that the initialization was begun asynchronously, which
    // changes nothing about publishing or waking the waiters below.
    let failed = flags & INIT_ONCE_INIT_FAILED != 0;
    if context & INIT_ONCE_CTX_RESERVED_MASK != 0 || (failed && context != 0) {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    memory.check_write(once, 8).map_err(fault)?;
    let mut synch = state.synch.lock().expect("guest synchronization state");
    // The cell is read under the lock that guards every transition of it:
    // an unlocked read could be stale against a concurrent begin/complete.
    let value = memory.read_u64(once).map_err(fault)?;
    if value != INIT_ONCE_PENDING || synch.init_once_pending.get(&once) != Some(&teb) {
        return state.fail(teb, ERROR_GEN_FAILURE, 0);
    }
    let next = if failed {
        0
    } else {
        context | INIT_ONCE_COMPLETE
    };
    memory.write_u64(once, next).map_err(fault)?;
    synch.init_once_pending.remove(&once);
    synch.init_once_handoff.remove(&once);
    drop(synch);
    state.wake_blocked();
    Ok(1)
}

/// `InitOnceExecuteOnce`: the callback form - run the initializer through the
/// task machinery when the cell is fresh, observe completion when it is not.
#[allow(clippy::too_many_arguments)] // Mirrors the guest callback ABI.
pub(super) fn init_once_execute_once(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    scratch: u64,
    once: u64,
    initializer: u64,
    parameter: u64,
    context: u64,
) -> Result<CallbackStart, ExitReason> {
    memory.check_write(once, 8).map_err(fault)?;
    let value = memory.read_u64(once).map_err(fault)?;
    if value & INIT_ONCE_CTX_RESERVED_MASK == INIT_ONCE_COMPLETE {
        if context != 0 {
            memory
                .write_u64(context, value & !INIT_ONCE_CTX_RESERVED_MASK)
                .map_err(fault)?;
        }
        clear_init_once_park(state, teb, once);
        return Ok(CallbackStart::Return(1));
    }
    let mut synch = state.synch.lock().expect("guest synchronization state");
    // Re-read under the lock: the unlocked value above may be stale, and a
    // stale zero would start a second initialization of the same cell. The
    // pending map is authoritative for "in progress" even when this thread's
    // memory view has not observed the cell write.
    let mut value = memory.read_u64(once).map_err(fault)?;
    if value & INIT_ONCE_CTX_RESERVED_MASK == 0 && synch.init_once_pending.contains_key(&once) {
        value = INIT_ONCE_PENDING;
    }
    // Ownership handed to this waiter after a failed initialization: it runs
    // the initializer now instead of waiting on a cell it owns.
    let handed_over =
        value == INIT_ONCE_PENDING && synch.init_once_handoff.get(&once) == Some(&teb);
    if value == INIT_ONCE_PENDING && !handed_over {
        return wait_for_once(state, synch.init_once_pending.get(&once), teb, once);
    }
    if value != 0 && value != INIT_ONCE_PENDING {
        return unsupported();
    }
    if !handed_over && synch.init_once_pending.len() >= MAX_PENDING_INIT_ONCE {
        return unsupported();
    }
    memory.fetch_instruction_byte(initializer).map_err(fault)?;
    if context != 0 {
        memory.check_write(context, 8).map_err(fault)?;
    }
    memory.write_u64(scratch, 0).map_err(fault)?;
    // Publish only after every preflight succeeded: a faulting initializer or
    // context address must leave the cell untouched and nothing pending.
    if !handed_over {
        memory.write_u64(once, INIT_ONCE_PENDING).map_err(fault)?;
        synch.init_once_pending.insert(once, teb);
    } else {
        synch.init_once_handoff.remove(&once);
        clear_init_once_park(state, teb, once);
    }
    Ok(CallbackStart::Call {
        task: Box::new(InitOnceExecution {
            state: Arc::clone(state),
            once,
            context,
            scratch,
        }),
        entry: initializer,
        args: [once, parameter, scratch, 0],
    })
}

/// `InitOnceInitialize`: zero the caller's cell. Reinitializing one with a
/// pending initialization is the documented unsupported case.
pub(super) fn init_once_initialize(
    state: &ServicesState,
    memory: &mut GuestMemory,
    once: u64,
) -> Result<(), ExitReason> {
    memory.check_write(once, 8).map_err(fault)?;
    let synch = state.synch.lock().expect("guest synchronization state");
    if synch.init_once_pending.contains_key(&once) {
        return unsupported();
    }
    memory.write_u64(once, 0).map_err(fault)?;
    Ok(())
}

pub(super) fn initialize_slist_head_typed(
    memory: &mut crate::memory::GuestMemory,
    header: u64,
) -> Result<u64, ExitReason> {
    read_slist(memory, header)?;
    write_slist(memory, header, 0, 0, 0)?;
    Ok(0)
}

/// QueryDepthSList answers the depth field exactly as documented.
pub(super) fn query_depth_slist_typed(
    memory: &mut crate::memory::GuestMemory,
    header: u64,
) -> Result<u64, ExitReason> {
    Ok(read_slist(memory, header)?.0)
}

/// InterlockedPushEntrySList pushes one entry. Services run one at a time,
/// which makes each list update atomic with respect to other services.
pub(super) fn interlocked_push_entry_slist_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    header: u64,
    entry: u64,
) -> Result<u64, ExitReason> {
    let _serial = state.synch.lock().expect("guest synchronization state");
    let (depth, sequence, first) = read_slist(memory, header)?;
    if entry == 0 || !entry.is_multiple_of(SLIST_ALIGNMENT) || depth == SLIST_MAX_DEPTH {
        return unsupported();
    }
    memory.write_u64(entry, first).map_err(fault)?;
    write_slist(
        memory,
        header,
        depth + 1,
        (sequence + 1) & 0xffff_ffff_ffff,
        entry,
    )?;
    Ok(first)
}

/// InterlockedPopEntrySList pops one entry, answering null on an empty list
/// exactly as documented.
pub(super) fn interlocked_pop_entry_slist_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    header: u64,
) -> Result<u64, ExitReason> {
    let _serial = state.synch.lock().expect("guest synchronization state");
    let (depth, sequence, first) = read_slist(memory, header)?;
    if first == 0 {
        return Ok(0);
    }
    let next = memory.read_u64(first).map_err(fault)?;
    if !next.is_multiple_of(SLIST_ALIGNMENT) || depth == 0 {
        return unsupported();
    }
    write_slist(memory, header, depth - 1, sequence, next)?;
    Ok(first)
}

/// InterlockedFlushSList removes every entry exactly as documented.
pub(super) fn interlocked_flush_slist_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    header: u64,
) -> Result<u64, ExitReason> {
    let _serial = state.synch.lock().expect("guest synchronization state");
    let (_, sequence, first) = read_slist(memory, header)?;
    write_slist(memory, header, 0, sequence, 0)?;
    Ok(first)
}

/// Guest TLS-array slot count physically present per thread (the static
/// array is `TLS_ARRAY_SIZE` bytes = 512 slots); dynamic indexes at or
/// beyond it stay host-only and are never mirrored.
const TLS_GUEST_SLOTS: u32 = 512;

/// The caller thread's guest TLS array base (`TEB+0x58`), when mapped.
fn tls_guest_array(memory: &GuestMemory, teb: u64) -> Option<u64> {
    let array = memory.read_u64(teb + 0x58).ok()?;
    (array != 0).then_some(array)
}

/// Mirror one dynamic-TLS value into the caller's guest TLS array so
/// guest code reading `gs:[0x58]` directly sees `TlsSetValue` writes
/// (and vice versa). Best-effort: unmapped arrays leave the host map
/// authoritative.
fn tls_mirror_set(memory: &mut GuestMemory, teb: u64, index: u32, value: u64) {
    if index >= TLS_GUEST_SLOTS {
        return;
    }
    if let Some(array) = tls_guest_array(memory, teb) {
        let _ = memory.write_u64_bypass(array + u64::from(index) * 8, value);
    }
}

/// `TlsAlloc`: allocate a slot index, clearing any leftover values of a
/// recycled one. Static (initial) TLS indexes reserved in guest memory
/// are skipped, and guest-mirrorable slots (< 512) are preferred.
pub(super) fn tls_alloc(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
) -> Result<u64, ExitReason> {
    let mut synch = state.synch.lock().expect("guest synchronization state");
    let free =
        |i: &u32| !synch.tls_allocated.contains_key(i) && !memory.runtime_tls_index_in_use(*i);
    let Some(index) = (0..TLS_GUEST_SLOTS.min(TLS_MAX_INDEXES))
        .find(&free)
        .or_else(|| (TLS_GUEST_SLOTS..TLS_MAX_INDEXES).find(&free))
    else {
        drop(synch);
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, TLS_OUT_OF_INDEXES);
    };
    synch.tls_allocated.insert(index, ());
    synch.tls_values.retain(|&(_, slot), _| slot != index);
    Ok(u64::from(index))
}

/// `TlsFree`: release a slot and every thread's value in it.
pub(super) fn tls_free(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    index: u32,
) -> Result<u32, ExitReason> {
    let mut synch = state.synch.lock().expect("guest synchronization state");
    if synch.tls_allocated.remove(&index).is_none() {
        drop(synch);
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    synch.tls_values.retain(|&(_, slot), _| slot != index);
    drop(synch);
    if index < TLS_GUEST_SLOTS {
        let tebs: Vec<u64> = {
            let table = state.threads.lock().expect("guest thread table");
            table.thread_tebs()
        };
        for thread_teb in tebs {
            tls_mirror_set(memory, thread_teb, index, 0);
        }
    }
    Ok(1)
}

/// `TlsGetValue`: the caller thread's value, clearing the last error on
/// success so a zero value is distinguishable.
pub(super) fn tls_get_value(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    index: u32,
) -> Result<u64, ExitReason> {
    let value = tls_read_through(state, memory, teb, index);
    let Some(value) = value else {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    };
    // A successful call clears the last error, so zero is distinguishable.
    state.set_last_error(teb, 0);
    Ok(value)
}

/// `TlsGetValue2`: the same read, leaving the last error untouched in both
/// the empty-slot and the invalid-index cases.
pub(super) fn tls_get_value2(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    index: u32,
) -> Result<u64, ExitReason> {
    // A zero return can mean either an empty slot or an invalid index.
    // This API leaves the thread's last error untouched in both cases.
    let value = tls_read_through(state, memory, teb, index);
    Ok(value.unwrap_or(0))
}

/// Read a dynamic TLS value, preferring the guest TLS array (which guest
/// code may write directly) and keeping the host map in sync.
fn tls_read_through(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    index: u32,
) -> Option<u64> {
    let allocated = {
        let synch = state.synch.lock().expect("guest synchronization state");
        synch.tls_allocated.contains_key(&index)
    };
    if !allocated {
        return None;
    }
    if index < TLS_GUEST_SLOTS
        && let Some(array) = tls_guest_array(memory, teb)
        && let Ok(guest_value) = memory.read_u64(array + u64::from(index) * 8)
    {
        let mut synch = state.synch.lock().expect("guest synchronization state");
        if guest_value == 0 {
            synch.tls_values.remove(&(teb, index));
        } else {
            synch.tls_values.insert((teb, index), guest_value);
        }
        return Some(guest_value);
    }
    state
        .synch
        .lock()
        .expect("guest synchronization state")
        .tls_value(teb, index)
}

/// `TlsSetValue`: write the caller thread's value, zero clearing the slot.
/// The value is also mirrored into the caller's guest TLS array.
pub(super) fn tls_set_value(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    index: u32,
    value: u64,
) -> Result<u32, ExitReason> {
    let mut synch = state.synch.lock().expect("guest synchronization state");
    if !synch.tls_allocated.contains_key(&index) {
        drop(synch);
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if value == 0 {
        synch.tls_values.remove(&(teb, index));
    } else {
        synch.tls_values.insert((teb, index), value);
    }
    drop(synch);
    tls_mirror_set(memory, teb, index, value);
    Ok(1)
}

/// `FlsAlloc`: allocate a fiber slot carrying its cleanup callback.
pub(super) fn fls_alloc(state: &ServicesState, teb: u64, callback: u64) -> Result<u64, ExitReason> {
    let mut synch = state.synch.lock().expect("guest synchronization state");
    let Some(index) = (0..FLS_MAX_INDEXES).find(|i| !synch.fls_slots.contains_key(i)) else {
        drop(synch);
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, FLS_OUT_OF_INDEXES);
    };
    synch.fls_slots.insert(index, FlsSlot { callback });
    synch.fls_values.retain(|&(_, slot), _| slot != index);
    Ok(u64::from(index))
}

/// `FlsGetValue`: the caller thread's fiber value, clearing the last error
/// on success exactly as the TLS read does.
pub(super) fn fls_get_value(
    state: &ServicesState,
    teb: u64,
    index: u32,
) -> Result<u64, ExitReason> {
    let synch = state.synch.lock().expect("guest synchronization state");
    if !synch.fls_slots.contains_key(&index) {
        drop(synch);
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let value = synch.fls_values.get(&(teb, index)).copied().unwrap_or(0);
    drop(synch);
    state.set_last_error(teb, 0);
    Ok(value)
}

/// `FlsSetValue`: write the caller thread's fiber value, zero clearing the
/// slot.
pub(super) fn fls_set_value(
    state: &ServicesState,
    teb: u64,
    index: u32,
    value: u64,
) -> Result<u32, ExitReason> {
    let mut synch = state.synch.lock().expect("guest synchronization state");
    if !synch.fls_slots.contains_key(&index) {
        drop(synch);
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if value == 0 {
        synch.fls_values.remove(&(teb, index));
    } else {
        synch.fls_values.insert((teb, index), value);
    }
    Ok(1)
}

/// `FlsFree`: release the slot, then run its cleanup callback for each
/// thread's nonnull value through the task machinery. The slot is released
/// first; the callbacks then run in TEB order on the calling thread.
pub(super) fn fls_free(
    state: &Arc<ServicesState>,
    teb: u64,
    index: u32,
) -> Result<CallbackStart, ExitReason> {
    let mut synch = state.synch.lock().expect("guest synchronization state");
    let Some(slot) = synch.fls_slots.remove(&index) else {
        drop(synch);
        state.fail(teb, ERROR_INVALID_PARAMETER, 0)?;
        return Ok(CallbackStart::Return(0));
    };
    // The slot is released first; its callback then receives each
    // thread's nonnull value, in TEB order, on the calling thread.
    let mut values = Vec::new();
    synch.fls_values.retain(|&(_, key), value| {
        if key == index && slot.callback != 0 {
            values.push(*value);
        }
        key != index
    });
    drop(synch);
    let mut values = values.into_iter();
    let Some(first) = values.next() else {
        return Ok(CallbackStart::Return(1));
    };
    Ok(CallbackStart::Call {
        task: Box::new(FlsCleanup {
            callback: slot.callback,
            values,
        }),
        entry: slot.callback,
        args: [first, 0, 0, 0],
    })
}

pub(super) fn phoenix_destroy_private_type_names(
    state: &ServicesState,
    memory: &mut GuestMemory,
    header: u64,
) -> Result<u64, ExitReason> {
    let _serial = state.synch.lock().expect("guest synchronization state");
    let (depth, sequence, first) = read_slist(memory, header)?;
    memory.validate_access(header, 16, "write").map_err(fault)?;
    if depth == 0 {
        if first != 0 {
            return unsupported();
        }
        return Ok(0);
    }
    let Some(heap) = memory.phoenix_private_heap(false) else {
        return unsupported();
    };
    let mut nodes = Vec::with_capacity(depth as usize);
    let mut seen = std::collections::BTreeSet::new();
    let mut current = first;
    for _ in 0..depth {
        if current == 0
            || !current.is_multiple_of(16)
            || !seen.insert(current)
            || memory
                .heap_allocation_size(heap, current)
                .is_none_or(|size| size < 8)
        {
            return unsupported();
        }
        let size = memory
            .heap_allocation_size(heap, current)
            .expect("validated allocation") as u64;
        if header < current.saturating_add(size) && current < header.saturating_add(16) {
            return unsupported();
        }
        nodes.push(current);
        current = memory.read_u64(current).map_err(fault)?;
    }
    if current != 0 {
        return unsupported();
    }
    write_slist(memory, header, 0, sequence, 0)?;
    for node in nodes {
        if !memory.release_heap_allocation(heap, node) {
            return unsupported();
        }
    }
    Ok(0)
}

#[cfg(test)]
mod phoenix_xvii_batch02_synch_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    #[test]
    fn phoenix_xvii_batch02_section_fault_preserves_ownership() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(initialize_section(&state, &mut memory, 0x10000, 0).unwrap());
        // A separate guest memory is deliberately missing the mirrored cell.
        // The service must not change its ownership record on the failed write.
        let mut missing = GuestMemory::new();
        assert!(enter_section(&state, &mut missing, 0x10000, 1).is_err());
        assert!(enter_section(&state, &mut memory, 0x10000, 2).unwrap());
        assert!(leave_section(&state, &mut missing, 0x10000, 2).is_err());
        assert!(!enter_section(&state, &mut memory, 0x10000, 1).unwrap());
        leave_section(&state, &mut memory, 0x10000, 2).unwrap();
        assert!(enter_section(&state, &mut memory, 0x10000, 1).unwrap());
    }

    #[test]
    fn sleep_condition_variable_cs_releases_and_reacquires_all_recursion() {
        use crate::cpu::CpuState;

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(initialize_section(&state, &mut memory, 0x10000, 0).unwrap());
        let main = CpuState {
            gs_base: 1,
            ..CpuState::default()
        };
        state.attach_scheduler(&main, &memory).unwrap();
        // Hold the section twice, then sleep: both entries must be
        // released, so another thread can enter while this one sleeps.
        assert!(enter_section(&state, &mut memory, 0x10000, 1).unwrap());
        assert!(enter_section(&state, &mut memory, 0x10000, 1).unwrap());
        assert_eq!(memory.read_u32(0x10000 + CS_RECURSION), Ok(2));
        assert_eq!(
            sleep_condition_variable_cs(&state, &mut memory, 1, 0x10100, 0x10000, u32::MAX),
            Err(ExitReason::GuestBlocked)
        );
        assert_eq!(memory.read_u32(0x10000 + CS_RECURSION), Ok(0));
        assert_eq!(memory.read_u64(0x10000 + CS_OWNER), Ok(0));
        assert!(enter_section(&state, &mut memory, 0x10000, 2).unwrap());
        leave_section(&state, &mut memory, 0x10000, 2).unwrap();
        // The wake bumps the hooks generation directly: consuming the
        // switch flag afterwards must not lose the bump.
        let generation = state.hooks.wake_generation();
        state.wake_condition(0x10100, false);
        state.hooks.take_switch();
        assert!(state.hooks.wake_generation() > generation);
        // Resume reacquires both entries before returning success.
        assert_eq!(
            sleep_condition_variable_cs(&state, &mut memory, 1, 0x10100, 0x10000, u32::MAX),
            Ok(1)
        );
        assert_eq!(memory.read_u32(0x10000 + CS_RECURSION), Ok(2));
        assert_eq!(
            memory.read_u64(0x10000 + CS_OWNER),
            Ok(u64::from(state.thread_id_of(1)))
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn phoenix_xvii_batch02_init_once_preflight_does_not_publish_pending() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x20000, 1, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        assert!(
            init_once_execute_once(
                &state,
                &mut memory,
                1,
                0x10008,
                0x10000,
                0x20000,
                0,
                0x30000
            )
            .is_err()
        );
        assert_eq!(memory.read_u64(0x10000), Ok(0));
        assert!(state.synch.lock().unwrap().init_once_pending.is_empty());
        assert!(
            init_once_execute_once(&state, &mut memory, 1, 0x10008, 0x10000, 0x30000, 0, 0)
                .is_err()
        );
        assert_eq!(memory.read_u64(0x10000), Ok(0));
        assert!(state.synch.lock().unwrap().init_once_pending.is_empty());
        assert!(matches!(
            init_once_execute_once(
                &state,
                &mut memory,
                1,
                0x10008,
                0x10000,
                0x20000,
                0,
                0x10010
            ),
            Ok(CallbackStart::Call { .. })
        ));
        assert_eq!(memory.read_u64(0x10000), Ok(INIT_ONCE_PENDING));
    }

    #[test]
    fn phoenix_xvii_batch02_init_once_scratch_fault_does_not_publish_pending() {
        // The last preflight step is the scratch zeroing write. A fault
        // there must leave the cell and the pending map as untouched as
        // an initializer or context fault: a published pending entry
        // whose owner never ran the initializer would strand every
        // waiter on the cell.
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x20000, 1, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        assert!(
            init_once_execute_once(
                &state,
                &mut memory,
                1,
                0x40000, // unmapped scratch
                0x10000,
                0x20000,
                0,
                0
            )
            .is_err()
        );
        assert_eq!(memory.read_u64(0x10000), Ok(0));
        assert!(state.synch.lock().unwrap().init_once_pending.is_empty());
        // The cell stays usable: the same call with a mapped scratch
        // publishes the pending state and starts the initializer.
        assert!(matches!(
            init_once_execute_once(&state, &mut memory, 1, 0x10008, 0x10000, 0x20000, 0, 0),
            Ok(CallbackStart::Call { .. })
        ));
        assert_eq!(memory.read_u64(0x10000), Ok(INIT_ONCE_PENDING));
    }
}

#[cfg(test)]
mod phoenix_xvii_batch04_sync_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    #[test]
    fn phoenix_xvii_batch04_spin_fault_keeps_prior_value() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(initialize_section(&state, &mut memory, 0x10000, 7).unwrap());
        let mut missing = GuestMemory::new();
        assert!(set_critical_section_spin_count(&state, &mut missing, 0x10000, 19).is_err());
        assert_eq!(
            set_critical_section_spin_count(&state, &mut memory, 0x10000, 23),
            Ok(7)
        );
        assert_eq!(memory.read_u64(0x10000 + CS_SPIN), Ok(23));
    }
}

#[cfg(test)]
mod futex_trace_tests {
    use super::*;

    #[test]
    fn futex_trace_due_logs_first_200_then_every_10000th() {
        assert!(futex_trace_due(1));
        assert!(futex_trace_due(200));
        assert!(!futex_trace_due(201));
        assert!(!futex_trace_due(9_999));
        assert!(futex_trace_due(10_000));
        assert!(!futex_trace_due(10_001));
        assert!(futex_trace_due(20_000));
    }

    #[test]
    fn futex_word_reads_only_the_watched_width() {
        let bytes = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        assert_eq!(futex_word(&bytes, 1), 0x01);
        assert_eq!(futex_word(&bytes, 2), 0x0201);
        assert_eq!(futex_word(&bytes, 4), 0x0403_0201);
        assert_eq!(futex_word(&bytes, 8), 0x0807_0605_0403_0201);
    }

    #[test]
    fn futex_trace_count_next_caps_distinct_keys_and_restarts_counts() {
        let mut counts: BTreeMap<(u8, u64), u64> = BTreeMap::new();
        // Existing keys count normally up to saturation.
        assert_eq!(futex_trace_count_next(&mut counts, 0, 0x1000, 2), 1);
        assert_eq!(futex_trace_count_next(&mut counts, 0, 0x1000, 2), 2);
        assert_eq!(futex_trace_count_next(&mut counts, 0, 0x2000, 2), 1);
        assert_eq!(counts.len(), 2);
        // A new key at saturation clears the map, then counts from 1:
        // bounded memory, and the previously hot key restarts its window.
        assert_eq!(futex_trace_count_next(&mut counts, 0, 0x3000, 2), 1);
        assert_eq!(counts.len(), 1);
        assert_eq!(futex_trace_count_next(&mut counts, 0, 0x1000, 2), 1);
        // The production cap must stay a small fixed bound.
        assert_eq!(FUTEX_TRACE_MAX_KEYS, 4096);
    }

    #[test]
    fn futex_trace_is_off_unless_the_environment_asks_for_it() {
        // The shared test process must not have opted in; when it has,
        // this assertion is not meaningful and the gate itself (read
        // once into a OnceLock) is the mechanism under test elsewhere.
        if std::env::var_os("XENORA_FUTEX_TRACE").is_none() {
            assert!(!futex_trace_enabled());
            assert!(!futex_trace_wanted(FUTEX_TRACE_PARK, 0x1000));
        }
    }
}

#[cfg(test)]
mod critical_section_wake_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    pub(super) const SECTION: u64 = 0x10000;

    pub(super) fn attached_state() -> (Arc<ServicesState>, GuestMemory) {
        attached_state_with_spin(0)
    }

    fn attached_state_with_spin(spin: u64) -> (Arc<ServicesState>, GuestMemory) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(SECTION, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(initialize_section(&state, &mut memory, SECTION, spin).unwrap());
        let main = CpuState {
            gs_base: 1,
            ..CpuState::default()
        };
        state.attach_scheduler(&main, &memory).unwrap();
        (state, memory)
    }

    fn section_pending(state: &ServicesState, teb: u64) -> bool {
        matches!(
            state.threads.lock().unwrap().waits.get(&teb),
            Some(Pending::Section { lock: SECTION })
        )
    }

    #[test]
    fn contended_release_wakes_waiter_promptly() {
        let (state, mut memory) = attached_state();
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        // Second thread parks inside EnterCriticalSection.
        assert_eq!(
            enter_critical_section(&state, &mut memory, 2, SECTION),
            Err(ExitReason::GuestBlocked)
        );
        assert!(section_pending(&state, 2));
        // The waiter's run state is still Ready here (the scheduler has
        // not run to mark it Blocked); the release must still bump the
        // wake generation so the retry is next-turn, not probe-interval.
        let generation = state.hooks.wake_generation();
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert!(
            state.hooks.wake_generation() > generation,
            "release to free must bump the wake generation"
        );
        // The woken waiter re-checks under the synch lock and takes the
        // section exactly once.
        assert_eq!(
            enter_critical_section(&state, &mut memory, 2, SECTION),
            Ok(())
        );
        assert!(!section_pending(&state, 2));
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(1));
        assert_eq!(
            memory.read_u64(SECTION + CS_OWNER),
            Ok(u64::from(state.thread_id_of(2)))
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn contended_enter_yields_turn_until_owner_releases() {
        // Spin budget present (the MSVC `_Mtxinit` shape carries 4000):
        // the waiter must not hold the one host thread spinning while
        // the owner shares it. Each contended retry ends the waiter's
        // turn (`GuestYield`, switch requested, no park registered), so
        // the scheduler runs the owner next; the owner's release then
        // lets the waiter's re-run take the section with no park/wake
        // cycle in between.
        let (state, mut memory) = attached_state_with_spin(4000);
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        let generation = state.hooks.wake_generation();
        for _ in 0..3 {
            assert_eq!(
                enter_section_blocking(&state, &mut memory, 2, SECTION),
                Err(ExitReason::GuestYield),
                "contended spin must yield the turn, not park or spin in place"
            );
            assert!(
                state.hooks.switch_requested(),
                "cooperative spin must request the turn switch"
            );
            // The scheduler consumes the yield and requeues the waiter
            // at the back; the owner runs in between (simulated here by
            // the release below still being required before any acquire).
            assert!(state.hooks.take_switch());
            assert!(!section_pending(&state, 2), "spinning waiter is not parked");
            assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(1));
            assert_eq!(
                memory.read_u64(SECTION + CS_OWNER),
                Ok(u64::from(state.thread_id_of(1)))
            );
        }
        assert_eq!(state.hooks.wake_generation(), generation);
        // The owner got its turns and releases; the waiter's next retry
        // of the same call acquires exactly once.
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(
            enter_section_blocking(&state, &mut memory, 2, SECTION),
            Ok(())
        );
        assert!(!section_pending(&state, 2));
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(1));
        assert_eq!(
            memory.read_u64(SECTION + CS_OWNER),
            Ok(u64::from(state.thread_id_of(2)))
        );
        assert_eq!(
            leave_critical_section(&state, &mut memory, 2, SECTION),
            Ok(())
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn contended_enter_parks_once_spin_budget_spent() {
        // A holder that never releases within the budget must not be
        // polled forever: after exactly the guest spin count of
        // cooperative yields (2 here, below the cap), the waiter parks
        // through `Pending::Section` and the ordinary wake path takes
        // over — partial release included.
        let (state, mut memory) = attached_state_with_spin(2);
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(2));
        for _ in 0..2 {
            assert_eq!(
                enter_section_blocking(&state, &mut memory, 2, SECTION),
                Err(ExitReason::GuestYield)
            );
            assert!(state.hooks.take_switch());
            assert!(!section_pending(&state, 2));
        }
        assert_eq!(
            enter_section_blocking(&state, &mut memory, 2, SECTION),
            Err(ExitReason::GuestBlocked)
        );
        assert!(section_pending(&state, 2));
        // Ownership and recursion survived every spin and the park.
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(2));
        assert_eq!(
            memory.read_u64(SECTION + CS_OWNER),
            Ok(u64::from(state.thread_id_of(1)))
        );
        // Recursive owner re-entry never spins or parks.
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(3));
        // Partial releases keep the owner and the parked waiter parked;
        // the waiter's retries may spend a fresh bounded spin episode
        // but must park again rather than take the section.
        let generation = state.hooks.wake_generation();
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(state.hooks.wake_generation(), generation);
        for _ in 0..3 {
            match enter_section_blocking(&state, &mut memory, 2, SECTION) {
                Err(ExitReason::GuestYield) => assert!(state.hooks.take_switch()),
                Err(ExitReason::GuestBlocked) => break,
                other => panic!("waiter must yield-spin or re-park, got {other:?}"),
            }
        }
        assert!(section_pending(&state, 2));
        // Final release frees the section and wakes the waiter, which
        // takes it exactly once on its retry.
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert!(state.hooks.wake_generation() > generation);
        assert_eq!(
            enter_section_blocking(&state, &mut memory, 2, SECTION),
            Ok(())
        );
        assert!(!section_pending(&state, 2));
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(1));
        assert_eq!(
            memory.read_u64(SECTION + CS_OWNER),
            Ok(u64::from(state.thread_id_of(2)))
        );
        assert_eq!(
            leave_critical_section(&state, &mut memory, 2, SECTION),
            Ok(())
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn blocking_enter_park_wakes_despite_spinning_third_thread() {
        // The `_Mtxlock`/`_Lockit` shape (owner recursive x2, waiter parked
        // through the blocking enter, third thread spinning on TryEnter):
        // the waiter must hold a probeable Pending::Section park, and the
        // owner's final release must make the scheduler's readiness probe
        // (`section_owner_is_free`, the `WaitProbe::Section` input) confirm
        // the waiter before the spinner's next turn can barge the section.
        // Parking without the registration (the old bare
        // `enter_section` + `blocked` pair) left the probe not-ready at
        // every retry window, and the spinner deterministically re-took
        // the section each time: parked forever.
        let (state, mut memory) = attached_state();
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(2));
        // Waiter parks through the blocking enter the MSVC services use.
        assert_eq!(
            enter_section_blocking(&state, &mut memory, 2, SECTION),
            Err(ExitReason::GuestBlocked)
        );
        assert!(
            section_pending(&state, 2),
            "contended park must register Pending::Section for the scheduler probe"
        );
        assert!(!section_owner_is_free(&state, SECTION, 2));
        // Third Ready thread spins on TryEnter while the owner holds: the
        // reference model's capped spin turns into immediate refusals here,
        // and none of them may disturb the park or the wake generation.
        let generation = state.hooks.wake_generation();
        for _ in 0..256 {
            assert_eq!(
                try_enter_critical_section(&state, &mut memory, 3, SECTION),
                Ok(0)
            );
        }
        assert_eq!(state.hooks.wake_generation(), generation);
        assert!(section_pending(&state, 2));
        // Partial release (recursion 2 -> 1): still held, probe still
        // not-ready, spinner still refused, no wake fired for the waiter.
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(state.hooks.wake_generation(), generation);
        assert!(!section_owner_is_free(&state, SECTION, 2));
        assert_eq!(
            try_enter_critical_section(&state, &mut memory, 3, SECTION),
            Ok(0)
        );
        // Final release frees the section and bumps the wake generation;
        // the probe now confirms the waiter, which is what lets the
        // scheduler dispatch its retry ahead of the spinner's next turn.
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert!(state.hooks.wake_generation() > generation);
        assert!(
            section_owner_is_free(&state, SECTION, 2),
            "probe must confirm the parked waiter at release time"
        );
        // The woken waiter takes the section on its retry; the spinner's
        // next TryEnter is refused again instead of barging it away.
        assert_eq!(
            enter_section_blocking(&state, &mut memory, 2, SECTION),
            Ok(())
        );
        assert!(!section_pending(&state, 2));
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(1));
        assert_eq!(
            try_enter_critical_section(&state, &mut memory, 3, SECTION),
            Ok(0)
        );
        assert_eq!(
            leave_critical_section(&state, &mut memory, 2, SECTION),
            Ok(())
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn recursive_acquire_never_parks_and_partial_release_keeps_waiter() {
        let (state, mut memory) = attached_state();
        // Owner re-entry succeeds immediately at recursion 2.
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(2));
        assert_eq!(
            enter_critical_section(&state, &mut memory, 2, SECTION),
            Err(ExitReason::GuestBlocked)
        );
        // Partial release: owner and recursion preserved for the owner,
        // no wake fired, waiter still parked and still refused.
        let generation = state.hooks.wake_generation();
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(state.hooks.wake_generation(), generation);
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(1));
        assert_eq!(
            memory.read_u64(SECTION + CS_OWNER),
            Ok(u64::from(state.thread_id_of(1)))
        );
        assert_eq!(
            enter_critical_section(&state, &mut memory, 2, SECTION),
            Err(ExitReason::GuestBlocked)
        );
        // Final release frees the section and wakes the waiter.
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert!(state.hooks.wake_generation() > generation);
        assert_eq!(
            enter_critical_section(&state, &mut memory, 2, SECTION),
            Ok(())
        );
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(1));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn release_by_non_owner_fails_without_waking() {
        let (state, mut memory) = attached_state();
        assert_eq!(
            enter_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(
            enter_critical_section(&state, &mut memory, 2, SECTION),
            Err(ExitReason::GuestBlocked)
        );
        // A third thread (and the parked waiter itself) cannot release:
        // both fail, neither ownership nor the wake generation moves.
        let generation = state.hooks.wake_generation();
        assert!(leave_critical_section(&state, &mut memory, 3, SECTION).is_err());
        assert!(leave_critical_section(&state, &mut memory, 2, SECTION).is_err());
        assert_eq!(state.hooks.wake_generation(), generation);
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(1));
        assert_eq!(
            memory.read_u64(SECTION + CS_OWNER),
            Ok(u64::from(state.thread_id_of(1)))
        );
        assert!(section_pending(&state, 2));
        assert_eq!(
            enter_critical_section(&state, &mut memory, 2, SECTION),
            Err(ExitReason::GuestBlocked)
        );
        // The real owner releases once and the waiter proceeds.
        assert_eq!(
            leave_critical_section(&state, &mut memory, 1, SECTION),
            Ok(())
        );
        assert_eq!(
            enter_critical_section(&state, &mut memory, 2, SECTION),
            Ok(())
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn lazy_init_accepts_static_shape_and_rejects_garbage_cells() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let write_cell = |memory: &mut GuestMemory, address: u64, image: &[u8; CS_SIZE]| {
            memory.write_bytes(address, image).unwrap();
        };
        // Static shape: all zero except LockCount == -1 at +8.
        let mut image = [0u8; CS_SIZE];
        image[CS_LOCK_COUNT as usize..CS_RECURSION as usize]
            .copy_from_slice(&(-1i32).to_le_bytes());
        write_cell(&mut memory, SECTION, &image);
        // Never InitializeCriticalSection'd: first enter registers lazily.
        assert!(enter_section(&state, &mut memory, SECTION, 1).unwrap());
        assert_eq!(memory.read_u32(SECTION + CS_RECURSION), Ok(1));
        assert!(!enter_section(&state, &mut memory, SECTION, 2).unwrap());
        leave_section(&state, &mut memory, SECTION, 1).unwrap();
        assert!(enter_section(&state, &mut memory, SECTION, 2).unwrap());

        // Garbage cell (LockCount -1 but Recursion preset) keeps faulting
        // and is never registered.
        let garbage = SECTION + 0x1000;
        let mut image = [0u8; CS_SIZE];
        image[CS_LOCK_COUNT as usize..CS_RECURSION as usize]
            .copy_from_slice(&(-1i32).to_le_bytes());
        image[CS_RECURSION as usize..CS_OWNER as usize].copy_from_slice(&7u32.to_le_bytes());
        write_cell(&mut memory, garbage, &image);
        assert!(matches!(
            enter_section(&state, &mut memory, garbage, 1),
            Err(ExitReason::IllegalInstruction(_))
        ));
        assert!(matches!(
            enter_section(&state, &mut memory, garbage, 1),
            Err(ExitReason::IllegalInstruction(_))
        ));
        // An all-zero cell (LockCount 0, not the free marker) also faults.
        let zeroed = SECTION + 0x2000;
        assert!(matches!(
            enter_section(&state, &mut memory, zeroed, 1),
            Err(ExitReason::IllegalInstruction(_))
        ));
        // An unmapped cell faults instead of being registered.
        assert!(matches!(
            enter_section(&state, &mut memory, 0xDEAD_0000, 1),
            Err(ExitReason::IllegalInstruction(_))
        ));
    }

    #[test]
    fn init_once_async_race_complete_and_failed_retry() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let once = 0x10000;
        memory.write_u64(once, 0).unwrap();

        // CHECK_ONLY|ASYNC is an invalid combination.
        assert_eq!(
            init_once_begin_initialize(&state, &mut memory, 1, once, 3, 0x10100, 0).unwrap(),
            0
        );
        assert_eq!(state.last_error(1), ERROR_INVALID_PARAMETER);

        // Thread A begins asynchronously and takes ownership.
        assert_eq!(
            init_once_begin_initialize(&state, &mut memory, 1, once, INIT_ONCE_ASYNC, 0x10100, 0)
                .unwrap(),
            1
        );
        assert_eq!(memory.read_u32(0x10100), Ok(1));
        assert_eq!(memory.read_u64(once), Ok(INIT_ONCE_PENDING));
        // Thread B begins asynchronously while A is in flight: immediate
        // TRUE with *fPending = FALSE, no park, no ownership.
        assert_eq!(
            init_once_begin_initialize(&state, &mut memory, 2, once, INIT_ONCE_ASYNC, 0x10200, 0)
                .unwrap(),
            1
        );
        assert_eq!(memory.read_u32(0x10200), Ok(0));
        assert_eq!(memory.read_u64(once), Ok(INIT_ONCE_PENDING));
        // A completes (async flag accepted) and publishes its context.
        assert_eq!(
            init_once_complete(&state, &mut memory, 1, once, INIT_ONCE_ASYNC, 0x1230).unwrap(),
            1
        );
        assert_eq!(memory.read_u64(once), Ok(0x1230 | INIT_ONCE_COMPLETE));
        // B now observes completion with the published context.
        assert_eq!(
            init_once_begin_initialize(&state, &mut memory, 2, once, 0, 0x10200, 0x10208).unwrap(),
            1
        );
        assert_eq!(memory.read_u32(0x10200), Ok(0));
        assert_eq!(memory.read_u64(0x10208), Ok(0x1230));

        // A failed async initialization returns the cell to zero, and the
        // next async caller retries by taking ownership again.
        let once2 = 0x10300;
        memory.write_u64(once2, 0).unwrap();
        assert_eq!(
            init_once_begin_initialize(&state, &mut memory, 1, once2, INIT_ONCE_ASYNC, 0x10400, 0)
                .unwrap(),
            1
        );
        assert_eq!(
            init_once_complete(
                &state,
                &mut memory,
                1,
                once2,
                INIT_ONCE_ASYNC | INIT_ONCE_INIT_FAILED,
                0
            )
            .unwrap(),
            1
        );
        assert_eq!(memory.read_u64(once2), Ok(0));
        assert_eq!(
            init_once_begin_initialize(&state, &mut memory, 2, once2, INIT_ONCE_ASYNC, 0x10500, 0)
                .unwrap(),
            1
        );
        assert_eq!(memory.read_u32(0x10500), Ok(1));
        assert_eq!(
            init_once_complete(&state, &mut memory, 2, once2, 0, 0x220).unwrap(),
            1
        );
        assert_eq!(memory.read_u64(once2), Ok(0x220 | INIT_ONCE_COMPLETE));
    }
}

#[cfg(test)]
mod srw_fifo_tests {
    use super::super::threads::ThreadRequest;
    use super::critical_section_wake_tests::{SECTION, attached_state};
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use std::collections::BTreeSet;

    const LOCK: u64 = 0x10000;

    fn srw_ticket(state: &ServicesState, teb: u64) -> u64 {
        match state.threads.lock().unwrap().waits.get(&teb) {
            Some(Pending::Srw { ticket, .. }) => *ticket,
            _other => panic!("expected an SRW park for {teb:#x}"),
        }
    }

    /// Exclusive SRW waiters queue FIFO by park ticket (see `take_srw`):
    /// on the free moment after the holder releases, neither a younger
    /// parked writer nor a fresh Ready barger may take the lock out from
    /// under the oldest parked writer. The old exclusive arm ignored
    /// every ticket, so both retries below acquired immediately.
    #[test]
    fn exclusive_srw_waiters_are_fifo_and_fresh_callers_cannot_barge() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(LOCK, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x3000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let holder = main.gs_base;
        state.attach_scheduler(&main, &memory).unwrap();
        // Real guest threads: `writer_waits` reads the thread table, so
        // the waiters must be registered threads, not bare TEB keys.
        let mut known = BTreeSet::from([holder]);
        let mut worker =
            |state: &ServicesState, memory: &mut GuestMemory, known: &mut BTreeSet<u64>| {
                assert_ne!(
                    state
                        .create_thread(
                            holder,
                            memory,
                            &ThreadRequest {
                                stack: 0,
                                start: 0x1000,
                                parameter: 0,
                                suspended: false,
                                reservation: false,
                                id_output: 0,
                            },
                        )
                        .unwrap(),
                    0
                );
                let teb = state
                    .threads
                    .lock()
                    .unwrap()
                    .threads
                    .values()
                    .map(|thread| thread.teb)
                    .filter(|teb| !known.contains(teb))
                    .min()
                    .expect("the new worker thread");
                known.insert(teb);
                teb
            };
        let (oldest, younger, barger) = (
            worker(&state, &mut memory, &mut known),
            worker(&state, &mut memory, &mut known),
            worker(&state, &mut memory, &mut known),
        );

        // Holder owns the lock; two writers park in ticket order.
        assert_eq!(
            acquire_srw(&state, &mut memory, LOCK, holder, SrwMode::Exclusive),
            Ok(0)
        );
        for waiter in [oldest, younger] {
            assert_eq!(
                acquire_srw(&state, &mut memory, LOCK, waiter, SrwMode::Exclusive),
                Err(ExitReason::GuestBlocked)
            );
        }
        let (oldest_ticket, younger_ticket) =
            (srw_ticket(&state, oldest), srw_ticket(&state, younger));
        assert!(oldest_ticket < younger_ticket);

        // The free moment: the probe admits only the oldest waiter.
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, holder, SrwMode::Exclusive),
            Ok(())
        );
        assert!(srw_can_acquire(
            &state,
            LOCK,
            oldest,
            SrwMode::Exclusive,
            oldest_ticket
        ));
        assert!(!srw_can_acquire(
            &state,
            LOCK,
            younger,
            SrwMode::Exclusive,
            younger_ticket
        ));

        // Neither the younger parked writer's retry nor a fresh Ready
        // barger's first attempt may take the free lock; both stay parked
        // behind the oldest ticket.
        for waiter in [younger, barger] {
            assert_eq!(
                acquire_srw(&state, &mut memory, LOCK, waiter, SrwMode::Exclusive),
                Err(ExitReason::GuestBlocked),
                "exclusive acquire must queue behind the oldest parked writer"
            );
            assert!(!holds_srw(&state, LOCK, waiter, SrwMode::Exclusive));
        }
        assert!(younger_ticket < srw_ticket(&state, barger));

        // FIFO handoff: oldest, then younger, then the barger — each
        // retry acquires exactly once, only on its own turn.
        for (waiter, next) in [(oldest, younger), (younger, barger)] {
            assert_eq!(
                acquire_srw(&state, &mut memory, LOCK, waiter, SrwMode::Exclusive),
                Ok(0)
            );
            assert!(holds_srw(&state, LOCK, waiter, SrwMode::Exclusive));
            assert_eq!(
                acquire_srw(&state, &mut memory, LOCK, next, SrwMode::Exclusive),
                Err(ExitReason::GuestBlocked)
            );
            assert_eq!(
                release_srw(&state, &mut memory, LOCK, waiter, SrwMode::Exclusive),
                Ok(())
            );
        }
        assert_eq!(
            acquire_srw(&state, &mut memory, LOCK, barger, SrwMode::Exclusive),
            Ok(0)
        );
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, barger, SrwMode::Exclusive),
            Ok(())
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn contended_enter_without_scheduler_leaves_no_stale_park() {
        // No scheduler attached: the contended blocking enter keeps its
        // unsupported fault, and must not leave a Pending::Section park
        // behind for a scheduler that attaches later to probe against a
        // call that already faulted out.
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(SECTION, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(initialize_section(&state, &mut memory, SECTION, 0).unwrap());
        assert!(enter_section(&state, &mut memory, SECTION, 1).unwrap());
        assert!(matches!(
            enter_critical_section(&state, &mut memory, 2, SECTION),
            Err(ExitReason::IllegalInstruction(_))
        ));
        assert!(
            state.threads.lock().unwrap().waits.get(&2).is_none(),
            "faulted contended enter must not register a park"
        );
        // The holder is undisturbed and still releases normally.
        leave_section(&state, &mut memory, SECTION, 1).unwrap();
        assert!(enter_section(&state, &mut memory, SECTION, 2).unwrap());
    }

    #[test]
    fn init_once_waiter_parks_probeable_and_clears_on_completion() {
        // Same deterministic-park class as the section park: a synchronous
        // InitOnce waiter must register Pending::InitOnce under the synch
        // hold so the scheduler probe (`init_once_owner` returning None)
        // confirms it at completion even if the completion generation
        // bump was already consumed as tried during the park.
        let (state, mut memory) = attached_state();
        let once = SECTION + 0x100;
        let pending_a = SECTION + 0x200;
        let pending_b = SECTION + 0x208;
        memory.write_u64(once, 0).unwrap();
        assert_eq!(
            init_once_begin_initialize(&state, &mut memory, 1, once, 0, pending_a, 0),
            Ok(1)
        );
        assert_eq!(memory.read_u32(pending_a), Ok(1));
        assert_eq!(init_once_owner(&state, once), Some(state.thread_id_of(1)));
        assert_eq!(
            init_once_begin_initialize(&state, &mut memory, 2, once, 0, pending_b, 0),
            Err(ExitReason::GuestBlocked)
        );
        assert!(matches!(
            state.threads.lock().unwrap().waits.get(&2),
            Some(Pending::InitOnce { once: parked }) if *parked == once
        ));
        assert_eq!(
            init_once_complete(&state, &mut memory, 1, once, 0, 0x1230),
            Ok(1)
        );
        assert_eq!(init_once_owner(&state, once), None);
        // The woken waiter's retry observes completion, publishes the
        // context, and drops its park.
        assert_eq!(
            init_once_begin_initialize(&state, &mut memory, 2, once, 0, pending_b, SECTION + 0x210),
            Ok(1)
        );
        assert_eq!(memory.read_u32(pending_b), Ok(0));
        assert_eq!(memory.read_u64(SECTION + 0x210), Ok(0x1230));
        assert!(
            state.threads.lock().unwrap().waits.get(&2).is_none(),
            "completion retry must clear the InitOnce park"
        );
        state.detach_scheduler(&mut memory, None);
    }
}

/// Concurrency and ownership tests for the synchronization services: the
/// state lives behind `ServicesState`'s mutexes, so several host threads may
/// call the services at once (the concurrent executor's model), and the
/// documented Windows ownership rules must hold under that.
#[cfg(test)]
mod concurrent_sync_tests {
    use super::super::threads::ThreadRequest;
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;
    use crate::services::{Clock, MockClock};
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const LOCK: u64 = 0x10000;
    const VARIABLE: u64 = 0x11000;
    const WORD: u64 = 0x12000;
    const COMPARE: u64 = 0x12008;
    const ONCE: u64 = 0x13000;
    const PENDING_BASE: u64 = 0x13010;
    const CONTEXT: u64 = 0x13020;
    /// Word and compare addresses private to
    /// [`address_wait_dense_u32_store_wakes_the_parked_waiter_by_default`].
    /// The word registry is process-global and keyed by guest address, so a
    /// dense-word park on a constant the other address-wait tests also use
    /// can be ended by their stores and wakes, which run against a different
    /// memory window for the same address.
    const DENSE_WORD: u64 = 0x12100;
    const DENSE_COMPARE: u64 = 0x12108;

    /// One memory window per host thread, as the concurrent executor gives
    /// each guest thread its own window: the state under test is shared
    /// through `ServicesState`, not through memory.
    fn thread_memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(LOCK, 0x4000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
    }

    /// A state with the main guest thread (TEB 1) attached and one created
    /// worker, plus a clock the test can advance.
    fn attached_two_thread_state() -> (Arc<ServicesState>, GuestMemory, u64, u64, Arc<MockClock>) {
        let clock = Arc::new(MockClock::new(0));
        let state = Arc::new(ServicesState::new(clock.clone()));
        let mut memory = thread_memory();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 1;
        state.attach_scheduler(&main, &memory).unwrap();
        assert_ne!(
            state
                .create_thread(
                    main.gs_base,
                    &mut memory,
                    &ThreadRequest {
                        stack: 0,
                        start: 0x1000,
                        parameter: 0,
                        suspended: false,
                        reservation: false,
                        id_output: 0,
                    },
                )
                .unwrap(),
            0
        );
        let worker = {
            let table = state.threads.lock().unwrap();
            table
                .threads
                .values()
                .map(|thread| thread.teb)
                .filter(|teb| *teb != main.gs_base)
                .min()
                .expect("the created worker thread")
        };
        (state, memory, main.gs_base, worker, clock)
    }

    fn acquire_exclusive(
        state: &ServicesState,
        memory: &mut GuestMemory,
        teb: u64,
        deadline: Instant,
    ) {
        loop {
            match acquire_srw(state, memory, LOCK, teb, SrwMode::Exclusive) {
                Ok(0) => return,
                Err(ExitReason::GuestBlocked) => {
                    assert!(Instant::now() < deadline, "SRW acquire never completed");
                    std::thread::yield_now();
                }
                other => panic!("unexpected SRW acquire result: {other:?}"),
            }
        }
    }

    fn woken_waiters(state: &ServicesState, address: u64) -> Vec<(u64, bool)> {
        let table = state.threads.lock().unwrap();
        let mut waiters: Vec<(u64, bool)> = table
            .waits
            .values()
            .filter_map(|pending| match pending {
                Pending::Address(wait) if wait.address == address => {
                    Some((wait.ticket, wait.woken))
                }
                _ => None,
            })
            .collect();
        waiters.sort_unstable();
        waiters
    }

    /// Mutual exclusion under real contention: two host threads hammer one
    /// SRW lock and the counter inside the critical region must never show
    /// two holders.
    #[test]
    fn two_host_threads_contend_on_one_srw_lock_with_mutual_exclusion() {
        let (state, mut setup_memory, main, worker, _) = attached_two_thread_state();
        let rounds = 2_000;
        let inside = AtomicUsize::new(0);
        let acquired = AtomicUsize::new(0);
        let deadline = Instant::now() + Duration::from_secs(120);
        std::thread::scope(|scope| {
            for teb in [main, worker] {
                let state = Arc::clone(&state);
                let inside = &inside;
                let acquired = &acquired;
                scope.spawn(move || {
                    let mut memory = thread_memory();
                    for _ in 0..rounds {
                        acquire_exclusive(&state, &mut memory, teb, deadline);
                        assert_eq!(
                            inside.fetch_add(1, Ordering::SeqCst),
                            0,
                            "two host threads held the SRW lock at once"
                        );
                        acquired.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(inside.fetch_sub(1, Ordering::SeqCst), 1);
                        release_srw(&state, &mut memory, LOCK, teb, SrwMode::Exclusive).unwrap();
                    }
                });
            }
        });
        assert_eq!(acquired.load(Ordering::SeqCst), rounds * 2);
        assert_eq!(inside.load(Ordering::SeqCst), 0);
        state.detach_scheduler(&mut setup_memory, None);
    }

    /// No lost wake: the sleeper releases the lock inside the sleep and must
    /// already be on the variable when the waker (which can only run after
    /// that release) signals. A wake landing in the release/registration
    /// window leaves the sleeper parked forever and trips the deadline.
    #[test]
    fn two_host_threads_hand_a_condition_variable_wake_across_an_srw_sleep() {
        let (state, mut setup_memory, main, worker, _) = attached_two_thread_state();
        let rounds = 500u64;
        let started = AtomicU64::new(0);
        let finished = AtomicU64::new(0);
        let deadline = Instant::now() + Duration::from_secs(120);
        std::thread::scope(|scope| {
            {
                let state = Arc::clone(&state);
                let (started, finished) = (&started, &finished);
                scope.spawn(move || {
                    let mut memory = thread_memory();
                    for round in 0..rounds {
                        acquire_exclusive(&state, &mut memory, main, deadline);
                        started.store(round + 1, Ordering::SeqCst);
                        loop {
                            match sleep_condition_variable_srw(
                                &state,
                                &mut memory,
                                main,
                                VARIABLE,
                                LOCK,
                                u32::MAX,
                                0,
                            ) {
                                Ok(1) => break,
                                Err(ExitReason::GuestBlocked) => {
                                    assert!(
                                        Instant::now() < deadline,
                                        "condition-variable sleeper lost its wake at round {round}"
                                    );
                                    std::thread::yield_now();
                                }
                                other => {
                                    panic!("unexpected condition-variable sleep result: {other:?}")
                                }
                            }
                        }
                        release_srw(&state, &mut memory, LOCK, main, SrwMode::Exclusive).unwrap();
                        while finished.load(Ordering::SeqCst) != round + 1 {
                            assert!(Instant::now() < deadline, "waker stalled at round {round}");
                            std::thread::yield_now();
                        }
                    }
                });
            }
            {
                let state = Arc::clone(&state);
                let (started, finished) = (&started, &finished);
                scope.spawn(move || {
                    let mut memory = thread_memory();
                    for round in 0..rounds {
                        while started.load(Ordering::SeqCst) != round + 1 {
                            assert!(
                                Instant::now() < deadline,
                                "sleeper stalled at round {round}"
                            );
                            std::thread::yield_now();
                        }
                        acquire_exclusive(&state, &mut memory, worker, deadline);
                        wake_condition_variable(&state, &mut memory, VARIABLE, false).unwrap();
                        release_srw(&state, &mut memory, LOCK, worker, SrwMode::Exclusive).unwrap();
                        finished.store(round + 1, Ordering::SeqCst);
                    }
                });
            }
        });
        state.detach_scheduler(&mut setup_memory, None);
    }

    /// Documented SRW ownership: shared is recursive for its holder,
    /// exclusive is not recursive, and neither mode can be taken while the
    /// other is held by anyone.
    #[test]
    fn srw_ownership_and_recursion_follow_documented_semantics() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = thread_memory();
        // Shared holders may re-acquire shared, and another thread may join.
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 1, SrwMode::Shared),
            Ok(true)
        );
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 1, SrwMode::Shared),
            Ok(true)
        );
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 2, SrwMode::Shared),
            Ok(true)
        );
        // A shared holder cannot upgrade to exclusive, even recursively.
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 1, SrwMode::Exclusive),
            Ok(false)
        );
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, 1, SrwMode::Shared),
            Ok(())
        );
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, 1, SrwMode::Shared),
            Ok(())
        );
        // Exclusive is not recursive, and it excludes both modes.
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 1, SrwMode::Exclusive),
            Ok(false),
            "a reader still holds the lock"
        );
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, 2, SrwMode::Shared),
            Ok(())
        );
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 1, SrwMode::Exclusive),
            Ok(true)
        );
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 1, SrwMode::Exclusive),
            Ok(false),
            "exclusive acquisition is not recursive"
        );
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 1, SrwMode::Shared),
            Ok(false),
            "an exclusive holder cannot also take shared"
        );
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 2, SrwMode::Shared),
            Ok(false)
        );
        // Releasing without ownership is a documented caller error.
        assert!(release_srw(&state, &mut memory, LOCK, 2, SrwMode::Exclusive).is_err());
        assert!(release_srw(&state, &mut memory, LOCK, 2, SrwMode::Shared).is_err());
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, 1, SrwMode::Exclusive),
            Ok(())
        );
        assert_eq!(
            try_acquire_srw(&state, &mut memory, LOCK, 2, SrwMode::Exclusive),
            Ok(true)
        );
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, 2, SrwMode::Exclusive),
            Ok(())
        );
    }

    /// Wake reservation: each `WakeConditionVariable` consumes exactly one
    /// still-asleep waiter (oldest first here) and never re-wakes an already
    /// woken one; `WakeAll` drains the rest. Resuming reacquires the lock.
    #[test]
    fn condition_variable_wakes_reserve_one_sleeper_each() {
        let (state, mut memory, main, worker, _) = attached_two_thread_state();
        for teb in [main, worker] {
            assert_eq!(
                acquire_srw(&state, &mut memory, LOCK, teb, SrwMode::Exclusive),
                Ok(0)
            );
            assert_eq!(
                sleep_condition_variable_srw(&state, &mut memory, teb, VARIABLE, LOCK, u32::MAX, 0),
                Err(ExitReason::GuestBlocked)
            );
        }
        let phase_of = |state: &ServicesState, teb: u64| {
            let table = state.threads.lock().unwrap();
            table.waits.get(&teb).and_then(|pending| match pending {
                Pending::Condition(sleep) if sleep.variable == VARIABLE => Some(sleep.phase),
                _ => None,
            })
        };
        let ticket_of = |state: &ServicesState, teb: u64| {
            let table = state.threads.lock().unwrap();
            table.waits.get(&teb).and_then(|pending| match pending {
                Pending::Condition(sleep) if sleep.variable == VARIABLE => Some(sleep.ticket),
                _ => None,
            })
        };
        assert!(ticket_of(&state, main) < ticket_of(&state, worker));
        assert_eq!(phase_of(&state, main), Some(SleepPhase::Asleep));
        assert_eq!(phase_of(&state, worker), Some(SleepPhase::Asleep));
        // One wake: only the oldest sleeper is reserved.
        wake_condition_variable(&state, &mut memory, VARIABLE, false).unwrap();
        assert_eq!(phase_of(&state, main), Some(SleepPhase::Woken));
        assert_eq!(phase_of(&state, worker), Some(SleepPhase::Asleep));
        // A second wake skips the already-woken sleeper.
        wake_condition_variable(&state, &mut memory, VARIABLE, false).unwrap();
        assert_eq!(phase_of(&state, main), Some(SleepPhase::Woken));
        assert_eq!(phase_of(&state, worker), Some(SleepPhase::Woken));
        // A wake with nothing asleep is a documented no-op.
        wake_condition_variable(&state, &mut memory, VARIABLE, true).unwrap();
        // Both resume only with the lock reacquired.
        for teb in [main, worker] {
            assert_eq!(
                sleep_condition_variable_srw(&state, &mut memory, teb, VARIABLE, LOCK, u32::MAX, 0),
                Ok(1)
            );
            assert!(holds_srw(&state, LOCK, teb, SrwMode::Exclusive));
            assert_eq!(
                release_srw(&state, &mut memory, LOCK, teb, SrwMode::Exclusive),
                Ok(())
            );
            state.threads.lock().unwrap().waits.remove(&teb);
        }
        state.detach_scheduler(&mut memory, None);
    }

    /// A timed-out sleep reacquires the lock before reporting
    /// `ERROR_TIMEOUT`, exactly as documented.
    #[test]
    fn timed_out_condition_sleep_reacquires_before_reporting_timeout() {
        let (state, mut memory, main, _, clock) = attached_two_thread_state();
        assert_eq!(
            acquire_srw(&state, &mut memory, LOCK, main, SrwMode::Exclusive),
            Ok(0)
        );
        assert_eq!(
            sleep_condition_variable_srw(&state, &mut memory, main, VARIABLE, LOCK, 10, 0),
            Err(ExitReason::GuestBlocked)
        );
        assert!(!holds_srw(&state, LOCK, main, SrwMode::Exclusive));
        clock.advance(1_000_000_000);
        assert_eq!(
            sleep_condition_variable_srw(&state, &mut memory, main, VARIABLE, LOCK, 10, 0),
            Ok(0)
        );
        assert_eq!(state.last_error(main), ERROR_TIMEOUT);
        assert!(holds_srw(&state, LOCK, main, SrwMode::Exclusive));
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, main, SrwMode::Exclusive),
            Ok(())
        );
        state.detach_scheduler(&mut memory, None);
    }

    /// A condition-variable sleep that times out queues for its lock behind
    /// the waiters that queued while it slept (docs/runtime/threads.md: "A
    /// thread whose condition-variable sleep ends queues for the lock behind
    /// the threads already waiting"). The timeout retry must use the place
    /// `end_sleep` assigned, not the sleeper's pre-sleep ticket, which
    /// predates every waiter that queued while it slept.
    #[test]
    fn timed_out_condition_sleeper_queues_behind_older_lock_waiters() {
        let (state, mut memory, main, worker, clock) = attached_two_thread_state();
        assert_ne!(
            state
                .create_thread(
                    main,
                    &mut memory,
                    &ThreadRequest {
                        stack: 0,
                        start: 0x1000,
                        parameter: 0,
                        suspended: false,
                        reservation: false,
                        id_output: 0,
                    },
                )
                .unwrap(),
            0
        );
        let second = {
            let table = state.threads.lock().unwrap();
            table
                .threads
                .values()
                .map(|thread| thread.teb)
                .filter(|teb| *teb != main && *teb != worker)
                .min()
                .expect("the second worker thread")
        };
        assert_eq!(
            acquire_srw(&state, &mut memory, LOCK, main, SrwMode::Exclusive),
            Ok(0)
        );
        // Main sleeps on the variable, releasing the lock.
        assert_eq!(
            sleep_condition_variable_srw(&state, &mut memory, main, VARIABLE, LOCK, 10, 0),
            Err(ExitReason::GuestBlocked)
        );
        // The first worker takes the released lock, and the second queues
        // behind it. Both queue while main sleeps, so their places are newer
        // than main's pre-sleep ticket.
        assert_eq!(
            acquire_srw(&state, &mut memory, LOCK, worker, SrwMode::Exclusive),
            Ok(0)
        );
        assert_eq!(
            acquire_srw(&state, &mut memory, LOCK, second, SrwMode::Exclusive),
            Err(ExitReason::GuestBlocked)
        );
        // The holder releases; the lock is free while the second worker has
        // not been dispatched yet.
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, worker, SrwMode::Exclusive),
            Ok(())
        );
        clock.advance(1_000_000_000);
        // Main's sleep times out. It was re-queued behind the second worker,
        // so it must not take the free lock ahead of it.
        assert_eq!(
            sleep_condition_variable_srw(&state, &mut memory, main, VARIABLE, LOCK, 10, 0),
            Err(ExitReason::GuestBlocked),
            "the timed-out sleeper barged ahead of a waiter queued while it slept"
        );
        // The older waiter takes the lock next.
        assert_eq!(
            acquire_srw(&state, &mut memory, LOCK, second, SrwMode::Exclusive),
            Ok(0)
        );
        assert!(holds_srw(&state, LOCK, second, SrwMode::Exclusive));
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, second, SrwMode::Exclusive),
            Ok(())
        );
        // Main's retry reacquires and reports the timeout.
        assert_eq!(
            sleep_condition_variable_srw(&state, &mut memory, main, VARIABLE, LOCK, 10, 0),
            Ok(0)
        );
        assert_eq!(state.last_error(main), ERROR_TIMEOUT);
        assert!(holds_srw(&state, LOCK, main, SrwMode::Exclusive));
        assert_eq!(
            release_srw(&state, &mut memory, LOCK, main, SrwMode::Exclusive),
            Ok(())
        );
        state.detach_scheduler(&mut memory, None);
    }

    /// Address-wait reservations: one wake reserves one waiter, a wake with
    /// an unchanged word returns to the guest (which re-checks and re-waits),
    /// a changed word completes the wait, and an expired timeout completes
    /// with `ERROR_TIMEOUT`.
    #[test]
    fn address_wait_wake_reservations_and_timeout() {
        let (state, mut memory, main, worker, clock) = attached_two_thread_state();
        memory.write_u64(WORD, 0).unwrap();
        memory.write_u64(COMPARE, 0).unwrap();
        for teb in [main, worker] {
            assert_eq!(
                wait_on_address(&state, &mut memory, teb, WORD, COMPARE, 8, u32::MAX),
                Err(ExitReason::GuestBlocked)
            );
        }
        assert_eq!(woken_waiters(&state, WORD), vec![(1, false), (2, false)]);
        // One wake reserves only the oldest waiter.
        wake_by_address(&state, WORD, false);
        assert_eq!(woken_waiters(&state, WORD), vec![(1, true), (2, false)]);
        // Unchanged word: the wake still returns the waiter to the guest,
        // which re-checks. Windows never re-blocks inside WaitOnAddress, so
        // the reservation is consumed here instead of being cleared and
        // parked over.
        assert_eq!(
            wait_on_address(&state, &mut memory, main, WORD, COMPARE, 8, u32::MAX),
            Ok(true)
        );
        assert_eq!(woken_waiters(&state, WORD), vec![(2, false)]);
        // The guest's re-check re-waits: a fresh park with the same compare.
        assert_eq!(
            wait_on_address(&state, &mut memory, main, WORD, COMPARE, 8, u32::MAX),
            Err(ExitReason::GuestBlocked)
        );
        assert_eq!(woken_waiters(&state, WORD), vec![(2, false), (3, false)]);
        // A timeout waiter: unregistered TEB, deadline advanced past.
        assert_eq!(
            wait_on_address(&state, &mut memory, 3, WORD, COMPARE, 8, 10),
            Err(ExitReason::GuestBlocked)
        );
        clock.advance(1_000_000_000);
        assert_eq!(
            wait_on_address(&state, &mut memory, 3, WORD, COMPARE, 8, 10),
            Ok(false)
        );
        assert_eq!(state.last_error(3), ERROR_TIMEOUT);
        // Wake-all plus a changed word completes both remaining waits.
        memory.write_u64(WORD, 1).unwrap();
        wake_by_address(&state, WORD, true);
        assert_eq!(woken_waiters(&state, WORD), vec![(2, true), (3, true)]);
        for teb in [main, worker] {
            assert_eq!(
                wait_on_address(&state, &mut memory, teb, WORD, COMPARE, 8, u32::MAX),
                Ok(true)
            );
        }
        assert!(state.threads.lock().unwrap().waits.is_empty());
        state.detach_scheduler(&mut memory, None);
    }

    /// The setter-lands-between-check-and-repark window: after a wake and
    /// before the waiter's re-check, the setter stores a new word. The woken
    /// waiter must return to the guest (not re-block) and the guest's fresh
    /// wait with the old compare must observe the store immediately.
    #[test]
    fn address_wait_wake_returns_before_the_setter_rechecks() {
        let (state, mut memory, main, _worker, _) = attached_two_thread_state();
        memory.write_u64(WORD, 0).unwrap();
        memory.write_u64(COMPARE, 0).unwrap();
        assert_eq!(
            wait_on_address(&state, &mut memory, main, WORD, COMPARE, 8, u32::MAX),
            Err(ExitReason::GuestBlocked)
        );
        wake_by_address(&state, WORD, false);
        // The setter lands after the wake, before the waiter resumes.
        memory.write_u64(WORD, 1).unwrap();
        // The wake returns the waiter to the guest instead of re-blocking...
        assert_eq!(
            wait_on_address(&state, &mut memory, main, WORD, COMPARE, 8, u32::MAX),
            Ok(true)
        );
        // ...and the guest's re-check with the stale compare does not park:
        // the stored value already differs.
        assert_eq!(
            wait_on_address(&state, &mut memory, main, WORD, COMPARE, 8, u32::MAX),
            Ok(true)
        );
        assert!(state.threads.lock().unwrap().waits.is_empty());
        state.detach_scheduler(&mut memory, None);
    }

    /// A bounded address wait expires at its deadline on the injected clock,
    /// while a wake issued before the deadline is still honored when the
    /// retry runs after it (`wake_address` never marks an expired waiter).
    #[test]
    fn address_wait_expires_at_deadline_but_keeps_a_pre_deadline_wake() {
        let (state, mut memory, main, worker, clock) = attached_two_thread_state();
        memory.write_u64(WORD, 0).unwrap();
        memory.write_u64(COMPARE, 0).unwrap();
        // Worker parks first (ticket 1), main second (ticket 2).
        assert_eq!(
            wait_on_address(&state, &mut memory, worker, WORD, COMPARE, 8, 10),
            Err(ExitReason::GuestBlocked)
        );
        assert_eq!(
            wait_on_address(&state, &mut memory, main, WORD, COMPARE, 8, 10),
            Err(ExitReason::GuestBlocked)
        );
        // The single wake goes to the oldest waiter, before either deadline.
        wake_by_address(&state, WORD, false);
        // Both deadlines pass before either retry runs.
        clock.advance(1_000_000_000);
        assert_eq!(
            wait_on_address(&state, &mut memory, worker, WORD, COMPARE, 8, 10),
            Ok(true),
            "a wake issued before the deadline must not be turned into a timeout"
        );
        assert_eq!(
            wait_on_address(&state, &mut memory, main, WORD, COMPARE, 8, 10),
            Ok(false)
        );
        assert_eq!(state.last_error(main), ERROR_TIMEOUT);
        assert!(state.threads.lock().unwrap().waits.is_empty());
        state.detach_scheduler(&mut memory, None);
    }

    /// A word that changes while the waiter is between its compare read and
    /// its park must be seen by the re-check under the thread table lock, not
    /// slept through (the lost-wake shape the Wine reference launcher #125 records for a descriptor
    /// slot written while its page arrives). The table lock is held across the
    /// spawn so the waiter cannot finish its park first; the writer changes the
    /// word through the shared handle before releasing the lock. The waiter
    /// must report the change instead of parking, whichever side of the first
    /// read the store lands on.
    #[test]
    fn address_wait_never_parks_on_a_word_changed_under_the_table_lock() {
        let (state, mut memory, _main, worker, _) = attached_two_thread_state();
        memory.write_u64(WORD, 0).unwrap();
        memory.write_u64(COMPARE, 0).unwrap();
        let guard = state.threads.lock().unwrap();
        let outcome = std::thread::scope(|scope| {
            let state = &state;
            let memory = &memory;
            let waiter = scope
                .spawn(move || wait_on_address(state, memory, worker, WORD, COMPARE, 8, u32::MAX));
            std::thread::sleep(Duration::from_millis(20));
            crate::memory::SharedMemory::new(memory)
                .write_u64(WORD, 1)
                .unwrap();
            drop(guard);
            waiter.join().unwrap()
        });
        assert_eq!(outcome, Ok(true), "the waiter slept through a changed word");
        assert!(state.threads.lock().unwrap().waits.is_empty());
        state.detach_scheduler(&mut memory, None);
    }

    /// Two host threads race `InitOnceBeginInitialize` on one cell: exactly
    /// one may begin the initialization; the other must wait and later
    /// observe completion. The synchronization-state lock is held across the
    /// spawn so both threads read the cell before either can transition it,
    /// which is the stale-read interleaving.
    #[test]
    fn concurrent_init_once_begin_reserves_exactly_one_initializer() {
        let (state, mut setup_memory, main, worker, _) = attached_two_thread_state();
        let mut results = Vec::new();
        std::thread::scope(|scope| {
            let guard = state.synch.lock().unwrap();
            let mut handles = Vec::new();
            for (index, teb) in [main, worker].into_iter().enumerate() {
                let state = Arc::clone(&state);
                let pending = PENDING_BASE + index as u64 * 8;
                handles.push(scope.spawn(move || {
                    let mut memory = thread_memory();
                    let result =
                        init_once_begin_initialize(&state, &mut memory, teb, ONCE, 0, pending, 0);
                    let pending_value = memory.read_u32(pending).unwrap();
                    (teb, pending, memory, result, pending_value)
                }));
            }
            std::thread::sleep(Duration::from_millis(100));
            drop(guard);
            for handle in handles {
                results.push(handle.join().unwrap());
            }
        });
        let mut starter = None;
        let mut waiter = None;
        for (teb, pending, memory, result, pending_value) in results {
            match (result, pending_value) {
                (Ok(1), 1) => {
                    assert!(starter.is_none(), "two threads began one initialization");
                    starter = Some((teb, memory));
                }
                (Err(ExitReason::GuestBlocked), _) => {
                    assert!(waiter.is_none(), "two threads parked on one initialization");
                    waiter = Some((teb, pending, memory));
                }
                (result, pending_value) => {
                    panic!(
                        "unexpected InitOnceBeginInitialize outcome: {result:?} pending={pending_value}"
                    )
                }
            }
        }
        let (starter_teb, mut starter_memory) = starter.expect("one starter");
        let (waiter_teb, waiter_pending, mut waiter_memory) = waiter.expect("one waiter");
        assert_eq!(
            init_once_complete(&state, &mut starter_memory, starter_teb, ONCE, 0, 0x1230),
            Ok(1)
        );
        // The cell is shared in production; the waiter's window holds its own
        // copy, so publish the completed value there to observe completion.
        waiter_memory
            .write_u64(ONCE, 0x1230 | INIT_ONCE_COMPLETE)
            .unwrap();
        assert_eq!(
            init_once_begin_initialize(
                &state,
                &mut waiter_memory,
                waiter_teb,
                ONCE,
                0,
                waiter_pending,
                CONTEXT
            ),
            Ok(1)
        );
        assert_eq!(waiter_memory.read_u32(waiter_pending), Ok(0));
        assert_eq!(waiter_memory.read_u64(CONTEXT), Ok(0x1230));
        assert!(state.threads.lock().unwrap().waits.is_empty());
        state.detach_scheduler(&mut setup_memory, None);
    }

    /// A dense 4-byte address wait parks through Mach ULW by default (no
    /// `XENORA_PREEMPTIVE_WAITS` / `XENORA_WORD_WATCH` gate) and a guest
    /// store through the shared window wakes it. The old cooperative path
    /// returned `GuestBlocked` before any store, so this fails without the
    /// park; a store that lands before the kernel wait is seen by ULW's
    /// atomic compare. It parks on [`DENSE_WORD`] rather than the shared
    /// [`WORD`] so no other test's store or wake can end the park.
    #[test]
    fn address_wait_dense_u32_store_wakes_the_parked_waiter_by_default() {
        let (state, mut memory, main, _worker, _) = attached_two_thread_state();
        memory.write_u32(DENSE_WORD, 0x2a).unwrap();
        memory.write_u32(DENSE_COMPARE, 0x2a).unwrap();
        let outcome = std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                wait_on_address(
                    &state,
                    &memory,
                    main,
                    DENSE_WORD,
                    DENSE_COMPARE,
                    4,
                    u32::MAX,
                )
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while woken_waiters(&state, DENSE_WORD).is_empty() {
                assert!(Instant::now() < deadline, "waiter never registered");
                std::thread::yield_now();
            }
            crate::memory::SharedMemory::new(&memory)
                .write_u32(DENSE_WORD, 0x2b)
                .unwrap();
            waiter.join().unwrap()
        });
        assert_eq!(outcome, Ok(true), "the store did not wake the ULW park");
        assert!(state.threads.lock().unwrap().waits.is_empty());
    }

    /// The word registry is shared by every test in this process and keyed by
    /// guest address, so a dense-word park must not use an address another
    /// address-wait test stores to or wakes. This is the guard for the
    /// interference that made the dense-word test fail only in parallel runs.
    #[test]
    fn address_wait_dense_word_is_private_to_its_test() {
        assert_ne!(DENSE_WORD & !3, WORD & !3);
        assert_ne!(DENSE_WORD & !3, COMPARE & !3);
        assert_ne!(DENSE_COMPARE & !3, WORD & !3);
        assert_ne!(DENSE_COMPARE & !3, COMPARE & !3);
    }

    /// Deterministic form of the wake-before-park window: the pending entry
    /// already carries `woken` when the ULW park helper is entered (the wake
    /// was issued between registration and the kernel wait, where ULW does
    /// not remember it). The helper must return the wake without sleeping a
    /// slice.
    #[test]
    fn address_wait_word_park_observes_a_wake_set_before_the_kernel_wait() {
        let (state, mut memory, main, _worker, _) = attached_two_thread_state();
        memory.write_u32(WORD, 0).unwrap();
        memory.write_u32(COMPARE, 0).unwrap();
        let (host, aligned) = dense_word_host(&memory, WORD, 4).expect("dense word");
        let watch = crate::host_threads::WordWatch::global().expect("word registry");
        let guard = watch.watch(aligned, host, 0);
        {
            let mut table = state.threads.lock().unwrap();
            let ticket = table.ticket();
            table.waits.insert(
                main,
                Pending::Address(AddressWait {
                    address: WORD,
                    deadline: None,
                    ticket,
                    woken: true,
                    compare: [0; 8],
                    size: 4,
                }),
            );
        }
        let park = WordPark {
            watch,
            guard: Some(guard),
            host,
            aligned,
            expected: 0,
        };
        let started = Instant::now();
        assert_eq!(
            park_and_recheck_address(&state, &memory, main, WORD, 4, [0; 8], park),
            Ok(true)
        );
        assert!(
            started.elapsed() < ADDRESS_WORD_SLICE,
            "a wake set before the kernel wait was turned into a slice timeout"
        );
        assert!(state.threads.lock().unwrap().waits.is_empty());
    }

    /// A clock whose `performance_count` can be made to block once and then
    /// answer a later reading on that one call, so a test can interleave a
    /// waker between a waiter's predicate read and its timeout decision. The
    /// waker still reads the early value (as a real wake issued just before
    /// the deadline would), while the resumed waiter reads the late one (as a
    /// retry that runs just after it would).
    struct GatedClock {
        now: AtomicU64,
        late: AtomicU64,
        gate: AtomicBool,
        entered: (Mutex<bool>, Condvar),
        release: (Mutex<bool>, Condvar),
    }

    impl GatedClock {
        fn new() -> Self {
            Self {
                now: AtomicU64::new(0),
                late: AtomicU64::new(0),
                gate: AtomicBool::new(false),
                entered: (Mutex::new(false), Condvar::new()),
                release: (Mutex::new(false), Condvar::new()),
            }
        }

        /// Block the next `performance_count` call and answer `late` once
        /// released.
        fn hold_next_read(&self, late: u64) {
            self.late.store(late, Ordering::SeqCst);
            self.gate.store(true, Ordering::SeqCst);
        }

        fn wait_until_held(&self) {
            let mut entered = self.entered.0.lock().unwrap();
            while !*entered {
                entered = self.entered.1.wait(entered).unwrap();
            }
        }

        fn release(&self) {
            *self.release.0.lock().unwrap() = true;
            self.release.1.notify_all();
        }
    }

    impl Clock for GatedClock {
        fn now_filetime(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }

        fn performance_count(&self) -> u64 {
            if self.gate.swap(false, Ordering::SeqCst) {
                *self.entered.0.lock().unwrap() = true;
                self.entered.1.notify_all();
                let mut released = self.release.0.lock().unwrap();
                while !*released {
                    released = self.release.1.wait(released).unwrap();
                }
                return self.late.load(Ordering::SeqCst);
            }
            self.now.load(Ordering::SeqCst)
        }
    }

    /// A wake issued before a bounded address wait's deadline must not be
    /// turned into a timeout by the retry that consumes the pending entry.
    /// The retry copies the waiter, re-reads the word and reads the clock
    /// without the thread-table hold, so a wake can land after that copy and
    /// before the timeout removal; the removal must re-check under the hold.
    /// [`GatedClock`] forces exactly that order: the waker reads the clock
    /// before the deadline, the blocked retry reads it after.
    #[test]
    fn address_wait_timeout_does_not_consume_a_pre_deadline_wake() {
        let clock = Arc::new(GatedClock::new());
        let state = Arc::new(ServicesState::new(clock.clone()));
        let mut memory = thread_memory();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 1;
        state.attach_scheduler(&main, &memory).unwrap();
        memory.write_u64(WORD, 0).unwrap();
        memory.write_u64(COMPARE, 0).unwrap();
        // Park with a 10 ms deadline at clock 0 (deadline 100_000 ticks).
        assert_eq!(
            wait_on_address(&state, &memory, main.gs_base, WORD, COMPARE, 8, 10),
            Err(ExitReason::GuestBlocked)
        );
        // The waker will read 50_000 (before the deadline); the blocked retry
        // is made to read 200_000 (after it) on the same call.
        clock.now.store(50_000, Ordering::SeqCst);
        clock.hold_next_read(200_000);
        std::thread::scope(|scope| {
            let state = &state;
            let memory = &memory;
            let clock = &clock;
            let waiter = scope
                .spawn(move || wait_on_address(state, memory, main.gs_base, WORD, COMPARE, 8, 10));
            clock.wait_until_held();
            // Issued while the clock still reads before the deadline.
            wake_by_address(state, WORD, false);
            clock.release();
            assert_eq!(
                waiter.join().unwrap(),
                Ok(true),
                "a wake issued before the deadline was consumed as a timeout"
            );
        });
        assert!(state.threads.lock().unwrap().waits.is_empty());
        state.detach_scheduler(&mut memory, None);
    }

    /// A slice parked on a guest word must not hold its wave indefinitely.
    /// Under the concurrent executor the persistent park is bounded: after
    /// two ULW slices with no wake and no value change it hands the wait back
    /// as `GuestBlocked`, so the wave can complete and the scheduler can
    /// dispatch the guest thread that would store the word. Without the bound
    /// the waiter keeps parking and the receive below times out.
    #[test]
    fn address_wait_hands_back_after_a_bounded_park_under_concurrent_execution() {
        // Private words: the registry is process-global and keyed by guest
        // address, so another test parking on the same word could wake us.
        const BOUNDED_WORD: u64 = 0x12200;
        const BOUNDED_COMPARE: u64 = 0x12208;
        let (state, mut memory, main, _worker, _) = attached_two_thread_state();
        memory.write_u32(BOUNDED_WORD, 0x2a).unwrap();
        memory.write_u32(BOUNDED_COMPARE, 0x2a).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let state = &state;
            let memory = &memory;
            let waiter = scope.spawn(move || {
                let _concurrent = crate::scheduler::ConcurrentOverride::set(true);
                let result = wait_on_address(
                    state,
                    memory,
                    main,
                    BOUNDED_WORD,
                    BOUNDED_COMPARE,
                    4,
                    u32::MAX,
                );
                let _ = tx.send(result);
            });
            let result = match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(result) => result,
                Err(error) => {
                    // Still parked: wake it so the scope can join, then fail.
                    wake_by_address(state, BOUNDED_WORD, false);
                    panic!("the parked slice never released its wave: {error}");
                }
            };
            assert_eq!(result, Err(ExitReason::GuestBlocked));
            waiter.join().unwrap();
        });
        state.detach_scheduler(&mut memory, None);
    }

    /// Under the concurrent executor an unchanged-word wait with an infinite
    /// timeout must hand the slice back at once (the wave worker parks on the
    /// word itself), not sleep a 100 ms ULW slice inside the slice and stall
    /// the whole wave. The pending entry survives the hand-back, so a signal
    /// then completes the resumed wait.
    #[test]
    fn address_wait_hands_back_immediately_under_concurrent_execution() {
        // Private words: the registry is process-global and keyed by guest
        // address, so another test parking on the same word could wake us.
        const IMMEDIATE_WORD: u64 = 0x12300;
        const IMMEDIATE_COMPARE: u64 = 0x12308;
        let (state, mut memory, main, _worker, _) = attached_two_thread_state();
        memory.write_u32(IMMEDIATE_WORD, 0x11).unwrap();
        memory.write_u32(IMMEDIATE_COMPARE, 0x11).unwrap();
        let _concurrent = crate::scheduler::ConcurrentOverride::set(true);
        let started = Instant::now();
        assert_eq!(
            wait_on_address(
                &state,
                &memory,
                main,
                IMMEDIATE_WORD,
                IMMEDIATE_COMPARE,
                4,
                u32::MAX,
            ),
            Err(ExitReason::GuestBlocked)
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(20),
            "the persistent wait slept a ULW slice instead of handing back: {elapsed:?}"
        );
        wake_by_address(&state, IMMEDIATE_WORD, false);
        assert_eq!(
            wait_on_address(
                &state,
                &memory,
                main,
                IMMEDIATE_WORD,
                IMMEDIATE_COMPARE,
                4,
                u32::MAX,
            ),
            Ok(true),
            "the signalled wait did not complete on resume"
        );
        assert!(state.threads.lock().unwrap().waits.is_empty());
        state.detach_scheduler(&mut memory, None);
    }
}
