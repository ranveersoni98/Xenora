// SPDX-License-Identifier: GPL-3.0-or-later
//! Host-thread primitives for the token-serialized hybrid scheduler
//! (`XENORA_THREADS=host`).
//!
//! Guest code still runs on one thread at a time: a thread executes only
//! while it holds the single [`ExecutionToken`]. A guest thread that
//! blocks releases the token and parks on a [`HostParker`]; a post from
//! the token holder wakes it through the OS, and it re-acquires the token
//! to recheck its guest state. That gives the guest's lock protocols the
//! preemption semantics they assume without ever running two guest
//! threads concurrently, so guest memory and HLE state stay sequential.
//!
//! Both primitives are built to lose no wakeup: a wake that arrives
//! before its park is remembered in the generation word, so the park
//! returns immediately instead of sleeping forever.
//!
//! Addressable guest words park through the Mach ULW primitives
//! (`os_sync_wait_on_address` / `os_sync_wake_by_address_*`) by default:
//! the word registry and the MONITORX/MWAITX park are always on. A kernel-
//! object wait parks on the object's own condition
//! (`services::events::park_on_object_wait`), not here. The generation-
//! counted [`HostParker`] and [`WaitPark`] remain the fallback for the
//! other waits that have no guest word and no object condition.
//!
//! [`HostExecutor`] starts every body on its own host thread without taking
//! the token by default, matching the native reference thread model: two
//! guest bodies run at the same time and synchronize only through the
//! guest's own words (waited on with the Mach ULW primitives above).
//! `XENORA_HOST_FREE_THREADS=0` restores the token-serialized executor for
//! A/B comparison; it stays the honest fallback while guest memory windows
//! and HLE state are not yet per-thread.
//!
//! # Free-thread wake audit
//!
//! The free path was audited for lost wakes in four places: the terminal
//! checks of [`wait_word`], the wake generation and the value recorded on a
//! [`WordWatch`] entry, waiter registration, and the park/resume loop. Two
//! concrete lost wakes were found and fixed:
//!
//! - When two waiters parked on one word with different observed values and
//!   the later one left first, the entry kept that departed waiter's value,
//!   so a store back to it skipped the wake for the waiter still parked on
//!   the other value. `WatchEntry::expected` now records the divergence for
//!   the entry's whole life
//!   (`shared_entry_still_wakes_after_a_divergent_waiter_leaves`).
//! - The terminal returns of [`wait_word`] - deadline reached, zero timeout,
//!   `ETIMEDOUT`, an untimed error - reported only the word's value, so a
//!   wake recorded while the wait slept was discarded when the deadline
//!   expired. They all report the same settled state now, word or recorded
//!   wake (`timeout_does_not_discard_a_recorded_wake`).
//!
//! One bounded window was closed after that audit: a recorded
//! `WakeByAddress` epoch used to be re-checked only when the ULW wait
//! returned, so a wake that landed after that check but before the kernel
//! enqueued the waiter was acted on at the next return, not at once (it
//! could not hang a caller, because every production park passes a backstop
//! timeout). A parked waiter now waits on its entry's stable epoch word - a
//! separately allocated `AtomicU32` - and every wake source bumps that
//! epoch under the entry lock before it wakes, so the kernel's own compare
//! already sees the wake when the waiter enqueues
//! (`wake_between_the_recheck_and_the_enqueue_is_not_delayed`).
//!
//! # What the token-free default still needs
//!
//! Free mode is the default because the native reference runs real
//! preemptive threads, but it is not a switch flip. Beyond the wake paths
//! above it needs: per-host-thread guest state (CPU registers, TEB, last
//! error) so no two bodies share a "current thread"; exclusive guest-memory
//! windows that quiesce the other bodies instead of assuming the token holder
//! is the only writer; an HLE reentrancy audit for callbacks into guest code
//! taken under service locks; parked slices counted out of the wave width; and
//! an explanation of the v94 wedge recorded in `docs/progress.md`, because a
//! scheduler lost wake that is only a stall under the token would become a
//! data race with free threads. `XENORA_HOST_FREE_THREADS=0` keeps the
//! token-serialized executor available for A/B runs until those are closed.

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// `os_sync_wait_on_address_with_timeout` clock: Mach absolute time.
const OS_CLOCK_MACH_ABSOLUTE_TIME: u32 = 32;

unsafe extern "C" {
    fn os_sync_wait_on_address(addr: *mut u8, value: u64, size: usize, flags: u32) -> i32;
    fn os_sync_wait_on_address_with_timeout(
        addr: *mut u8,
        value: u64,
        size: usize,
        flags: u32,
        clock: u32,
        timeout_ns: u64,
    ) -> i32;
    fn os_sync_wake_by_address_any(addr: *mut u8, size: usize, flags: u32) -> i32;
    fn os_sync_wake_by_address_all(addr: *mut u8, size: usize, flags: u32) -> i32;
}

/// Backoff after an immediate error return from the ULW wait (`EINVAL` for an
/// unusable address, `EFAULT` and the like): the retry loop must not spin
/// hot until its deadline.
const WAIT_ERROR_BACKOFF: Duration = Duration::from_micros(100);

/// Shared wait: blocks while the `size`-byte word at `addr` equals
/// `expected`. The kernel compares under its own lock, so a store that
/// lands before the wait returns immediately (no lost wakeup). A return is
/// not necessarily a wake: with a deadline, the word is re-read and only a
/// changed word - or a wake the caller recorded through `woken` - counts;
/// otherwise the wait resumes until the deadline. An immediate error return
/// backs off instead of spinning.
///
/// `woken` is the caller's record of an explicit wake beside the word, or
/// `None` when it keeps none. Returns whether the word changed, or a
/// recorded wake appeared; `false` on timeout, and only when neither
/// happened - a recorded wake survives a deadline or an error return. A
/// bare wait (`None`) keeps its historical contract: any positive return
/// from the kernel ends it, while a timeout still reports only the word.
fn wait_word(
    addr: *mut u8,
    size: usize,
    expected: u64,
    reload: impl Fn() -> u64,
    timeout: Option<Duration>,
    woken: Option<&dyn Fn() -> bool>,
) -> bool {
    // Every terminal return reports the same thing, so none of them may
    // bypass it: a timeout or an error is no evidence against a wake that
    // was recorded while the wait slept. Without a record only the word
    // speaks, so a bare timeout stays a timeout.
    let settled = || reload() != expected || woken.is_some_and(|woken| woken());
    if timeout.is_some_and(|timeout| timeout.is_zero()) {
        return settled();
    }
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    loop {
        // SAFETY: the caller guarantees `addr` is a live, aligned
        // `size`-byte atomic word that outlives this call.
        let result = unsafe {
            match deadline {
                None => os_sync_wait_on_address(addr, expected, size, 0),
                Some(deadline) => {
                    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                        return settled();
                    };
                    if left.is_zero() {
                        return settled();
                    }
                    os_sync_wait_on_address_with_timeout(
                        addr,
                        expected,
                        size,
                        0,
                        OS_CLOCK_MACH_ABSOLUTE_TIME,
                        left.as_nanos().min(u128::from(u64::MAX)) as u64,
                    )
                }
            }
        };
        if result >= 0 {
            // A bare wait has no record to consult: the kernel's positive
            // return is its whole signal. A recorded wait re-checks both.
            if woken.is_none_or(|woken| woken()) || reload() != expected {
                return true;
            }
            // A spurious return: keep waiting until the word changes, a
            // recorded wake appears, or the deadline passes.
            continue;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(4) => {}                 // EINTR: retry with the remaining time
            Some(60) => return settled(), // ETIMEDOUT
            _ => {
                // EINVAL/EFAULT and the like: an immediate error return is
                // not a wake. Back off so the retry cannot spin hot; an
                // untimed wait hands the error to its caller after one
                // backoff instead of sleeping forever.
                std::thread::sleep(WAIT_ERROR_BACKOFF);
                if deadline.is_none() {
                    return settled();
                }
            }
        }
    }
}

/// Mach user-space word wait on a 32-bit word with a caller-supplied record
/// of an explicit wake (see [`wait_word`]).
fn wait_on_u32_recorded(
    addr: &AtomicU32,
    expected: u32,
    timeout: Option<Duration>,
    woken: Option<&dyn Fn() -> bool>,
) -> bool {
    wait_word(
        addr.as_ptr().cast(),
        4,
        u64::from(expected),
        || u64::from(addr.load(Ordering::Acquire)),
        timeout,
        woken,
    )
}

/// Mach user-space word wait on a 32-bit word (see [`wait_word`]). A bare
/// wait keeps the historical contract: any positive return ends it.
pub(crate) fn wait_on_u32(addr: &AtomicU32, expected: u32, timeout: Option<Duration>) -> bool {
    wait_on_u32_recorded(addr, expected, timeout, None)
}

/// Mach user-space word wait on a 64-bit word (see [`wait_word`]).
pub(crate) fn wait_on_u64(addr: &AtomicU64, expected: u64, timeout: Option<Duration>) -> bool {
    wait_word(
        addr.as_ptr().cast(),
        8,
        expected,
        || addr.load(Ordering::Acquire),
        timeout,
        None,
    )
}

