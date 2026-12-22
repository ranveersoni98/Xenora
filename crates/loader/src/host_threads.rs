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
//! the word registry and the MONITORX/MWAITX park are always on. The
//! generation-counted [`HostParker`] and [`WaitPark`] remain the fallback
//! for waits that have no guest word to wait on.
//!
//! `XENORA_HOST_FREE_THREADS=1` (default off) is the first step of phase 2:
//! [`HostExecutor`] then starts every body on its own host thread without
//! taking the token, so two guest bodies run at the same time and
//! synchronize only through the guest's own words (waited on with the Mach
//! ULW primitives above). The token stays the default because guest memory
//! windows and HLE state are not yet per-thread.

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

/// Shared wait: blocks while the `size`-byte word at `addr` equals
/// `expected`. The kernel compares under its own lock, so a store that
/// lands before the wait returns immediately (no lost wakeup), and a
/// spurious return is possible exactly as with `WaitOnAddress` - callers
/// re-check. Returns whether the word changed; `false` on timeout.
fn wait_word(
    addr: *mut u8,
    size: usize,
    expected: u64,
    reload: impl Fn() -> u64,
    timeout: Option<Duration>,
) -> bool {
    if timeout.is_some_and(|timeout| timeout.is_zero()) {
        return reload() != expected;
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
                        return reload() != expected;
                    };
                    if left.is_zero() {
                        return reload() != expected;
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
            return true;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(4) => {}             // EINTR: retry with remaining time
            Some(60) => return false, // ETIMEDOUT
            _ => return true,         // EFAULT and the like: let the caller look
        }
    }
}

/// Mach user-space word wait on a 32-bit word (see [`wait_word`]).
pub(crate) fn wait_on_u32(addr: &AtomicU32, expected: u32, timeout: Option<Duration>) -> bool {
    wait_word(
        addr.as_ptr().cast(),
        4,
        u64::from(expected),
        || u64::from(addr.load(Ordering::Acquire)),
        timeout,
    )
}