/// Wakes one (`all == false`) or every thread waiting on `addr`.
pub(crate) fn wake_u32(addr: &AtomicU32, all: bool) {
    // SAFETY: `addr` is a live, aligned 4-byte atomic.
    unsafe {
        if all {
            os_sync_wake_by_address_all(addr.as_ptr().cast(), 4, 0);
        } else {
            os_sync_wake_by_address_any(addr.as_ptr().cast(), 4, 0);
        }
    }
}

/// Wakes one (`all == false`) or every thread waiting on `addr`.
pub(crate) fn wake_u64(addr: &AtomicU64, all: bool) {
    // SAFETY: `addr` is a live, aligned 8-byte atomic.
    unsafe {
        if all {
            os_sync_wake_by_address_all(addr.as_ptr().cast(), 8, 0);
        } else {
            os_sync_wake_by_address_any(addr.as_ptr().cast(), 8, 0);
        }
    }
}

/// Registry of guest synchronization words that parked waiters wait on,
/// keyed by guest address: the word's host address plus a waiter count.
/// A guest store that hits an entry wakes the waiters blocked in
/// [`wait_on_u32`] on that host word, so the guest's own release CAS is
/// the wake source - no fabricated permit. Always active; entries exist
/// only while a waiter is parked.
pub(crate) struct WordWatch {
    entries: Mutex<std::collections::BTreeMap<u64, WatchEntry>>,
    /// Waiters registered, readable without the lock: the guest store path
    /// pays one relaxed load and returns while no waiter is parked.
    active: AtomicU32,
}

/// One watched guest word: its host address, the value a waiter observed
/// before parking, how many waiters share it, and its wake epoch. Every wake
/// source bumps the epoch under this entry's lock and a parked waiter waits
/// on the epoch word itself, so the kernel's compare covers the gap between
/// the waiter's last check and its enqueue.
struct WatchEntry {
    host: usize,
    /// The value every parked waiter observed, or `None` once two waiters
    /// parked with different values: one stored value cannot represent both,
    /// so the entry then wakes on every store until it empties. It must stay
    /// `None` after one of those waiters leaves - the remaining waiter still
    /// parked on its own value, and a store back to the departed one is a
    /// change for it.
    expected: Option<u32>,
    waiters: usize,
    /// Stable, separately allocated wake epoch: it is never moved or
    /// recycled while a waiter holds it (the guard keeps an `Arc`), so the
    /// kernel can compare against it across the waiter's enqueue.
    epoch: std::sync::Arc<AtomicU32>,
}

/// Record a wake on `entry` and release every waiter on it: the epoch bump
/// under the entry lock is what a parked waiter's kernel compare observes,
/// and the wakes release waiters already enqueued - on the epoch, and on the
/// guest word for a bare ULW wait that keeps no record.
fn wake_entry(entry: &WatchEntry) {
    entry.epoch.fetch_add(1, Ordering::Release);
    // SAFETY: an entry exists only while a waiter holds its guard, so the
    // guest word is live and aligned; the epoch lives in its own allocation
    // kept alive by the same guard.
    unsafe {
        os_sync_wake_by_address_all(entry.host as *mut u8, 4, 0);
        os_sync_wake_by_address_all(entry.epoch.as_ptr().cast(), 4, 0);
    }
}

impl WordWatch {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(std::collections::BTreeMap::new()),
            active: AtomicU32::new(0),
        }
    }

    /// The process-wide registry, always present: addressable guest words
    /// wait through Mach ULW by default. The `Option` return keeps callers
    /// that probe for the registry source-compatible; it is never `None`.
    pub(crate) fn global() -> Option<&'static WordWatch> {
        static WATCH: std::sync::OnceLock<WordWatch> = std::sync::OnceLock::new();
        Some(WATCH.get_or_init(WordWatch::new))
    }

    /// Register a waiter on the 4-byte word at guest `address` whose host
    /// address is `host`, with the value the waiter observed before
    /// parking: a store only wakes it when the word no longer reads
    /// `expected` - or always, while the entry is shared by waiters that
    /// observed different values. The returned guard unregisters on drop.
    pub(crate) fn watch(&'static self, address: u64, host: usize, expected: u32) -> WordWatchGuard {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.entry(address).or_insert_with(|| WatchEntry {
            host,
            expected: Some(expected),
            waiters: 0,
            epoch: std::sync::Arc::new(AtomicU32::new(0)),
        });
        entry.host = host;
        if entry.waiters == 0 {
            entry.expected = Some(expected);
        } else if entry.expected != Some(expected) {
            // Two waiters parked on one word with different observed
            // values: keep the divergence for the entry's whole life.
            entry.expected = None;
        }
        entry.waiters += 1;
        // Snapshot the epoch under the lock, before the waiter can enqueue:
        // a wake that lands after this point bumps the word the kernel will
        // compare against, and one that landed before it belongs to an
        // earlier check of the guest state.
        let epoch = std::sync::Arc::clone(&entry.epoch);
        let seen = epoch.load(Ordering::Acquire);
        drop(entries);
        // Release: the entry fields above must be visible to a store path
        // that observes this count (it then takes the same entry lock).
        self.active.fetch_add(1, Ordering::Release);
        WordWatchGuard {
            watch: self,
            address,
            epoch,
            seen,
        }
    }

    /// Whether any waiter is registered: one acquire load, no lock.
    pub(crate) fn has_waiters(&self) -> bool {
        self.active.load(Ordering::Acquire) != 0
    }

    /// A guest store of `len` bytes at `address` touched the word: wake
    /// every waiter on it. Cheap miss: one map probe under the lock only
    /// when the registry is non-empty.
    pub(crate) fn on_store(&self, address: u64, len: u64) {
        if !self.has_waiters() {
            return;
        }
        self.on_store_watched(address, len);
    }

    /// [`Self::on_store`] for a caller that already observed a waiter.
    fn on_store_watched(&self, address: u64, len: u64) {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        // A watched word is 4 bytes, so an entry starting up to 3 bytes
        // before the store still overlaps it (the previous range started at
        // the store address and missed exactly those sub-word waits).
        for (&watched, entry) in
            entries.range(address.saturating_sub(3)..address.saturating_add(len.max(1)))
        {
            // SAFETY: the waiter holds a guard, so the host word is the
            // dense region storage of this guest address, alive and
            // aligned for the whole wait. A shared entry wakes on every
            // store (two waiters can park with different observed values
            // and one stored value cannot represent both, which `expected`
            // records as `None`); otherwise only a word that actually left
            // its parked value wakes, because a same-value store is no
            // release.
            let _ = watched;
            // SAFETY: as above: a registered entry's host word is a live,
            // aligned 4-byte guest word for the waiter's whole wait.
            let word =
                crate::tso::TsoU32::from_atomic(unsafe { &*(entry.host as *const AtomicU32) });
            let value = word.load_acquire();
            if entry.waiters > 1 || entry.expected != Some(value) {
                // The guest wrote this word with a plain copy, so a waiter's
                // acquire load has no release store to synchronize with.
                // Republish the value the guest left with x86's release
                // ordering before the wake: a waiter that reads it acquire
                // then observes everything stored before it, including the
                // bytes behind the published value.
                let _published = word.store_release(value);
                wake_entry(entry);
            }
        }
    }

    /// Wake every waiter whose watched word overlaps `address`, whatever the
    /// word now holds: a `WakeByAddress` returns its waiter even when the
    /// value is unchanged, so the parked word wait must end too.
    pub(crate) fn wake_address(&self, address: u64) {
        if !self.has_waiters() {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for (&watched, entry) in
            entries.range_mut(address.saturating_sub(3)..address.saturating_add(4))
        {
            let _ = watched;
            // Record the wake under the lock the parked waiter registers
            // under: the epoch bump is what the kernel compares against, so
            // a wake landing before the waiter enqueues is not lost.
            wake_entry(entry);
        }
    }

    /// Wake every waiter: called when the wave pool shuts down, so a slice
    /// parked on a word (which the generation notify cannot reach) still
    /// leaves before its worker is joined.
    pub(crate) fn wake_all(&self) {
        if !self.has_waiters() {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for entry in entries.values_mut() {
            wake_entry(entry);
        }
    }
}

/// Unregisters one [`WordWatch`] waiter on drop.
pub(crate) struct WordWatchGuard {
    watch: &'static WordWatch,
    address: u64,
    /// The entry's stable wake epoch word: kept alive by this guard even if
    /// the entry empties, so the waiter can always compare against it.
    epoch: std::sync::Arc<AtomicU32>,
    /// The epoch value read under the entry lock when this waiter
    /// registered.
    seen: u32,
}

impl WordWatchGuard {
    /// The entry's stable wake epoch word.
    fn epoch(&self) -> &AtomicU32 {
        &self.epoch
    }

    /// The epoch value read when this waiter registered.
    fn seen(&self) -> u32 {
        self.seen
    }

    /// Whether the entry recorded a wake since this waiter registered.
    /// Every wake source bumps the epoch under the entry lock, so this is
    /// never missed whatever the ULW wait returns.
    fn woken(&self) -> bool {
        self.epoch.load(Ordering::Acquire) != self.seen
    }
}

impl Drop for WordWatchGuard {
    fn drop(&mut self) {
        let mut entries = self.watch.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&self.address) {
            entry.waiters = entry.waiters.saturating_sub(1);
            if entry.waiters == 0 {
                entries.remove(&self.address);
            }
        }
        drop(entries);
        self.watch.active.fetch_sub(1, Ordering::Release);
    }
}