/// Mach user-space word wait on a 64-bit word (see [`wait_word`]).
pub(crate) fn wait_on_u64(addr: &AtomicU64, expected: u64, timeout: Option<Duration>) -> bool {
    wait_word(
        addr.as_ptr().cast(),
        8,
        expected,
        || addr.load(Ordering::Acquire),
        timeout,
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
    /// guest address -> (host address, value observed at park, waiters)
    entries: Mutex<std::collections::BTreeMap<u64, (usize, u32, usize)>>,
    /// Waiters registered, readable without the lock: the guest store path
    /// pays one relaxed load and returns while no waiter is parked.
    active: AtomicU32,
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
    /// `expected`. The returned guard unregisters on drop.
    pub(crate) fn watch(&'static self, address: u64, host: usize, expected: u32) -> WordWatchGuard {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.entry(address).or_insert((host, expected, 0));
        entry.0 = host;
        entry.1 = expected;
        entry.2 += 1;
        drop(entries);
        // Release: the entry fields above must be visible to a store path
        // that observes this count (it then takes the same entry lock).
        self.active.fetch_add(1, Ordering::Release);
        WordWatchGuard {
            watch: self,
            address,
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
        for (&watched, &(host, expected, waiters)) in
            entries.range(address.saturating_sub(3)..address.saturating_add(len.max(1)))
        {
            // SAFETY: the waiter holds a guard, so the host word is the
            // dense region storage of this guest address, alive and
            // aligned for the whole wait. A shared entry wakes on every
            // store (two waiters can park with different observed values
            // and one stored value cannot represent both); otherwise only
            // a word that actually left its parked value wakes, because a
            // same-value store is no release.
            let _ = watched;
            // SAFETY: as above: a registered entry's host word is a live,
            // aligned 4-byte guest word for the waiter's whole wait.
            let word = crate::tso::TsoU32::from_atomic(unsafe { &*(host as *const AtomicU32) });
            if waiters > 1 || word.load_acquire() != expected {
                unsafe { os_sync_wake_by_address_all(host as *mut u8, 4, 0) };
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
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for (&watched, &(host, _, _)) in
            entries.range(address.saturating_sub(3)..address.saturating_add(4))
        {
            let _ = watched;
            // SAFETY: as in `on_store`: a registered entry's host word is a
            // live, aligned 4-byte guest word for the waiter's whole wait.
            unsafe { os_sync_wake_by_address_all(host as *mut u8, 4, 0) };
        }
    }

    /// Wake every waiter: called when the wave pool shuts down, so a slice
    /// parked on a word (which the generation notify cannot reach) still
    /// leaves before its worker is joined.
    pub(crate) fn wake_all(&self) {
        if !self.has_waiters() {
            return;
        }
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for &(host, _, _) in entries.values() {
            // SAFETY: as in `on_store`.
            unsafe { os_sync_wake_by_address_all(host as *mut u8, 4, 0) };
        }
    }
}

/// Unregisters one [`WordWatch`] waiter on drop.
pub(crate) struct WordWatchGuard {
    watch: &'static WordWatch,
    address: u64,
}

impl Drop for WordWatchGuard {
    fn drop(&mut self) {
        let mut entries = self.watch.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&self.address) {
            entry.2 = entry.2.saturating_sub(1);
            if entry.2 == 0 {
                entries.remove(&self.address);
            }
        }
        drop(entries);
        self.watch.active.fetch_sub(1, Ordering::Release);
    }
}

/// Sleeps on a guest word until it changes: registers the word with the
/// [`WordWatch`] first (so a store between the caller's value check and the
/// wait is still seen), then blocks in [`wait_on_u32`] on the word's own
/// host address. Returns whether the word changed (false on timeout).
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
    let changed = wait_on_u32(word, expected, timeout);
    drop(guard);
    changed
}

/// Notify the word registries that the guest stored `len` bytes at
/// `address`. While no waiter is parked this is two counter loads and
/// nothing else, exactly the fast path the registries already had.
pub(crate) fn note_guest_store(address: u64, len: u64) {
    let watch = WordWatch::global();
    let word_waiters = watch.is_some_and(WordWatch::has_waiters);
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
    if word_waiters && let Some(watch) = watch {
        watch.on_store_watched(address, len);
    }
    if monitor_mask != 0 {
        note_monitor_store_mask(address, len, monitor_mask);
    }
}

/// Wake a watched word by guest address (a `WakeByAddress` on it): the
/// parked waiter returns even when the value did not change.
pub(crate) fn wake_watched_word(address: u64) {
    if let Some(watch) = WordWatch::global() {
        watch.wake_address(address);
    }
}

/// Wake every watched word (wave-pool shutdown: a slice parked on a word is
/// not reachable through the global wake generation).
pub(crate) fn wake_all_watched_words() {
    if let Some(watch) = WordWatch::global() {
        watch.wake_all();
    }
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
        || WordWatch::global().is_some_and(WordWatch::has_waiters)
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

/// Parses the `XENORA_HOST_FREE_THREADS` value: only `1` enables the
/// free-running executor; unset and every other value keep the token.
fn parse_free_threads(value: Option<&str>) -> bool {
    value == Some("1")
}

/// `XENORA_HOST_FREE_THREADS=1`, latched once: whether [`HostExecutor`]
/// drops the execution token for guest bodies. Default off, so phase 1 keeps
/// one token and existing behavior is unchanged.
pub(crate) fn free_threads_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        parse_free_threads(std::env::var("XENORA_HOST_FREE_THREADS").ok().as_deref())
    })
}

/// Runs guest-thread bodies on host threads under one [`ExecutionToken`].
///
/// The token keeps guest execution single-threaded, so guest memory and
/// HLE state stay sequential; the host threads exist so a body that
/// blocks can release the token (see [`TokenGuard::relinquish`]) and let
/// another body run, which is exactly the preemption the guest's lock
/// protocols assume. Bodies run one at a time and in spawn order of
/// acquisition; the executor adds no scheduling of its own.
///
/// With `XENORA_HOST_FREE_THREADS=1` the executor drops the token instead
/// (see [`free_threads_enabled`]): every body runs immediately on its own
/// host thread and [`TokenGuard`] becomes a no-op, so the guest's own
/// synchronization words are the only thing that orders the bodies.
#[derive(Clone)]
pub(crate) struct HostExecutor {
    token: std::sync::Arc<ExecutionToken>,
    /// `XENORA_HOST_FREE_THREADS=1`: spawn bodies without the token.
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