/// Sleeps on a guest word until it changes: registers the word with the
/// [`WordWatch`] first (so a store between the caller's value check and the
/// wait is still seen), re-reads the word once registration is done, then
/// blocks on the entry's epoch word - the word every wake source bumps
/// before it wakes - so the kernel's compare covers the enqueue. Returns
/// whether the word changed or a wake was recorded (false on timeout).
pub(crate) fn park_on_word(
    watch: &'static WordWatch,
    address: u64,
    host: usize,
    expected: u32,
    timeout: Option<Duration>,
) -> bool {
    let guard = watch.watch(address, host, expected);
    // SAFETY: the caller passes the host address of the dense guest word
    // (from `dense_write_span`), aligned and alive for the wait; the guard
    // keeps the registry entry alive for the same span.
    let word = unsafe { &*(host as *const AtomicU32) };
    // A store between the caller's value check and this registration is not
    // folded into the epoch snapshot below: the store path takes the same
    // entry lock, so its store is visible here even though its epoch bump
    // already happened before the snapshot. Without this read the waiter
    // would sleep until its timeout on a wake it never saw as a bump.
    if word.load(Ordering::Acquire) != expected {
        drop(guard);
        return true;
    }
    // Wait on the entry's epoch word, not on the guest word: the waker bumps
    // the epoch under the entry lock before it wakes, so a wake that lands
    // between this waiter's last check and its kernel enqueue is covered by
    // the kernel's own compare (it already sees the bumped epoch), instead
    // of being remembered only for the next return.
    let epoch = guard.epoch();
    let seen = guard.seen();
    let recorded_wake = || guard.woken() || word.load(Ordering::Acquire) != expected;
    let changed = wait_word(
        epoch.as_ptr().cast(),
        4,
        u64::from(seen),
        || u64::from(epoch.load(Ordering::Acquire)),
        timeout,
        Some(&recorded_wake),
    );
    drop(guard);
    changed
}

/// Notify the word registries that the guest stored `len` bytes at
/// `address`. While no waiter is parked this is two counter loads and
/// nothing else, exactly the fast path the registries already had.
pub(crate) fn note_guest_store(address: u64, len: u64) {
    let watch = WordWatch::global().expect("the word registry is always on");
    let word_waiters = watch.has_waiters();
    let monitor_mask = MONITOR_PARK_MASK.load(Ordering::Acquire);
    if !word_waiters && monitor_mask == 0 {
        return;
    }
    // The guest store already happened on this host thread as a plain copy
    // (`GuestMemory`), and the wake below is an opaque syscall. x86 orders
    // that store before the later loads and wake; ARM does not, so publish
    // it with the full StoreLoad fence first (a one-way release store would
    // not order store-then-load). Only paid while a waiter is registered.
    crate::tso::store_load_fence();
    if word_waiters {
        watch.on_store_watched(address, len);
    }
    if monitor_mask != 0 {
        note_monitor_store_mask(address, len, monitor_mask);
    }
}

/// Wake a watched word by guest address (a `WakeByAddress` on it): the
/// parked waiter returns even when the value did not change.
pub(crate) fn wake_watched_word(address: u64) {
    WordWatch::global()
        .expect("the word registry is always on")
        .wake_address(address);
}

/// Wake every watched word (wave-pool shutdown: a slice parked on a word is
/// not reachable through the global wake generation).
pub(crate) fn wake_all_watched_words() {
    WordWatch::global()
        .expect("the word registry is always on")
        .wake_all();
}

/// Slots in the lock-free MONITORX/MWAITX park registry. A waiter that finds
/// none still waits on the word with its timeout, it just has no store-side
/// wake; the bounded park re-checks afterwards.
const MONITOR_PARK_SLOTS: usize = 8;

/// One guest word a MONITORX/MWAITX waiter is parked on. Registration is
/// lock-free and allocation-free (the hot spin path must not allocate or take
/// a global lock): a waiter claims a slot with a CAS, publishes its fields,
/// then sets its bit in [`MONITOR_PARK_MASK`]. A guest store scans only the
/// published bits and wakes the OS wait when the word left its expected value.
struct MonitorParkSlot {
    address: AtomicU64,
    host: AtomicUsize,
    expected: AtomicU32,
    /// 0 free, 1 claimed, 2 published.
    state: AtomicU32,
}

impl MonitorParkSlot {
    const NEW: Self = Self {
        address: AtomicU64::new(0),
        host: AtomicUsize::new(0),
        expected: AtomicU32::new(0),
        state: AtomicU32::new(0),
    };
}

static MONITOR_PARKS: [MonitorParkSlot; MONITOR_PARK_SLOTS] =
    [const { MonitorParkSlot::NEW }; MONITOR_PARK_SLOTS];
static MONITOR_PARK_MASK: AtomicU32 = AtomicU32::new(0);

/// One claimed monitor slot, released on drop.
struct MonitorParkGuard {
    index: usize,
}

impl Drop for MonitorParkGuard {
    fn drop(&mut self) {
        MONITOR_PARK_MASK.fetch_and(!(1 << self.index), Ordering::AcqRel);
        MONITOR_PARKS[self.index].state.store(0, Ordering::Release);
    }
}

fn reserve_monitor_park(address: u64, host: usize, expected: u32) -> Option<MonitorParkGuard> {
    for (index, slot) in MONITOR_PARKS.iter().enumerate() {
        if slot
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        slot.address.store(address, Ordering::Relaxed);
        slot.host.store(host, Ordering::Relaxed);
        slot.expected.store(expected, Ordering::Relaxed);
        slot.state.store(2, Ordering::Release);
        MONITOR_PARK_MASK.fetch_or(1 << index, Ordering::Release);
        return Some(MonitorParkGuard { index });
    }
    None
}

/// Wake monitor waiters whose word a guest store of `len` bytes at `address`
/// touched. One relaxed mask load while nobody is parked.
fn note_monitor_store(address: u64, len: u64) {
    let mask = MONITOR_PARK_MASK.load(Ordering::Acquire);
    if mask == 0 {
        return;
    }
    note_monitor_store_mask(address, len, mask);
}

/// [`note_monitor_store`] for a caller that already read the published mask.
fn note_monitor_store_mask(address: u64, len: u64, mut mask: u32) {
    let end = address.saturating_add(len.max(1));
    while mask != 0 {
        let index = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        let slot = &MONITOR_PARKS[index];
        if slot.state.load(Ordering::Acquire) != 2 {
            continue;
        }
        let watched = slot.address.load(Ordering::Relaxed);
        if address >= watched.saturating_add(4) || watched >= end {
            continue;
        }
        let expected = slot.expected.load(Ordering::Relaxed);
        let host = slot.host.load(Ordering::Relaxed);
        // SAFETY: a published slot was filled by a waiter that holds a live,
        // aligned 4-byte guest word at `host`; the waiter clears the mask
        // before releasing the slot, so a slot seen here is alive (or was and
        // is being reused, in which case the address check above only admits a
        // wake for the same word, which is at worst spurious).
        // SAFETY: same live aligned word.
        let word = crate::tso::TsoU32::from_atomic(unsafe { &*(host as *const AtomicU32) });
        if word.load_acquire() != expected {
            // SAFETY: same live aligned word.
            unsafe { os_sync_wake_by_address_all(host as *mut u8, 4, 0) };
        }
    }
}

/// Whether MWAITX may actually park on the monitored word: always true, so
/// an addressable monitored word uses the Mach ULW park by default. This is
/// not a claim that parking helps every title: the first live paired run with
/// the park on stalled earlier than every run without it (markers never left
/// 108), so that evidence remains in the changelog and a run that regresses
/// should be diagnosed rather than silently switched back off.
pub(crate) fn monitor_park_enabled() -> bool {
    true
}

/// Park on the 4-byte guest word at `address` (host address `host`) while it
/// still reads `expected`, waking when a guest store touches it or `timeout`
/// passes. Registers before waiting, so a store between the caller's monitor
/// read and this call is seen by the kernel's compare (no lost wake).
/// Returns whether the word changed. When every slot is busy the wait still
/// happens, just without the store-side wake.
pub(crate) fn park_on_monitor(
    address: u64,
    host: usize,
    expected: u32,
    timeout: Option<Duration>,
) -> bool {
    // SAFETY: the caller passes the host address of an aligned, live 4-byte
    // guest word inside a dense region.
    let word = unsafe { &*(host as *const AtomicU32) };
    let guard = reserve_monitor_park(address, host, expected);
    let changed = wait_on_u32(word, expected, timeout);
    drop(guard);
    changed
}

/// Whether any waiter is registered on the word registry. Locked RMW
/// lowerings consult this: while a waiter exists, they must take the
/// checked helper path (which stores through `GuestMemory` and therefore
/// reaches [`note_guest_store`]) instead of an inline CAS that would write
/// the word invisibly to the registry. One relaxed load when disabled.
pub(crate) fn word_watch_active() -> bool {
    MONITOR_PARK_MASK.load(Ordering::Acquire) != 0
        || WordWatch::global()
            .expect("the word registry is always on")
            .has_waiters()
}

/// The single execution token: only its holder runs guest code.
#[derive(Default)]
pub(crate) struct ExecutionToken {
    held: Mutex<bool>,
    released: Condvar,
}

impl ExecutionToken {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Take the token, waiting while another thread holds it.
    pub(crate) fn acquire(&self) {
        let mut held = self.held.lock().expect("execution token");
        while *held {
            held = self.released.wait(held).expect("execution token");
        }
        *held = true;
    }

    /// Release the token and wake one waiter.
    pub(crate) fn release(&self) {
        let mut held = self.held.lock().expect("execution token");
        *held = false;
        self.released.notify_one();
    }
}

/// Parses the `XENORA_HOST_FREE_THREADS` value: free threads are the
/// default, and only `0` selects the token-serialized executor.
fn parse_free_threads(value: Option<&str>) -> bool {
    value != Some("0")
}

/// `XENORA_HOST_FREE_THREADS`, latched once: whether [`HostExecutor`] drops
/// the execution token for guest bodies. On by default (`=0` keeps the
/// token), matching the native reference thread model.
pub(crate) fn free_threads_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        parse_free_threads(std::env::var("XENORA_HOST_FREE_THREADS").ok().as_deref())
    })
}

/// Runs guest-thread bodies on host threads, free-running by default.
///
/// In free mode (the default) every body runs immediately on its own host
/// thread and [`TokenGuard`] is inert, so the guest's own synchronization
/// words are the only thing that orders the bodies - the native reference
/// thread model.
///
/// With `XENORA_HOST_FREE_THREADS=0` the executor keeps one
/// [`ExecutionToken`] instead (see [`free_threads_enabled`]). The token then
/// keeps guest execution single-threaded, so guest memory and HLE state stay
/// sequential; the host threads exist so a body that blocks can release the
/// token (see [`TokenGuard::relinquish`]) and let another body run, which is
/// exactly the preemption the guest's lock protocols assume. Bodies run one
/// at a time and in spawn order of acquisition; the executor adds no
/// scheduling of its own.
#[derive(Clone)]
pub(crate) struct HostExecutor {
    token: std::sync::Arc<ExecutionToken>,
    /// `XENORA_HOST_FREE_THREADS=0` is false: keep the token.
    free: bool,
}

impl HostExecutor {
    pub(crate) fn new() -> Self {
        Self::with_free(free_threads_enabled())
    }

    /// A token-free executor, for tests that must not depend on the
    /// process-wide latched environment.
    #[cfg(test)]
    fn new_free() -> Self {
        Self::with_free(true)
    }

    /// A token-serialized executor, for tests of the `=0` path that must not
    /// depend on the process-wide latched environment.
    #[cfg(test)]
    fn new_token() -> Self {
        Self::with_free(false)
    }

    fn with_free(free: bool) -> Self {
        Self {
            token: std::sync::Arc::new(ExecutionToken::new()),
            free,
        }
    }

    /// Run `body` on a new host thread. In token mode `body` is called with
    /// the token held and a guard that releases it on return; it may
    /// [`TokenGuard::relinquish`] before a blocking wait and reacquire
    /// afterwards. In free-thread mode (the default) the guard is inert and
    /// the body runs at once.
    pub(crate) fn spawn<F, R>(&self, body: F) -> std::thread::JoinHandle<R>
    where
        F: FnOnce(&mut TokenGuard<'_>) -> R + Send + 'static,
        R: Send + 'static,
    {
        let token = std::sync::Arc::clone(&self.token);
        let free = self.free;
        std::thread::spawn(move || {
            let mut guard = if free {
                TokenGuard {
                    token: &token,
                    held: false,
                    free: true,
                }
            } else {
                token.acquire();
                TokenGuard {
                    token: &token,
                    held: true,
                    free: false,
                }
            };
            let result = body(&mut guard);
            guard.restore();
            result
        })
    }

    /// The shared execution token (diagnostic; the executor keeps no
    /// queue of its own).
    pub(crate) fn token(&self) -> &ExecutionToken {
        &self.token
    }
}

/// Keeps the execution token held across a guest body, releasing it at
/// the end of the body even on a panic unwind.
pub(crate) struct TokenGuard<'a> {
    token: &'a ExecutionToken,
    held: bool,
    /// Free-thread mode: `relinquish`/`reacquire` are no-ops because the
    /// body never held the token.
    free: bool,
}

impl TokenGuard<'_> {
    /// Release the token before a blocking wait, so other guest bodies can
    /// run while this one waits.
    pub(crate) fn relinquish(&mut self) {
        if self.held {
            self.token.release();
            self.held = false;
        }
    }

    /// Reacquire the token after a blocking wait, before touching guest
    /// state again.
    pub(crate) fn reacquire(&mut self) {
        if !self.held && !self.free {
            self.token.acquire();
            self.held = true;
        }
    }

    fn restore(&mut self) {
        self.reacquire();
    }
}

impl Drop for TokenGuard<'_> {
    fn drop(&mut self) {
        if self.held {
            self.token.release();
        }
    }
}

/// A one-word parker whose wakeups are counted, not latched: `wake`
/// increments the generation and `park(expected)` returns as soon as the
/// generation differs from `expected`, so a wake between the caller's
/// check and its park is observed instead of lost.
#[derive(Default)]
pub(crate) struct HostParker {
    generation: AtomicU64,
    lock: Mutex<()>,
    changed: Condvar,
}

impl HostParker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The current generation; snapshot it before checking guest state
    /// and pass it to [`Self::park`].
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Wake every parked waiter.
    pub(crate) fn wake(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        // Notify under the lock so a waiter that observed the generation
        // change cannot re-check between our increment and notification.
        let _guard = self.lock.lock().expect("host parker");
        self.changed.notify_all();
    }

    /// Park until the generation differs from `expected` or `timeout`
    /// elapses; returns the current generation. Returns immediately when a
    /// wake already happened.
    pub(crate) fn park_for(&self, expected: u64, timeout: Option<std::time::Duration>) -> u64 {
        let mut guard = self.lock.lock().expect("host parker");
        loop {
            let now = self.generation.load(Ordering::Acquire);
            if now != expected {
                return now;
            }
            guard = match timeout {
                Some(timeout) => {
                    let (guard, result) = self
                        .changed
                        .wait_timeout(guard, timeout)
                        .expect("host parker");
                    if result.timed_out() {
                        // Deadline reached: report the (unchanged)
                        // generation instead of waiting another full
                        // timeout forever.
                        return self.generation.load(Ordering::Acquire);
                    }
                    guard
                }
                None => self.changed.wait(guard).expect("host parker"),
            };
        }
    }

    /// Park until the generation differs from `expected`, or until
    /// `deadline` (microseconds of this parker's clock) passes; returns the
    /// current generation. Returns immediately when a wake already happened.
    pub(crate) fn park(&self, expected: u64, deadline: Option<u64>) -> u64 {
        let timeout = deadline.map(|deadline| {
            std::time::Duration::from_micros(deadline.saturating_sub(self.clock_now()))
        });
        self.park_for(expected, timeout)
    }

    /// Monotonic microseconds for deadlines. Injectable so tests do not
    /// sleep on the wall clock.
    fn clock_now(&self) -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let start = START.get_or_init(std::time::Instant::now);
        start.elapsed().as_micros() as u64
    }
}

/// Process-wide park for blocked guest waits ("preemptive waits", chosen by
/// the scheduler; `XENORA_PREEMPTIVE_WAITS=1` is only the A/B switch for that
/// choice, never a switch for the wake path itself).
///
/// A host slice that has parked a guest wait blocks here until a wake site
/// advances the generation. A waiter snapshots the generation *before*
/// probing guest state, so a wake landing between that probe and the park is
/// observed instead of lost.
///
/// Kernel-object waits do not park here: a thread blocked on a waitable
/// sleeps on that object's own condition, which the signal path notifies
/// while it holds the object lock (`services::events::park_on_object_wait`),
/// so a release reaches it directly instead of a turn loop draining this
/// park. This park remains for the other wait shapes, and a parked slice's
/// 1 s backstop is only a safety net for a signal path that does not notify.
///
/// The notifier bumps the generation *while holding the same mutex* the
/// waiter holds across its generation check and its wait. That serialization
/// is the correctness argument: either the notifier runs first and the
/// waiter's check (under the mutex, after the notifier released it) sees the
/// new generation, or the waiter is already waiting (it released the mutex
/// atomically) and the notifier's signal reaches it. An earlier fast path
/// bumped the generation and then read a waiter counter, returning without
/// the mutex when it read zero; `park` incremented that counter and read the
/// generation with `Acquire`/`Release` only. That is the Dekker store/load
/// pattern, and `Acquire`/`Release` does not forbid both threads reading the
/// other's old value, so the notifier could skip the signal while the waiter
/// still parked on the old generation (see the Rust atomics ordering
/// documentation, <https://doc.rust-lang.org/std/sync/atomic/enum.Ordering.html>,
/// and the C++ memory model it follows).
///
/// The `waiters` counter below is not a wake decision and does not revive
/// that fast path: [`Self::notify`] takes the mutex and bumps the generation
/// unconditionally, and only then reads the counter to skip the condvar
/// signal when nobody is parked. A waiter that registers after that read
/// still sees the bumped generation when it takes the mutex, and a waiter
/// that registered first was counted under the mutex before it waited, so
/// the signal is never skipped for it.
pub(crate) struct WaitPark {
    generation: AtomicU64,
    /// Waiters parked on this park, maintained under `changed`. Only gates
    /// the condvar signal (see the type docs), never the generation bump.
    waiters: AtomicUsize,
    changed: Mutex<()>,
    condvar: Condvar,
}