    fn with_free(free: bool) -> Self {
        Self {
            token: std::sync::Arc::new(ExecutionToken::new()),
            free,
        }
    }

    /// Run `body` on a new host thread. `body` is called with the token
    /// held and a guard that releases it on return; it may
    /// [`TokenGuard::relinquish`] before a blocking wait and reacquire
    /// afterwards. In free-thread mode the guard is inert and the body runs
    /// at once.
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

/// Process-wide park for blocked guest waits ("preemptive waits",
/// `XENORA_PREEMPTIVE_WAITS=1`).
///
/// A host slice that has parked a guest wait blocks here until a wake site
/// advances the generation. The generation is an atomic that every wake site
/// increments before it re-checks waiters, so the classic lost-wake window is
/// closed: a waiter snapshots the generation *before* probing guest state,
/// and a wake landing between that probe and the park changes the generation
/// the park is waiting for, so it returns immediately instead of sleeping.
/// The mutex is taken only to wait and to notify an actual waiter; a wake
/// with no parked waiter costs one atomic increment.
pub(crate) struct WaitPark {
    generation: AtomicU64,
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
    /// visible to it); only the condvar notification is gated on waiters.
    pub(crate) fn notify(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        if self.waiters.load(Ordering::Relaxed) == 0 {
            return;
        }
        let _guard = self.changed.lock().expect("wait park");
        self.condvar.notify_all();
    }

    /// Block until the generation differs from `expected` or `timeout`
    /// elapses; returns the generation observed. A wake that happened before
    /// the call is observed at once (generation already differs).
    pub(crate) fn park(&self, expected: u64, timeout: Option<Duration>) -> u64 {
        // Register before reading the generation: a notifier that bumps
        // between the read below and the wait must see a waiter and take the
        // mutex, which the wait releases atomically.
        self.waiters.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.changed.lock().expect("wait park");
        let mut current = self.generation.load(Ordering::Acquire);
        while current == expected {
            match timeout {
                Some(timeout) => {
                    let (next, result) = self
                        .condvar
                        .wait_timeout(guard, timeout)
                        .expect("wait park");
                    guard = next;
                    if result.timed_out() {
                        // Backstop only: the wake path is the generation, not
                        // the timeout. Reporting the unchanged generation lets
                        // the caller re-probe and re-park.
                        current = self.generation.load(Ordering::Acquire);
                        break;
                    }
                }
                None => {
                    guard = self.condvar.wait(guard).expect("wait park");
                }
            }
            current = self.generation.load(Ordering::Acquire);
        }
        drop(guard);
        self.waiters.fetch_sub(1, Ordering::AcqRel);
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

/// `XENORA_PREEMPTIVE_WAITS=1`, latched once: the wake sites check it on every
/// signal, so the environment is never read again after the first call.
pub(crate) fn preemptive_waits_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_PREEMPTIVE_WAITS").is_some_and(|value| value == "1")
    })
}

pub(crate) fn wait_park_generation() -> u64 {
    WAIT_PARK.generation()
}

pub(crate) fn notify_wait_park() {
    if preemptive_waits_enabled() {
        WAIT_PARK.notify();
    }
}

pub(crate) fn park_wait(expected: u64, timeout: Option<Duration>) -> u64 {
    WAIT_PARK.park(expected, timeout)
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
        assert!(
            monitor_park_enabled(),
            "MWAITX must use the Mach ULW park without an opt-in"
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
        let executor = HostExecutor::new();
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
        let executor = HostExecutor::new();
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

    /// The env switch is off unless it is exactly `1`, so the default keeps
    /// the token.
    #[test]
    fn free_threads_switch_only_accepts_one() {
        assert!(!parse_free_threads(None));
        assert!(!parse_free_threads(Some("0")));
        assert!(!parse_free_threads(Some("true")));
        assert!(parse_free_threads(Some("1")));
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
        let now = latch.park(seen, Some(Duration::from_secs(1)));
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
                latch.park(seen, Some(Duration::from_secs(5)))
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
        let now = latch.park(seen, Some(Duration::from_millis(20)));
        assert_eq!(now, seen);
        assert!(start.elapsed() >= Duration::from_millis(15));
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
}