impl Default for WaitPark {
    fn default() -> Self {
        Self {
            generation: AtomicU64::new(0),
            waiters: AtomicUsize::new(0),
            changed: Mutex::new(()),
            condvar: Condvar::new(),
        }
    }
}

impl WaitPark {
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Advance the generation and release every parked waiter. The bump is
    /// unconditional (a wake before the waiter registers must still be
    /// visible to it) and happens under the park mutex, so it cannot slip
    /// between a waiter's generation check and its wait: see [`WaitPark`].
    /// Only the signal is skipped when no waiter is parked.
    pub(crate) fn notify(&self) {
        let _guard = self.changed.lock().expect("wait park");
        self.generation.fetch_add(1, Ordering::Release);
        if self.waiters.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.condvar.notify_all();
    }

    /// Block until the generation differs from `expected` or `timeout`
    /// elapses; returns the generation observed. A wake that happened before
    /// the call is observed at once (generation already differs).
    pub(crate) fn park(&self, expected: u64, timeout: Duration) -> u64 {
        let started = std::time::Instant::now();
        let mut guard = self.changed.lock().expect("wait park");
        self.waiters.fetch_add(1, Ordering::Relaxed);
        let mut current = self.generation.load(Ordering::Acquire);
        while current == expected {
            // A spurious wake must not restart a direct worker's deadline.
            let Some(left) = timeout.checked_sub(started.elapsed()) else {
                break;
            };
            let (next, result) = self
                .condvar
                .wait_timeout(guard, left)
                .expect("wait park");
            guard = next;
            if result.timed_out() {
                // Backstop only: the wake path is the generation, not
                // the timeout. Reporting the unchanged generation lets
                // the caller re-probe and re-park.
                current = self.generation.load(Ordering::Acquire);
                break;
            }
            current = self.generation.load(Ordering::Acquire);
        }
        self.waiters.fetch_sub(1, Ordering::Relaxed);
        current
    }
}

/// The process-wide [`WaitPark`] every parked guest wait shares: a wake site
/// does not have to know which waiter it completed.
static WAIT_PARK: WaitPark = WaitPark {
    generation: AtomicU64::new(0),
    waiters: AtomicUsize::new(0),
    changed: Mutex::new(()),
    condvar: Condvar::new(),
};

/// `XENORA_PREEMPTIVE_WAITS=1`, latched once: the scheduler reads it when it
/// decides whether a slice parks preemptively, so the environment is never
/// read again after the first call. It does not gate the wake path (see
/// [`notify_wait_park`]).
pub(crate) fn preemptive_waits_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_PREEMPTIVE_WAITS").is_some_and(|value| value == "1")
    })
}

pub(crate) fn wait_park_generation() -> u64 {
    WAIT_PARK.generation()
}

/// Release every waiter parked on [`WAIT_PARK`]. Unconditional: whether a
/// signal is needed is decided by the parked-waiter count inside
/// [`WaitPark::notify`], not by the `XENORA_PREEMPTIVE_WAITS` switch, which
/// only selects whether the scheduler parks a slice preemptively (see
/// [`preemptive_waits_enabled`]). A release that arrives before a waiter
/// parks is still remembered in the generation.
pub(crate) fn notify_wait_park() {
    WAIT_PARK.notify();
}

pub(crate) fn park_wait(expected: u64, timeout: Option<Duration>) -> u64 {
    // Every caller passes a backstop timeout; the untimed park was dead.
    WAIT_PARK.park(
        expected,
        timeout.expect("a wait park always has a backstop timeout"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn token_serializes_holders() {
        let token = Arc::new(ExecutionToken::new());
        let inside = Arc::new(AtomicU64::new(0));
        let peak = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let token = Arc::clone(&token);
            let inside = Arc::clone(&inside);
            let peak = Arc::clone(&peak);
            handles.push(std::thread::spawn(move || {
                for _ in 0..50 {
                    token.acquire();
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    inside.fetch_sub(1, Ordering::SeqCst);
                    token.release();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "two guest threads ran together"
        );
    }

    #[test]
    fn word_watch_wakes_a_waiter_on_guest_store() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = Arc::new(AtomicU32::new(0));
        let guest = 0x1234_5678u64;
        let guard = watch.watch(guest, word.as_ptr() as usize, 0);
        let waiter_word = Arc::clone(&word);
        let waiter =
            std::thread::spawn(move || wait_on_u32(&waiter_word, 0, Some(Duration::from_secs(5))));
        std::thread::sleep(Duration::from_millis(20));
        word.store(1, Ordering::SeqCst);
        watch.on_store(guest, 4);
        assert!(waiter.join().unwrap());
        drop(guard);
    }

    #[test]
    fn word_waiter_wakes_on_registered_store() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = Arc::new(AtomicU32::new(0));
        let host = word.as_ptr() as usize;
        let store_word = Arc::clone(&word);
        let waiter = std::thread::spawn(move || {
            park_on_word(watch, 0x5000, host, 0, Some(Duration::from_secs(5)))
        });
        std::thread::sleep(Duration::from_millis(20));
        store_word.store(7, Ordering::SeqCst);
        watch.on_store(0x5000, 4);
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn word_waiter_ignores_same_value_store() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = Arc::new(AtomicU32::new(3));
        let host = word.as_ptr() as usize;
        let waiter = std::thread::spawn(move || {
            park_on_word(watch, 0x6000, host, 3, Some(Duration::from_millis(50)))
        });
        std::thread::sleep(Duration::from_millis(10));
        // The word still reads the parked value: no wake, the wait times out.
        watch.on_store(0x6000, 4);
        assert!(!waiter.join().unwrap());
    }

    #[test]
    fn word_watch_unregisters_on_guard_drop() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = AtomicU32::new(0);
        let guard = watch.watch(0x1000, word.as_ptr() as usize, 0);
        assert!(!watch.entries.lock().unwrap().is_empty());
        drop(guard);
        assert!(watch.entries.lock().unwrap().is_empty());
    }

    /// The Mach ULW word paths are the default, with no environment switch:
    /// the process-wide registry exists and MWAITX may park.
    #[test]
    fn mach_word_wait_is_the_default() {
        assert!(
            WordWatch::global().is_some(),
            "the word registry must be present without an opt-in"
        );
    }

    /// The default registry (not a test-local one) wakes a parked word waiter
    /// when the guest store path reports the store.
    #[test]
    fn default_word_watch_park_wakes_on_guest_store() {
        let watch = WordWatch::global().expect("the word registry is always on");
        let word = Arc::new(AtomicU32::new(0));
        let host = word.as_ptr() as usize;
        let guest = 0x7000_1000u64;
        let waiter = std::thread::spawn(move || {
            park_on_word(watch, guest, host, 0, Some(Duration::from_secs(5)))
        });
        std::thread::sleep(Duration::from_millis(20));
        word.store(1, Ordering::SeqCst);
        note_guest_store(guest, 4);
        assert!(
            waiter.join().unwrap(),
            "the guest store did not wake the default word park"
        );
    }

    /// Store-load litmus at the `note_guest_store` adoption point: each
    /// thread stores its own word, reports the store (the StoreLoad fence
    /// runs while a word is watched), then loads the other thread's word with
    /// an acquire load. x86 forbids both loads reading 0; without the fence
    /// Apple Silicon's store buffers can produce exactly that.
    #[test]
    fn note_guest_store_fences_store_load_while_watching() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let watched = AtomicU32::new(0);
        let guest = 0x7000_4000u64;
        for _ in 0..2_000 {
            let _guard = watch.watch(guest, watched.as_ptr() as usize, 0);
            let x = Arc::new(crate::tso::TsoU32::new(0));
            let y = Arc::new(crate::tso::TsoU32::new(0));
            let (x1, y1) = (Arc::clone(&x), Arc::clone(&y));
            let first = std::thread::spawn(move || {
                x1.store_relaxed(1);
                note_guest_store(guest, 4);
                y1.load_acquire()
            });
            let (x2, y2) = (Arc::clone(&x), Arc::clone(&y));
            let second = std::thread::spawn(move || {
                y2.store_relaxed(1);
                note_guest_store(guest, 4);
                x2.load_acquire()
            });
            let (a, b) = (first.join().unwrap(), second.join().unwrap());
            assert!(
                !(a == 0 && b == 0),
                "both loads read 0: note_guest_store did not fence StoreLoad"
            );
        }
    }

    /// Store-buffering litmus through the real store path: each thread stores
    /// its own word, reports the store to [`note_guest_store`] while a waiter
    /// is registered on the process-wide registry (so the StoreLoad fence
    /// runs), then loads the other thread's word with an acquire load. x86
    /// forbids both loads reading 0. The relaxed control is the same loop with
    /// the ordering removed - a relaxed store and no helper call - and must
    /// reorder at least once, otherwise the first assertion proves nothing.
    #[test]
    fn note_guest_store_prevents_store_buffering_that_a_relaxed_store_allows() {
        fn reorders(ordered: bool, guest: u64, iterations: usize) -> usize {
            let mut observed = 0usize;
            for _ in 0..iterations {
                let x = Arc::new(crate::tso::TsoU32::new(0));
                let y = Arc::new(crate::tso::TsoU32::new(0));
                let (x1, y1) = (Arc::clone(&x), Arc::clone(&y));
                let first = std::thread::spawn(move || {
                    if ordered {
                        let _token = x1.store_release(1);
                        note_guest_store(guest, 4);
                    } else {
                        let _token = x1.store_relaxed(1);
                    }
                    y1.load_acquire()
                });
                let (x2, y2) = (Arc::clone(&x), Arc::clone(&y));
                let second = std::thread::spawn(move || {
                    if ordered {
                        let _token = y2.store_release(1);
                        note_guest_store(guest, 4);
                    } else {
                        let _token = y2.store_relaxed(1);
                    }
                    x2.load_acquire()
                });
                let (a, b) = (first.join().unwrap(), second.join().unwrap());
                if a == 0 && b == 0 {
                    observed += 1;
                }
            }
            observed
        }

        let watch = WordWatch::global().expect("the word registry is always on");
        let watched = AtomicU32::new(0);
        let guest = 0x7000_6000u64;
        let guard = watch.watch(guest, watched.as_ptr() as usize, 0);
        assert_eq!(
            reorders(true, guest, 2_000),
            0,
            "both loads read 0: note_guest_store did not fence StoreLoad"
        );
        drop(guard);
        assert!(
            reorders(false, guest, 50_000) > 0,
            "the relaxed control never reordered: the litmus proves nothing"
        );
    }

    /// Publication litmus through the real store path: the writer leaves the
    /// data as a plain store, copies the flag with a plain store, then reports
    /// the store to [`note_guest_store`]. A waiter parked on the flag through
    /// [`park_on_word`] is woken only after the helper republished the flag
    /// with a release store, so its acquire reads must see the data. This
    /// exercises the end-to-end publication path; it does not isolate the
    /// word's release store from the wake epoch's own release edge.
    #[test]
    fn note_guest_store_publishes_before_waking_a_parked_waiter() {
        const DATA: u64 = 0x0123_4567_89ab_cdef;
        let watch = WordWatch::global().expect("the word registry is always on");
        let guest = 0x7000_7000u64;
        for _ in 0..200 {
            let flag = Arc::new(AtomicU32::new(0));
            let data = Arc::new(crate::tso::TsoWord::new(0));
            let host = flag.as_ptr() as usize;
            let waiter = std::thread::spawn(move || {
                park_on_word(watch, guest, host, 0, Some(Duration::from_secs(5)))
            });
            // Wait until the waiter is registered, so the writer cannot race
            // the park: the helper only publishes while an entry exists.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !watch.entries.lock().unwrap().contains_key(&guest) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the waiter never registered"
                );
                std::thread::yield_now();
            }
            let (writer_data, writer_flag) = (Arc::clone(&data), Arc::clone(&flag));
            let writer = std::thread::spawn(move || {
                writer_data.store_relaxed(DATA);
                writer_flag.store(1, Ordering::Relaxed);
                note_guest_store(guest, 4);
            });
            assert!(waiter.join().unwrap(), "the parked waiter was not woken");
            assert_eq!(
                data.load_acquire(),
                DATA,
                "the flag was visible before the data it publishes"
            );
            writer.join().unwrap();
        }
    }

    /// A store-side wake through the default registry also releases a bare
    /// Mach ULW wait, the shape the scheduler's address park uses.
    #[test]
    fn default_word_watch_wakes_a_bare_word_wait() {
        let watch = WordWatch::global().expect("the word registry is always on");
        let word = Arc::new(AtomicU32::new(0));
        let host = word.as_ptr() as usize;
        let guest = 0x7000_2000u64;
        let _guard = watch.watch(guest, host, 0);
        let waiter_word = Arc::clone(&word);
        let waiter =
            std::thread::spawn(move || wait_on_u32(&waiter_word, 0, Some(Duration::from_secs(5))));
        std::thread::sleep(Duration::from_millis(20));
        word.store(1, Ordering::SeqCst);
        note_guest_store(guest, 4);
        assert!(
            waiter.join().unwrap(),
            "the guest store did not wake the Mach ULW wait"
        );
    }

    #[test]
    fn word_wait_returns_immediately_when_value_differs() {
        let word = AtomicU32::new(5);
        assert!(wait_on_u32(&word, 4, Some(Duration::from_millis(100))));
    }

    #[test]
    fn word_wake_releases_a_waiter() {
        let word = Arc::new(AtomicU32::new(0));
        let waiter_word = Arc::clone(&word);
        let waiter =
            std::thread::spawn(move || wait_on_u32(&waiter_word, 0, Some(Duration::from_secs(5))));
        std::thread::sleep(Duration::from_millis(20));
        word.store(1, Ordering::SeqCst);
        wake_u32(&word, false);
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn word_wait_times_out_without_wake() {
        let word = AtomicU32::new(0);
        let start = std::time::Instant::now();
        assert!(!wait_on_u32(&word, 0, Some(Duration::from_millis(30))));
        assert!(start.elapsed() >= Duration::from_millis(20));
    }

    /// A wake recorded while the wait sleeps must not be discarded when the
    /// deadline expires: the caller parked on a snapshot of the guest state,
    /// and the record is its only evidence that a release happened during
    /// the wait. Reporting a plain timeout would make the caller re-park on
    /// that stale snapshot.
    #[test]
    fn timeout_does_not_discard_a_recorded_wake() {
        let word = AtomicU32::new(0);
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let setter_flag = Arc::clone(&woken);
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            setter_flag.store(true, Ordering::Release);
        });
        // The word never changes and no kernel wake is issued: only the
        // deadline can end this wait, and the recorded wake is what the
        // terminal check must consult before reporting a timeout.
        let changed = wait_word(
            word.as_ptr().cast(),
            4,
            0,
            || u64::from(word.load(Ordering::Acquire)),
            Some(Duration::from_millis(200)),
            Some(&|| woken.load(Ordering::Acquire)),
        );
        setter.join().unwrap();
        assert!(
            changed,
            "the deadline discarded a wake recorded while waiting"
        );
    }

    /// A positive ULW return is not necessarily a wake. `reload` keeps
    /// reporting the parked value while the real word differs, so the kernel
    /// returns at once on every attempt; the wait must re-check and resume
    /// until its deadline instead of reporting completion.
    #[test]
    fn word_wait_rechecks_a_return_that_did_not_change_the_word() {
        let word = AtomicU32::new(5);
        let start = std::time::Instant::now();
        let changed = wait_word(
            word.as_ptr().cast(),
            4,
            0,
            || 0,
            Some(Duration::from_millis(20)),
            Some(&|| false),
        );
        assert!(!changed, "an unchanged word was reported as changed");
        assert!(
            start.elapsed() >= Duration::from_millis(15),
            "the spurious return ended the wait before its deadline"
        );
    }

    /// An immediate error return (an unusable address here) is not a wake
    /// either: the wait backs off and runs to its deadline instead of
    /// spinning hot or reporting a change.
    #[cfg(target_os = "macos")]
    #[test]
    fn immediate_error_return_backs_off_until_the_deadline() {
        let before = thread_cpu_time();
        let start = std::time::Instant::now();
        let changed = wait_word(
            std::ptr::null_mut(),
            4,
            0,
            || 0,
            Some(Duration::from_millis(80)),
            Some(&|| false),
        );
        assert!(!changed, "an error return was reported as a wake");
        assert!(
            start.elapsed() >= Duration::from_millis(60),
            "an immediate error return did not wait out the deadline"
        );
        let cpu = thread_cpu_time() - before;
        assert!(
            cpu < Duration::from_millis(40),
            "the error retry spun instead of backing off: {cpu:?} of CPU"
        );
    }

    /// The re-check must not swallow an explicit wake: a wake recorded by the
    /// registry ends the park even when the word still holds its value.
    #[test]
    fn word_park_returns_on_a_registry_wake_without_a_value_change() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = Arc::new(AtomicU32::new(0));
        let host = word.as_ptr() as usize;
        let guest = 0x9200u64;
        let waiter = std::thread::spawn(move || {
            park_on_word(watch, guest, host, 0, Some(Duration::from_secs(5)))
        });
        std::thread::sleep(Duration::from_millis(20));
        watch.wake_address(guest);
        let start = std::time::Instant::now();
        assert!(
            waiter.join().unwrap(),
            "a recorded wake did not end the word park"
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// CPU time this thread has used: Mach `THREAD_BASIC_INFO` user+system
    /// time. Reading the current thread's own accounting keeps the check
    /// independent of every other test running in this process.
    #[cfg(target_os = "macos")]
    fn thread_cpu_time() -> Duration {
        #[repr(C)]
        #[derive(Default)]
        struct TimeValue {
            seconds: i32,
            microseconds: i32,
        }
        #[repr(C)]
        #[derive(Default)]
        struct ThreadBasicInfo {
            user_time: TimeValue,
            system_time: TimeValue,
            cpu_usage: i32,
            policy: i32,
            run_state: i32,
            flags: i32,
            suspend_count: i32,
            sleep_time: i32,
        }
        // SAFETY: `pthread_mach_thread_np` names this thread's Mach port
        // (no new send right, so nothing to deallocate), and `thread_info`
        // fills at most the ten integers of THREAD_BASIC_INFO.
        unsafe {
            let thread = libc::pthread_mach_thread_np(libc::pthread_self());
            let mut info = ThreadBasicInfo::default();
            let mut count =
                (std::mem::size_of::<ThreadBasicInfo>() / std::mem::size_of::<i32>()) as u32;
            let status = libc::thread_info(
                thread,
                libc::THREAD_BASIC_INFO as u32,
                (&mut info as *mut ThreadBasicInfo).cast(),
                &mut count,
            );
            assert_eq!(status, 0, "thread_info failed");
            Duration::from_secs(
                u64::from(info.user_time.seconds as u32)
                    + u64::from(info.system_time.seconds as u32),
            ) + Duration::from_micros(
                u64::from(info.user_time.microseconds as u32)
                    + u64::from(info.system_time.microseconds as u32),
            )
        }
    }

    /// A parked MONITORX/MWAITX waiter sleeps in `os_sync_wait_on_address`
    /// instead of spinning: while parked it must consume almost no CPU, and a
    /// registered guest store to its word must wake it before the timeout.
    #[cfg(target_os = "macos")]
    #[test]
    fn parked_monitor_waiter_consumes_no_cpu_and_wakes_on_store() {
        let word = Arc::new(AtomicU32::new(0));
        let host = word.as_ptr() as usize;
        let waiter = std::thread::spawn(move || {
            let before = thread_cpu_time();
            let changed = park_on_monitor(0x8000, host, 0, Some(Duration::from_millis(300)));
            (changed, thread_cpu_time() - before)
        });
        std::thread::sleep(Duration::from_millis(100));
        word.store(1, Ordering::SeqCst);
        note_guest_store(0x8000, 4);
        let (changed, cpu) = waiter.join().unwrap();
        assert!(changed, "the registered store did not wake the waiter");
        assert!(
            cpu < Duration::from_millis(50),
            "parked waiter burned {cpu:?} of CPU"
        );
    }

    /// The write lands between MONITORX's read of the word and MWAITX's park:
    /// the park compares the word under the kernel's lock, so it returns at
    /// once instead of sleeping until the timeout.
    #[test]
    fn monitor_park_after_a_store_is_not_a_lost_wake() {
        let word = AtomicU32::new(0);
        let host = word.as_ptr() as usize;
        word.store(9, Ordering::SeqCst);
        let start = std::time::Instant::now();
        assert!(park_on_monitor(
            0x9000,
            host,
            0,
            Some(Duration::from_secs(5))
        ));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn word_wait_64_wakes() {
        let word = Arc::new(AtomicU64::new(7));
        let waiter_word = Arc::clone(&word);
        let waiter =
            std::thread::spawn(move || wait_on_u64(&waiter_word, 7, Some(Duration::from_secs(5))));
        std::thread::sleep(Duration::from_millis(20));
        word.store(8, Ordering::SeqCst);
        wake_u64(&word, true);
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn executor_serializes_bodies() {
        let executor = HostExecutor::new_token();
        let inside = Arc::new(AtomicU64::new(0));
        let peak = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let executor = executor.clone();
            let inside = Arc::clone(&inside);
            let peak = Arc::clone(&peak);
            handles.push(executor.spawn(move |_guard| {
                for _ in 0..50 {
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    inside.fetch_sub(1, Ordering::SeqCst);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1, "two bodies ran together");
    }

    #[test]
    fn relinquished_token_lets_another_body_run() {
        let executor = HostExecutor::new_token();
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let a = {
            let executor = executor.clone();
            let log = Arc::clone(&log);
            let gate = Arc::clone(&gate);
            executor.spawn(move |guard| {
                log.lock().unwrap().push("a-start");
                // Block like a guest wait: release the token first.
                guard.relinquish();
                let (lock, cond) = &*gate;
                let mut opened = lock.lock().unwrap();
                while !*opened {
                    opened = cond.wait(opened).unwrap();
                }
                drop(opened);
                guard.reacquire();
                log.lock().unwrap().push("a-end");
            })
        };
        // The first body must be running before the second is spawned, so
        // the token order is deterministic.
        let start = std::time::Instant::now();
        while !log.lock().unwrap().contains(&"a-start") {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "body A never started"
            );
            std::thread::yield_now();
        }
        let b = {
            let executor = executor.clone();
            let log = Arc::clone(&log);
            let gate = Arc::clone(&gate);
            executor.spawn(move |_guard| {
                log.lock().unwrap().push("b-start");
                let (lock, cond) = &*gate;
                *lock.lock().unwrap() = true;
                cond.notify_all();
                log.lock().unwrap().push("b-end");
            })
        };
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            vec!["a-start", "b-start", "b-end", "a-end"],
            "a blocked body must not stop the other body"
        );
    }

    /// Free threads are the default; only `0` restores the token.
    #[test]
    fn free_threads_default_on_and_zero_keeps_the_token() {
        assert!(parse_free_threads(None));
        assert!(parse_free_threads(Some("1")));
        assert!(parse_free_threads(Some("true")));
        assert!(!parse_free_threads(Some("0")));
    }

    /// Two bodies run at the same time without the token and hand a word
    /// back and forth with the Mach ULW wait/wake primitives. Under the
    /// token the waiter would hold it while parked, the writer could never
    /// run, and both waits would time out.
    #[test]
    fn free_executor_hands_a_word_between_two_host_threads() {
        let executor = HostExecutor::new_free();
        let word = Arc::new(AtomicU32::new(0));

        let waiter = {
            let executor = executor.clone();
            let word = Arc::clone(&word);
            executor.spawn(move |guard| {
                // Free-thread mode: neither call may block on the token.
                guard.relinquish();
                guard.reacquire();
                assert!(
                    wait_on_u32(&word, 0, Some(Duration::from_secs(5))),
                    "the writer never ran: the bodies were still serialized"
                );
                word.store(2, Ordering::Release);
                wake_u32(&word, true);
            })
        };
        let writer = {
            let executor = executor.clone();
            let word = Arc::clone(&word);
            executor.spawn(move |_guard| {
                word.store(1, Ordering::Release);
                wake_u32(&word, true);
                assert!(
                    wait_on_u32(&word, 1, Some(Duration::from_secs(5))),
                    "the waiter never answered"
                );
                assert_eq!(word.load(Ordering::Acquire), 2);
            })
        };
        waiter.join().unwrap();
        writer.join().unwrap();
        assert_eq!(word.load(Ordering::Acquire), 2);
    }

    #[test]
    fn wake_before_park_is_not_lost() {
        let parker = Arc::new(HostParker::new());
        let seen = parker.generation();
        parker.wake();
        // The wake already happened: parking on the stale generation
        // must return immediately instead of blocking.
        let start = std::time::Instant::now();
        let now = parker.park(seen, None);
        assert_ne!(now, seen);
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn park_wakes_on_concurrent_wake() {
        let parker = Arc::new(HostParker::new());
        let seen = parker.generation();
        let waiter = {
            let parker = Arc::clone(&parker);
            std::thread::spawn(move || parker.park(seen, None))
        };
        std::thread::sleep(Duration::from_millis(20));
        parker.wake();
        let woke = waiter.join().unwrap();
        assert_ne!(woke, seen);
    }

    #[test]
    fn park_deadline_expires_without_wake() {
        let parker = HostParker::new();
        let seen = parker.generation();
        let start = std::time::Instant::now();
        let now = parker.park(seen, Some(parker.clock_now() + 20_000));
        assert_eq!(now, seen);
        assert!(start.elapsed() >= Duration::from_millis(15));
    }

    /// Lost-wake litmus: the waiter snapshots the generation, checks the
    /// wait state (still unsignaled), and the setter then signals in the
    /// window between that check and the park. The park must observe the
    /// changed generation and return at once, never sleep for the timeout.
    #[test]
    fn wait_park_set_between_check_and_park_is_not_lost() {
        let latch = WaitPark::default();
        let seen = latch.generation();
        // Waiter's check: nothing ready at `seen`.
        // Setter lands after the check, before the park.
        latch.notify();
        let start = std::time::Instant::now();
        let now = latch.park(seen, Duration::from_secs(1));
        assert_ne!(now, seen, "the wake must survive the check/park window");
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "a lost wake would have slept for the full timeout"
        );
    }

    /// Two-thread handoff: one thread blocks in `park`, the other notifies.
    #[test]
    fn wait_park_handoffs_between_two_threads() {
        let latch = Arc::new(WaitPark::default());
        let seen = latch.generation();
        let (parked_tx, parked_rx) = std::sync::mpsc::channel();
        let waiter = {
            let latch = Arc::clone(&latch);
            std::thread::spawn(move || {
                parked_tx.send(()).unwrap();
                latch.park(seen, Duration::from_secs(5))
            })
        };
        parked_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        latch.notify();
        let woke = waiter.join().unwrap();
        assert_ne!(woke, seen);
    }

    #[test]
    fn wait_park_timeout_reports_the_unchanged_generation() {
        let latch = WaitPark::default();
        let seen = latch.generation();
        let start = std::time::Instant::now();
        let now = latch.park(seen, Duration::from_millis(20));
        assert_eq!(now, seen);
        assert!(start.elapsed() >= Duration::from_millis(15));
    }

    /// A wake must not slip between a parker's generation check and its
    /// wait. The park mutex is held across that check-and-wait, so a
    /// notifier serializes with it: while the mutex is held, `notify` may
    /// not complete. The old fast path bumped the generation and then read a
    /// zero waiter count, signalling without the mutex; a concurrently
    /// registering waiter could still load the old generation (the
    /// `Acquire`/`Release` Dekker pattern) and sleep through the wake. Under
    /// that code the notifier finishes while the lock is held, so this test
    /// fails there and passes only when the bump is serialized.
    #[test]
    fn notify_serializes_with_the_park_check_and_wait() {
        let latch = Arc::new(WaitPark::default());
        let guard = latch.changed.lock().expect("wait park");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let notifier = {
            let latch = Arc::clone(&latch);
            std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                latch.notify();
                done_tx.send(()).unwrap();
            })
        };
        started_rx.recv().unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "notify completed while the park lock was held: a wake can be lost"
        );
        drop(guard);
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("notify after the park lock is released");
        notifier.join().unwrap();
    }

    /// The wake path depends on parked waiters, not on the env switch that
    /// only decides whether the scheduler parks preemptively: with
    /// `XENORA_PREEMPTIVE_WAITS` unset, a waiter parked in the process-wide
    /// [`WAIT_PARK`] must still be released by [`notify_wait_park`]. While
    /// that switch gated the notify, this slept to its backstop and returned
    /// the unchanged generation.
    #[test]
    fn notify_wait_park_wakes_a_parked_waiter_without_the_env_switch() {
        let seen = wait_park_generation();
        let (parked_tx, parked_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            parked_tx.send(()).unwrap();
            park_wait(seen, Some(Duration::from_millis(300)))
        });
        parked_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        notify_wait_park();
        let woke = waiter.join().unwrap();
        assert_ne!(
            woke, seen,
            "notify_wait_park did not release the parked waiter"
        );
    }

    /// A store inside a watched 4-byte word but starting after its first
    /// byte still wakes the waiter: the registry matches overlapping
    /// ranges, not only keys at or above the store address.
    #[test]
    fn sub_word_store_wakes_the_containing_word_waiter() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = Arc::new(AtomicU32::new(0));
        let host = word.as_ptr() as usize;
        let guest = 0x2000u64;
        let waiter_word = Arc::clone(&word);
        let waiter =
            std::thread::spawn(move || wait_on_u32(&waiter_word, 0, Some(Duration::from_secs(5))));
        let _guard = watch.watch(guest, host, 0);
        std::thread::sleep(Duration::from_millis(20));
        word.store(0x0000_0100, Ordering::SeqCst);
        watch.on_store(guest + 2, 1);
        assert!(
            waiter.join().unwrap(),
            "sub-word store did not wake the waiter"
        );
    }

    /// `WakeByAddress` returns its waiter even when the value did not
    /// change, so the explicit wake must end the Mach wait directly.
    #[test]
    fn wake_address_releases_the_word_wait_without_a_value_change() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = Arc::new(AtomicU32::new(0));
        let host = word.as_ptr() as usize;
        let guest = 0x3000u64;
        let waiter_word = Arc::clone(&word);
        let waiter =
            std::thread::spawn(move || wait_on_u32(&waiter_word, 0, Some(Duration::from_secs(5))));
        let _guard = watch.watch(guest, host, 0);
        std::thread::sleep(Duration::from_millis(20));
        watch.wake_address(guest);
        assert!(
            waiter.join().unwrap(),
            "wake_address did not release the waiter"
        );
    }

    /// Two waiters parked on one word with different observed values make
    /// the entry shared. When the later one leaves first the entry is alone
    /// again but still records *its* value; a store back to that value is
    /// still a change for the remaining waiter, which parked on the other
    /// one. The entry must not forget the divergence and let that waiter
    /// sleep until its timeout.
    #[test]
    fn shared_entry_still_wakes_after_a_divergent_waiter_leaves() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = Arc::new(AtomicU32::new(5));
        let host = word.as_ptr() as usize;
        let guest = 0x4800u64;
        // Waiter 1 parks at 5; the word moves to 9 and waiter 2 parks at 9;
        // waiter 2 then leaves first, so the entry is alone and records 9.
        let first = watch.watch(guest, host, 5);
        let second = watch.watch(guest, host, 9);
        drop(second);
        // The waiter's own timeout is long, and it reports through a channel:
        // only an actual wake can answer within the bound below. (The wait's
        // return value alone cannot tell a wake from a timeout, because the
        // word really did change by the time a timeout returns.)
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter_word = Arc::clone(&word);
        let waiter = std::thread::spawn(move || {
            tx.send(wait_on_u32(&waiter_word, 5, Some(Duration::from_secs(30))))
                .unwrap();
        });
        std::thread::sleep(Duration::from_millis(20));
        // The word moves to the value the entry still records, which is a
        // change for the parked waiter: it waits on 5, not 9.
        word.store(9, Ordering::SeqCst);
        watch.on_store(guest, 4);
        let woken = rx.recv_timeout(Duration::from_millis(800)).unwrap_or(false);
        // Release the waiter either way so it does not outlive the test.
        word.store(5, Ordering::SeqCst);
        wake_u32(&word, true);
        waiter.join().unwrap();
        drop(first);
        assert!(
            woken,
            "the remaining waiter was not woken by a store that changed its word"
        );
    }

    /// Two waiters may park on one word with different observed values; the
    /// entry cannot keep both, so a shared entry wakes on every store.
    #[test]
    fn shared_word_entry_wakes_on_any_store() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = Arc::new(AtomicU32::new(5));
        let host = word.as_ptr() as usize;
        let guest = 0x4000u64;
        let first_guard = watch.watch(guest, host, 5);
        let _second_guard = watch.watch(guest, host, 5);
        let waiter_word = Arc::clone(&word);
        let waiter =
            std::thread::spawn(move || wait_on_u32(&waiter_word, 5, Some(Duration::from_secs(5))));
        std::thread::sleep(Duration::from_millis(20));
        // The word still reads 5: a lone entry would not wake, a shared one does.
        watch.on_store(guest, 4);
        assert!(waiter.join().unwrap());
        drop(first_guard);
    }

    /// A wake that lands after the waiter's last check but before its kernel
    /// enqueue must not be delayed to the next return. The waiter sleeps on
    /// the entry's epoch word, which the waker bumps before waking, so the
    /// kernel's compare already sees the wake when the waiter enqueues.
    #[test]
    fn wake_between_the_recheck_and_the_enqueue_is_not_delayed() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = AtomicU32::new(0);
        let host = word.as_ptr() as usize;
        let guest = 0x9400u64;
        let guard = watch.watch(guest, host, 0);
        let epoch = guard.epoch();
        let seen = guard.seen();
        // The waiter checked (no wake at `seen`) and is about to enqueue.
        watch.wake_address(guest);
        let start = std::time::Instant::now();
        let changed = wait_word(
            epoch.as_ptr().cast(),
            4,
            u64::from(seen),
            || u64::from(epoch.load(Ordering::Acquire)),
            Some(Duration::from_secs(5)),
            Some(&|| guard.woken()),
        );
        drop(guard);
        assert!(changed, "the wake was not reported");
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "a wake before the enqueue was delayed: {:?}",
            start.elapsed()
        );
    }

    /// A store that lands between the caller's value check and registration
    /// is not folded into the waiter's epoch snapshot: the epoch was already
    /// bumped before the snapshot, but the word is re-read after registering
    /// (the store path takes the same entry lock), so the park returns at
    /// once instead of sleeping until its timeout.
    #[test]
    fn store_before_registration_is_not_folded_into_the_epoch_snapshot() {
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = AtomicU32::new(0);
        let host = word.as_ptr() as usize;
        let guest = 0x9500u64;
        // A first waiter registers, the word changes and the store is
        // reported, then that waiter leaves and the entry (with its epoch)
        // is gone.
        let first = watch.watch(guest, host, 0);
        word.store(1, Ordering::SeqCst);
        watch.on_store(guest, 4);
        drop(first);
        // The second waiter's caller checked the word before that store. It
        // now registers on a fresh epoch and must not sleep on it.
        let start = std::time::Instant::now();
        assert!(park_on_word(
            watch,
            guest,
            host,
            0,
            Some(Duration::from_millis(600))
        ));
        assert!(
            start.elapsed() < Duration::from_millis(300),
            "a store before registration was folded into the snapshot: {:?}",
            start.elapsed()
        );
    }
}
