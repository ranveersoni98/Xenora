// SPDX-License-Identifier: GPL-3.0-or-later

//! Event, semaphore and mutex objects and waits. A wait that cannot
//! resolve at once blocks the guest thread if a scheduler is attached, and is
//! unsupported otherwise.
//!
//! A futex-word change is only a recheck hint, never a signal. For the
//! futex-manager shape -- a single-object park on a slot semaphore -- the
//! scheduler must transfer a real permit (a `ReleaseSemaphore` post) before the
//! wait may complete. Completing it from the word alone would free a slot the
//! futex word still names, because the guest's wait wrapper unregisters its
//! slot as soon as the wait returns. A mutex wait is likewise completed only by
//! a real ownership transfer. Event waits may use the hint, since the guest
//! re-reads the latch and re-parks harmlessly.

use super::threads::{Pending, PendingWait, ThreadTable, WaitProbe};
use super::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOACCESS,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, GuestObject, ObjectState, ServicesState,
};
use crate::cpu::{CpuState, ExitReason, Register};
use crate::imports::CallbackStart;
use crate::memory::{GuestMemory, MemoryError};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

const CREATE_EVENT_MANUAL_RESET: u32 = 0x0001;
const CREATE_EVENT_INITIAL_SET: u32 = 0x0002;
pub(super) const EVENT_MODIFY_STATE: u32 = 0x0002;
pub(super) const SYNCHRONIZE: u32 = 0x0010_0000;
pub(super) const EVENT_ALL_ACCESS: u32 = 0x001f_0003;
const WAIT_OBJECT_0: u64 = 0;
pub(super) const INFINITE: u32 = u32::MAX;
pub(super) const TICKS_PER_MILLI: u64 = 10_000;
pub(super) const WAIT_TIMEOUT: u64 = 258;
pub(super) const WAIT_FAILED: u64 = u32::MAX as u64;
const WAIT_ABANDONED_0: u64 = 0x80;

const SEMAPHORE_ALL_ACCESS: u32 = 0x001f_0003;
const SEMAPHORE_MODIFY_STATE: u32 = 2;
const MAX_SEMAPHORE_NAME_UNITS: usize = 260;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_INVALID_NAME: u32 = 123;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_TOO_MANY_POSTS: u32 = 298;

const MUTEX_ALL_ACCESS: u32 = 0x001f_0001;
const CREATE_MUTEX_INITIAL_OWNER: u32 = 1;
const ERROR_NOT_OWNER: u32 = 288;

/// Size of a guest `SECURITY_ATTRIBUTES` on the 64-bit guest ABI:
/// `nLength`, `lpSecurityDescriptor` and `bInheritHandle`, with padding.
const SECURITY_ATTRIBUTES_SIZE: usize = 24;

/// Validate a guest `SECURITY_ATTRIBUTES` pointer for the create calls.
/// A null pointer needs nothing; a non-null one must be readable for the
/// whole record, faulting like the sibling services that dereference guest
/// pointers. The contents are then ignored: Xenora has no ACL model, so the
/// security descriptor and inherit flag do not change the object created.
fn validate_security_attributes(memory: &GuestMemory, attributes: u64) -> Result<(), ExitReason> {
    if attributes == 0 {
        return Ok(());
    }
    memory
        .validate_access(attributes, SECURITY_ATTRIBUTES_SIZE, "read")
        .map_err(ExitReason::MemoryFault)
}

pub(super) enum Waitable {
    Event {
        manual_reset: bool,
        signaled: bool,
        /// Auto-reset signals already assigned to parked waiters. Windows
        /// hands a synchronization event's signal directly to one waiter
        /// at `SetEvent` time, so back-to-back sets each release a waiter
        /// even before the first one runs; a single boolean would collapse
        /// them into one and strand the rest. `signaled` stays the stored
        /// latch for the no-waiter case (and the whole state of a
        /// manual-reset event).
        pending: u32,
        /// Bumped by every `PulseEvent`. A waiter parked before the bump
        /// sees the advance as readiness for that member; the pulse does
        /// not change `signaled`, so it never latches for later waiters.
        pulse_epoch: u64,
    },
    Semaphore {
        count: i32,
        maximum: i32,
        name: Option<SemaphoreName>,
    },
    /// Owned by a guest TEB; the owner may acquire it recursively.
    Mutex {
        owner: Option<u64>,
        recursion: u32,
        /// The owner ended without releasing it.
        abandoned: bool,
        name: Option<SemaphoreName>,
    },
    /// Signaled for good once the guest thread has ended.
    Thread { id: u32, exit_code: Option<u32> },
}

pub(super) struct SemaphoreName {
    // Spawned guests share the backing object table. Their namespaces are
    // distinct, and a weak reference does not keep an ended guest alive.
    owner: Weak<ServicesState>,
    text: String,
}

/// Fixed number of lock-free poll-trace counter slots. A guest can poll
/// `WaitForSingleObject(h, 0)` tens of thousands of times while spinning,
/// so this diagnostic must never take a lock (or grow a map) on that
/// path: a global `Mutex<BTreeMap>` here contended on the hottest guest
/// wait and grew by one entry per distinct handle. Handles sharing a
/// slot after folding share one counter, so a colliding handle may miss
/// its early lines or report the merged count; that approximation is
/// confined to this diagnostic's sampling, never to wait semantics.
const POLL_TRACE_SLOTS: usize = 4096;
static POLL_TRACE_COUNTS: [AtomicU64; POLL_TRACE_SLOTS] =
    [const { AtomicU64::new(0) }; POLL_TRACE_SLOTS];

/// Cached `XENORA_POLL_TRACE=1` gate: `0` unknown, `1` off, `2` on. The
/// settled-off path is a single relaxed atomic load (plus the caller's
/// timeout compare); concurrent cold initializers compute the same
/// environment value and store the same byte, so the race is benign.
static POLL_TRACE_ENABLED: AtomicU8 = AtomicU8::new(0);

fn poll_trace_enabled() -> bool {
    match POLL_TRACE_ENABLED.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let enabled = std::env::var_os("XENORA_POLL_TRACE").is_some_and(|value| value == "1");
            POLL_TRACE_ENABLED.store(if enabled { 2 } else { 1 }, Ordering::Relaxed);
            enabled
        }
    }
}

/// Slot for `handle` in a counter array of `slots` entries: high bits are
/// folded down so large/arbitrary handles still spread, while the small
/// sequential handles this emulator mints keep distinct low slots.
fn poll_trace_slot(handle: u64, slots: usize) -> usize {
    debug_assert!(slots > 0);
    let folded = handle ^ (handle >> 16) ^ (handle >> 32) ^ (handle >> 48);
    (folded % slots as u64) as usize
}

/// Advance `handle`'s slot counter and return its new value. One relaxed
/// `fetch_add`; no lock is taken or held, so this cannot contend with, or
/// impose a lock order on, the object-table lock taken when a poll is due.
fn poll_trace_next_count(counters: &[AtomicU64], handle: u64) -> u64 {
    counters[poll_trace_slot(handle, counters.len())]
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1)
}

/// Sampling predicate, unchanged from the locked-map version: the first
/// three polls of a counter, then every thousandth.
fn poll_trace_due(count: u64) -> bool {
    count <= 3 || count % 1000 == 0
}

/// `XENORA_POLL_TRACE=1` names the object a zero-timeout poll examines.
///
/// A guest that busy-waits with `WaitForSingleObject(h, 0)` never parks,
/// so the thread dump reports only `sleep`/`none` and the object it is
/// waiting for is invisible: no `[event-trace] park` line is ever
/// emitted. This prints the handle, the object kind and its live state,
/// so a wait that is never signalled points at the object that is not
/// being signalled. Repeat lines are bounded; the first three polls and
/// then every thousandth show whether the state is frozen or moving.
/// With the trace unset this is the timeout compare plus one relaxed
/// atomic load; when set, it is one relaxed `fetch_add` on the handle's
/// slot and only a due poll ever takes the object-table lock.
fn trace_polled_object(state: &ServicesState, handle: u64, teb: u64, timeout: u32) {
    if timeout != 0 || !poll_trace_enabled() {
        return;
    }
    let count = poll_trace_next_count(&POLL_TRACE_COUNTS, handle);
    if !poll_trace_due(count) {
        return;
    }
    let objects = state.objects.lock().expect("guest object state");
    let described = match objects.handles.get(&handle) {
        Some(GuestObject::Waitable {
            state: waitable, ..
        }) => {
            let ptr = Arc::as_ptr(waitable) as u64;
            let waitable = waitable.lock().expect("guest waitable state");
            let body = match &*waitable {
                Waitable::Event {
                    manual_reset,
                    signaled,
                    pending,
                    pulse_epoch,
                } => format!(
                    "event manual_reset={manual_reset} signaled={signaled} pending={pending} pulse_epoch={pulse_epoch}"
                ),
                Waitable::Semaphore { count, maximum, .. } => {
                    format!("semaphore count={count}/{maximum}")
                }
                Waitable::Mutex {
                    owner,
                    recursion,
                    abandoned,
                    ..
                } => format!("mutex owner={owner:?} recursion={recursion} abandoned={abandoned}"),
                Waitable::Thread { id, exit_code } => {
                    format!("thread id={id} exit_code={exit_code:?}")
                }
            };
            format!("ptr={ptr:#x} {body}")
        }
        Some(GuestObject::Thread(access)) => format!("thread-handle access={access:#x}"),
        Some(GuestObject::Process) => "process".to_string(),
        Some(_) => "non-waitable-object".to_string(),
        None => "unknown-handle".to_string(),
    };
    eprintln!("[poll-trace] handle={handle:#x} teb={teb:#x} polls={count} {described}");
}

static WAIT_TRACE_ENABLED: AtomicU8 = AtomicU8::new(0);
static WAIT_TRACE_COUNTS: [AtomicU64; 1024] = [const { AtomicU64::new(0) }; 1024];

fn wait_trace_enabled() -> bool {
    match WAIT_TRACE_ENABLED.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let enabled = std::env::var_os("XENORA_WAIT_TRACE").is_some_and(|value| value == "1");
            WAIT_TRACE_ENABLED.store(if enabled { 2 } else { 1 }, Ordering::Relaxed);
            enabled
        }
    }
}

/// `XENORA_WAIT_TRACE=1`: name each waited object plus the guest call site
/// (return address at `rsp`) and timeout, sampled per handle. Diagnoses a
/// main thread that keeps blocking on an object nothing signals.
pub(super) fn trace_shared_wait(
    state: &ServicesState,
    cpu: &CpuState,
    memory: &crate::memory::SharedMemory<'_>,
    handle: u64,
    timeout: u32,
) {
    if !wait_trace_enabled() {
        return;
    }
    let count = poll_trace_next_count(&WAIT_TRACE_COUNTS, handle);
    if !poll_trace_due(count) {
        return;
    }
    let rsp = cpu.get(Register::Rsp);
    let caller = memory.read_u64(rsp).unwrap_or(0);
    let objects = state.objects.lock().expect("guest object state");
    let described = match objects.handles.get(&handle) {
        Some(GuestObject::Waitable { state: waitable, .. }) => waitable
            .lock()
            .expect("guest waitable state")
            .describe(),
        Some(GuestObject::Thread(access)) => format!("thread-handle access={access:#x}"),
        Some(GuestObject::Process) => "process".to_owned(),
        Some(_) => "non-waitable-object".to_owned(),
        None => "unknown-handle".to_owned(),
    };
    eprintln!(
        "[wait-trace] handle={handle:#x} teb={:#x} timeout={timeout} caller={caller:#x} rsp={rsp:#x} calls={count} {described}",
        cpu.gs_base
    );
}

impl Waitable {
    /// Diagnostics: one-line identity and live state of the object a parked
    /// thread waits on. Read-only; the caller holds the waitable's lock.
    pub(super) fn describe(&self) -> String {
        match self {
            Self::Event {
                manual_reset,
                signaled,
                pending,
                pulse_epoch,
            } => format!(
                "event manual_reset={manual_reset} signaled={signaled} pending={pending} pulse_epoch={pulse_epoch}"
            ),
            Self::Semaphore { count, maximum, .. } => format!("semaphore count={count}/{maximum}"),
            Self::Mutex {
                owner,
                recursion,
                abandoned,
                ..
            } => format!(
                "mutex owner={} recursion={recursion} abandoned={abandoned}",
                owner.map_or_else(|| "none".to_owned(), |teb| format!("{teb:#x}"))
            ),
            Self::Thread { id, exit_code } => {
                format!("thread id={id} exit_code={exit_code:?}")
            }
        }
    }

    pub(super) fn is_ready(&self, teb: u64) -> bool {
        match self {
            Self::Event {
                signaled, pending, ..
            } => *signaled || *pending > 0,
            Self::Semaphore { count, .. } => *count > 0,
            Self::Mutex { owner, .. } => owner.is_none_or(|owner| owner == teb),
            Self::Thread { exit_code, .. } => exit_code.is_some(),
        }
    }

    /// Current `PulseEvent` epoch; 0 for objects that cannot be pulsed.
    pub(super) fn pulse_epoch(&self) -> u64 {
        match self {
            Self::Event { pulse_epoch, .. } => *pulse_epoch,
            _ => 0,
        }
    }

    /// Whether a pulse advanced an event past the epoch a waiter
    /// snapshotted when it parked. Only events can pulse.
    pub(super) fn pulse_advanced(&self, snapshot: Option<u64>) -> bool {
        match self {
            Self::Event { pulse_epoch, .. } => snapshot.is_some_and(|epoch| *pulse_epoch != epoch),
            _ => false,
        }
    }

    /// Readiness for a parked waiter: the ordinary signal, or a pulse
    /// that landed after the waiter parked (its snapshot).
    pub(super) fn is_ready_with_pulse(&self, teb: u64, snapshot: Option<u64>) -> bool {
        self.is_ready(teb) || self.pulse_advanced(snapshot)
    }

    /// Consume a satisfied wait whose readiness came *only* from
    /// `pulse_advanced` (the caller passes `via_pulse` only when the
    /// object is not otherwise ready). A pulse wakes every waiter parked
    /// at the time without touching the signaled state, so an event
    /// readied by a pulse keeps its (clear) signaled state and the epoch
    /// stays advanced for the other parked waiters. When the object is
    /// also signal-ready — an auto-reset latch landed after the park, on
    /// top of the pulse — the latch must be consumed here like any other
    /// take: leaving it set would deliver one `SetEvent` twice (this
    /// waiter and the next poller/waiter). Non-pulse readiness delegates
    /// to [`Self::consume`].
    pub(super) fn consume_satisfied(&mut self, teb: u64, via_pulse: bool, parked: bool) -> bool {
        if via_pulse && matches!(self, Self::Event { .. }) {
            return false;
        }
        self.consume_for(teb, parked)
    }

    /// Take the signal if it is still present; true if it was an abandoned
    /// mutex. Taking is conditional, never a blind assignment: a cleared
    /// event stays cleared (no manual-reset resurrection after a racing
    /// `ResetEvent`), an empty semaphore never goes negative, and a mutex
    /// owned by another thread is never stolen. Callers still evaluate the
    /// readiness predicate under the same lock hold (see `try_satisfy`); this
    /// is defence in depth for any caller that races a reset between its
    /// check and here.
    pub(super) fn consume(&mut self, teb: u64) -> bool {
        self.consume_for(teb, true)
    }

    /// `consume` with the waiter's kind: a parked waiter takes a signal
    /// already counted for waiters (`pending`) first, while a fresh wait
    /// takes the stored latch and clears the count (Windows keeps at most
    /// one stored signal, so a fresh taker leaves none behind).
    fn consume_for(&mut self, teb: u64, parked: bool) -> bool {
        match self {
            Self::Event {
                manual_reset,
                signaled,
                pending,
                ..
            } => {
                if !*manual_reset {
                    if parked && *pending > 0 {
                        *pending -= 1;
                    } else if *signaled {
                        *signaled = false;
                        if !parked {
                            *pending = 0;
                        }
                    } else if *pending > 0 {
                        *pending -= 1;
                    }
                }
            }
            Self::Semaphore { count, .. } => {
                if *count > 0 {
                    *count -= 1;
                }
            }
            Self::Mutex {
                owner,
                recursion,
                abandoned,
                ..
            } => {
                if owner.is_none_or(|owner| owner == teb) {
                    *owner = Some(teb);
                    // Saturating: the wait path traps at the i32::MAX
                    // recursion limit before consuming, but a direct
                    // consumer must never wrap the count to 0 (which
                    // would manufacture a free mutex still owned) or
                    // panic on overflow in a debug build.
                    *recursion = (*recursion).saturating_add(1);
                    return std::mem::take(abandoned);
                }
            }
            Self::Thread { .. } => {}
        }
        false
    }

    fn at_recursion_limit(&self) -> bool {
        matches!(self, Self::Mutex { recursion, .. } if *recursion >= i32::MAX as u32)
    }
}

/// Cached `XENORA_EVENT_TRACE=1` gate, so event paths pay one OnceLock
/// load instead of an environment lookup per call.
fn event_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1"))
}

/// `[event-trace]` site tags for [`event_trace_sampled`].
const EVENT_TRACE_INSERT: u8 = 0;
const EVENT_TRACE_PARK: u8 = 1;
const EVENT_TRACE_RELEASE_SEMAPHORE: u8 = 2;
const EVENT_TRACE_SET_OR_RESET: u8 = 3;
const EVENT_TRACE_SIGNAL_HANDLE: u8 = 4;
const EVENT_TRACE_PULSE_EVENT: u8 = 5;
const EVENT_TRACE_RESUME: u8 = 6;

/// Filtered-trace target from `XENORA_EVENT_TRACE_ID=<inner-ptr-hex>`,
/// parsed once: when set, only transitions naming that inner waitable
/// `Arc` log (all of them, bypassing the global sampling below, bounded
/// to the first 10,000), regardless of `XENORA_EVENT_TRACE`.
fn event_trace_id_filter() -> Option<u64> {
    static FILTER: OnceLock<Option<u64>> = OnceLock::new();
    *FILTER.get_or_init(|| {
        std::env::var("XENORA_EVENT_TRACE_ID")
            .ok()
            .and_then(|raw| parse_event_trace_id(&raw))
    })
}

/// Parse a `<inner-ptr-hex>` filter value, with or without `0x`.
fn parse_event_trace_id(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let hex = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    if hex.is_empty() {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// Whether any of `pointers` is the filtered waitable.
fn event_trace_id_matches(filter: Option<u64>, pointers: &[u64]) -> bool {
    filter.is_some_and(|target| pointers.contains(&target))
}

/// Filtered-mode budget predicate: the first 10,000 matching transitions.
fn event_trace_filtered_due(count: u64) -> bool {
    count <= 10_000
}

fn event_trace_filtered_budget() -> bool {
    static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    event_trace_filtered_due(count)
}

/// Handle-targeted trace filter from `XENORA_EVENT_TRACE_HANDLE=<hex>`:
/// guest handle ids are allocation-order deterministic in the title's
/// boot sequence (the graph latch event is `0xa78` in wr47/wr48), while
/// inner Arc pointers vary per run, so handle matching survives runs
/// where the pointer filter cannot be preset.
fn event_trace_handle_filter() -> &'static [u64] {
    static FILTER: OnceLock<Vec<u64>> = OnceLock::new();
    FILTER
        .get_or_init(|| {
            std::env::var("XENORA_EVENT_TRACE_HANDLE")
                .map(|raw| {
                    raw.split(|c: char| c == ',' || c.is_whitespace())
                        .filter_map(|part| parse_event_trace_id(part.trim()))
                        .collect()
                })
                .unwrap_or_default()
        })
        .as_slice()
}

/// Log one transition of the handle-filtered waitable (own 100k budget:
/// scheduler re-entries of a parked wait are numerous and must not starve
/// the rare create/set transitions behind the shared filtered budget).
/// No-op unless the filter names `handle`.
fn trace_handle_transition(tag: &str, handle: u64, teb: u64, detail: &str) {
    static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if event_trace_handle_filter().contains(&handle) {
        let count = LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if count <= 100_000 {
            eprintln!("[event-trace-handle] {tag} handle={handle:#x} teb={teb:#x} {detail}");
        }
    }
}

/// Unified `[event-trace]` gate for one transition. In filtered mode
/// (`XENORA_EVENT_TRACE_ID` set) only transitions naming the target
/// waitable log, all of them up to the budget; `pointers` is built only
/// then, so the ordinary path allocates nothing. Otherwise the global
/// `XENORA_EVENT_TRACE=1` sampling decides.
fn event_trace_wanted(kind: u8, key: u64, pointers: impl FnOnce() -> Vec<u64>) -> bool {
    match event_trace_id_filter() {
        Some(target) => {
            event_trace_id_matches(Some(target), &pointers()) && event_trace_filtered_budget()
        }
        None => event_trace_sampled(kind, key),
    }
}

/// Bound on distinct `(kind, key)` sampled-trace counters (RAM2 leak
/// hunt). Only PARK/RESUME are keyed by a per-thread TEB, so thread churn
/// otherwise grows this map for the process lifetime; those entries are
/// pruned on thread end (see `event_trace_prune_thread`) and this cap is
/// the backstop: at saturation the map is cleared before inserting a new
/// key, restarting counts at 1. That only restarts the diagnostic
/// first-200 window — the bool gates an `eprintln!` only.
const EVENT_TRACE_MAX_KEYS: usize = 4096;

/// Process-lifetime sampled-trace counters, lifted to module scope so
/// thread-end pruning (`abandon_mutexes`) can share the same map.
fn event_trace_counts() -> &'static Mutex<BTreeMap<(u8, u64), u64>> {
    static COUNTS: OnceLock<Mutex<BTreeMap<(u8, u64), u64>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Advance the counter for `(kind, key)` and return its new value,
/// clearing `counts` first when a new key would exceed `max_keys`.
fn event_trace_count_next(
    counts: &mut BTreeMap<(u8, u64), u64>,
    kind: u8,
    key: u64,
    max_keys: usize,
) -> u64 {
    let entry = (kind, key);
    if !counts.contains_key(&entry) && counts.len() >= max_keys {
        counts.clear();
    }
    let count = counts.entry(entry).or_default();
    *count = count.saturating_add(1);
    *count
}

/// Drop the TEB-keyed PARK/RESUME counters of an ended thread. Other
/// kinds are keyed by waitable variant/0/signal state, not by thread, and
/// are left alone. A reused TEB therefore restarts its first-200 window,
/// exactly as on saturation.
fn event_trace_prune_thread(counts: &mut BTreeMap<(u8, u64), u64>, teb: u64) {
    counts.remove(&(EVENT_TRACE_PARK, teb));
    counts.remove(&(EVENT_TRACE_RESUME, teb));
}

/// Prune an ended thread's TEB-keyed counters from the shared map. Cheap
/// when tracing is off: counters are only ever populated behind
/// `event_trace_enabled()`, so the gate read alone proves the map empty
/// of sampled entries (filtered mode uses a separate atomic budget).
fn prune_event_trace_thread(teb: u64) {
    if !event_trace_enabled() {
        return;
    }
    let mut counts = event_trace_counts().lock().expect("event trace counters");
    event_trace_prune_thread(&mut counts, teb);
}

/// Sampled `[event-trace]` decision: first 200 events per `(kind, key)`
/// pair, then every 10,000th. Counters are only touched when tracing is
/// on, keeping the tracing-off path allocation-free apart from the gate.
fn event_trace_sampled(kind: u8, key: u64) -> bool {
    if !event_trace_enabled() {
        return false;
    }
    let mut counts = event_trace_counts().lock().expect("event trace counters");
    let count = event_trace_count_next(&mut counts, kind, key, EVENT_TRACE_MAX_KEYS);
    count <= 200 || count % 10_000 == 0
}

fn insert_waitable(
    state: &ServicesState,
    teb: u64,
    object: Waitable,
    access: u32,
) -> Result<u64, ExitReason> {
    let mut objects = state.objects.lock().expect("guest object state");
    insert_waitable_handle(
        &mut objects,
        state,
        teb,
        Arc::new(Mutex::new(object)),
        access,
    )
}

fn insert_waitable_handle(
    objects: &mut ObjectState,
    state: &ServicesState,
    teb: u64,
    object: Arc<Mutex<Waitable>>,
    access: u32,
) -> Result<u64, ExitReason> {
    let Some(handle) = objects.next_handle() else {
        // The documented refusal is NULL + ERROR_NOT_ENOUGH_MEMORY; name
        // Xenora's handle-table bound in the log so a guest that ignores
        // the NULL and faults later can still be attributed to this
        // refusal instead of looking like a guest-code null deref.
        static EXHAUSTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = EXHAUSTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n <= 64 || n % 1024 == 0 {
            eprintln!(
                "[handle-exhausted] insert_waitable teb={teb:#x} occurrence={n} (returning NULL+ERROR_NOT_ENOUGH_MEMORY)"
            );
        }
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    objects.insert_handle(
        handle,
        GuestObject::Waitable {
            state: Arc::clone(&object),
            access,
        },
    );
    if handle_trace_wanted(handle) {
        let object_ptr = Arc::as_ptr(&object) as u64;
        let kind = match &*object.lock().expect("guest waitable state") {
            Waitable::Event { .. } => "Event",
            Waitable::Semaphore { .. } => "Semaphore",
            Waitable::Mutex { .. } => "Mutex",
            Waitable::Thread { .. } => "Thread",
        };
        trace_handle_range(
            "insert",
            handle,
            teb,
            &format!("ptr={object_ptr:#x} kind={kind}"),
        );
    }
    if event_trace_enabled() || event_trace_id_filter().is_some() {
        // Sampled insert trace: first 200 inserts per waitable kind, then
        // every 10,000th; the kind string is only formatted when sampled.
        let variant = match &*object.lock().expect("guest waitable state") {
            Waitable::Event { .. } => 0,
            Waitable::Semaphore { .. } => 1,
            Waitable::Mutex { .. } => 2,
            Waitable::Thread { .. } => 3,
        };
        let object_ptr = Arc::as_ptr(&object) as u64;
        if event_trace_wanted(EVENT_TRACE_INSERT, variant, move || vec![object_ptr]) {
            let kind = match &*object.lock().expect("guest waitable state") {
                Waitable::Event {
                    manual_reset,
                    signaled,
                    ..
                } => format!("Event(manual={manual_reset},signaled={signaled})"),
                Waitable::Semaphore { count, maximum, .. } => {
                    format!("Semaphore(count={count},max={maximum})")
                }
                Waitable::Mutex { .. } => "Mutex".to_string(),
                Waitable::Thread { id, .. } => format!("Thread(id={id})"),
            };
            eprintln!(
                "[event-trace] insert_waitable handle={handle:#x} ptr={object:p} kind={kind} teb={teb:#x} gen={}",
                state.hooks.wake_generation()
            );
        }
    }
    Ok(handle)
}

fn read_semaphore_name(memory: &GuestMemory, address: u64, wide: bool) -> Result<String, u32> {
    read_waitable_name(memory, address, wide, true)
}

pub(super) fn read_waitable_name(
    memory: &GuestMemory,
    address: u64,
    wide: bool,
    allow_local: bool,
) -> Result<String, u32> {
    // A narrow guest string uses the console's UTF-8 code page. Three bytes
    // per UTF-16 unit cover every valid UTF-8 name within the wide limit.
    let (limit, unit_size) = if wide {
        (MAX_SEMAPHORE_NAME_UNITS, 2)
    } else {
        (MAX_SEMAPHORE_NAME_UNITS * 3, 1)
    };
    let mut units = Vec::new();
    for index in 0..=limit {
        let at = address
            .checked_add(index as u64 * unit_size)
            .ok_or(ERROR_NOACCESS)?;
        let unit = if wide {
            memory.read_u16(at)
        } else {
            memory.read_u8(at).map(u16::from)
        }
        .map_err(|_| ERROR_NOACCESS)?;
        if unit != 0 {
            units.push(unit);
            continue;
        }
        let name = if wide {
            String::from_utf16(&units).map_err(|_| ERROR_INVALID_NAME)?
        } else {
            let bytes = units.into_iter().map(|unit| unit as u8).collect();
            String::from_utf8(bytes).map_err(|_| ERROR_INVALID_NAME)?
        };
        if name.is_empty() || name.encode_utf16().count() > MAX_SEMAPHORE_NAME_UNITS {
            return Err(ERROR_INVALID_NAME);
        }
        // The modeled namespace is private to the current guest. Its
        // explicit Local prefix and unqualified spelling are equivalent.
        let name = if allow_local {
            name.strip_prefix("Local\\").unwrap_or(&name)
        } else {
            &name
        };
        if name.is_empty() {
            return Err(ERROR_INVALID_NAME);
        }
        if name.contains('\\') {
            return Err(ERROR_NOT_SUPPORTED);
        }
        return Ok(name.to_owned());
    }
    Err(ERROR_INVALID_NAME)
}

fn find_semaphore(
    objects: &ObjectState,
    owner: &ServicesState,
    name: &str,
) -> Option<Arc<Mutex<Waitable>>> {
    // Search only the bounded handle table. A blocked wait can retain the
    // object after its last handle closes, but cannot keep its name available.
    objects.handles.values().find_map(|object| {
        let GuestObject::Waitable { state, .. } = object else {
            return None;
        };
        let waitable = state.lock().expect("guest waitable state");
        match &*waitable {
            Waitable::Semaphore {
                name: Some(existing),
                ..
            } if std::ptr::eq(existing.owner.as_ptr(), owner) && existing.text == name => {
                Some(Arc::clone(state))
            }
            _ => None,
        }
    })
}

fn find_named_mutex(
    objects: &ObjectState,
    owner: &ServicesState,
    name: &str,
) -> Option<Arc<Mutex<Waitable>>> {
    objects.handles.values().find_map(|object| {
        let GuestObject::Waitable { state, .. } = object else {
            return None;
        };
        let waitable = state.lock().expect("guest waitable state");
        match &*waitable {
            Waitable::Mutex {
                name: Some(existing),
                ..
            } if std::ptr::eq(existing.owner.as_ptr(), owner) && existing.text == name => {
                Some(Arc::clone(state))
            }
            _ => None,
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn insert_mutex(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    initial_owner: bool,
    access: u32,
    address: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let name = if address == 0 {
        None
    } else {
        match read_waitable_name(memory, address, wide, true) {
            Ok(name) => Some(name),
            Err(error) => return state.fail(teb, error, 0),
        }
    };
    let mut objects = state.objects.lock().expect("guest object state");
    if let Some(text) = &name {
        if find_semaphore(&objects, state, text).is_some()
            || find_named_event200(&objects, state, text).is_some()
            || super::file_mapping::named_mapping203(&objects, state, text).is_some()
        {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        }
        if let Some(object) = find_named_mutex(&objects, state, text) {
            let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
            if handle != 0 {
                state.set_last_error(teb, ERROR_ALREADY_EXISTS);
            }
            return Ok(handle);
        }
    }
    let named = name.is_some();
    let object = Arc::new(Mutex::new(Waitable::Mutex {
        owner: initial_owner.then_some(teb),
        recursion: u32::from(initial_owner),
        abandoned: false,
        name: name.map(|text| SemaphoreName {
            owner: Arc::downgrade(state),
            text,
        }),
    }));
    let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
    if named && handle != 0 {
        state.set_last_error(teb, 0);
    }
    Ok(handle)
}

/// `WaitForSingleObject`/`WaitForSingleObjectEx`: park the caller until the
/// object signals or the timeout elapses. This direct handler refuses a
/// nonzero `alertable` with `ERROR_NOT_SUPPORTED`: a plain host call cannot
/// run guest APC code. Engine dispatch goes through `start_wait_single`,
/// which delivers queued APCs and returns `WAIT_IO_COMPLETION` only after one
/// ran. A blocked import restarts here through the resume machinery.
pub(super) fn wait_for_single(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    timeout: u32,
    alertable: u32,
    extended: bool,
) -> Result<u32, ExitReason> {
    if let Some(result) = resume_wait(state, teb) {
        trace_handle_transition("wait_single_resumed", handle, teb, "result_ready");
        return result.map(|value| value as u32);
    }
    if alertable != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED as u32);
    }
    let _ = extended;
    // The trace details are formatted only when a trace filter names
    // this handle: formatting first (the previous shape) allocated a
    // String on every poll, including the settled-off busy-poll path.
    if event_trace_handle_filter().contains(&handle) {
        trace_handle_transition(
            "wait_single_entry",
            handle,
            teb,
            &format!("timeout={timeout}"),
        );
    }
    trace_polled_object(state, handle, teb, timeout);
    if handle_trace_wanted(handle) {
        trace_wait_target(state, handle, teb, timeout);
    }
    run_pending_children_for_wait(state, &[handle], memory);
    if timeout != 0 {
        if let Err(error) = state
            .graphics
            .lock()
            .expect("guest graphics state")
            .wait_for_native_fence_event(
                handle,
                std::time::Duration::from_millis(u64::from(timeout.min(1_000))),
            )
        {
            if std::env::var_os("XENORA_MODULE_TRACE").is_some() {
                eprintln!("[graphics-fence-wait] {error:?}");
            }
            return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED as u32);
        }
    }
    wait_for_objects(state, teb, &[handle], false, timeout).map(|value| value as u32)
}

/// Shared fast path for `WaitForSingleObject`: avoids `ExclusiveWindow::enter()`
/// when running under direct 1:1 host threads (where child threads already run
/// on their own OS threads and do not need `run_pending_children_for_wait`).
/// Outside direct mode it returns `PermissionViolation { required: "dense-shared" }`
/// so `dispatch_with_access` retries on the exclusive path.
pub(super) fn wait_for_single_shared(
    state: &Arc<ServicesState>,
    teb: u64,
    handle: u64,
    timeout: u32,
) -> Result<u64, ExitReason> {
    if !state.direct_bodies() {
        return Err(ExitReason::MemoryFault(
            crate::memory::MemoryError::PermissionViolation {
                address: handle,
                required: "dense-shared",
            },
        ));
    }
    if let Some(result) = resume_wait(state, teb) {
        return result;
    }
    trace_polled_object(state, handle, teb, timeout);
    if handle_trace_wanted(handle) {
        trace_wait_target(state, handle, teb, timeout);
    }
    if timeout != 0 {
        if let Err(_error) = state
            .graphics
            .lock()
            .expect("guest graphics state")
            .wait_for_native_fence_event(
                handle,
                std::time::Duration::from_millis(u64::from(timeout.min(1_000))),
            )
        {
            return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED);
        }
    }
    wait_for_objects(state, teb, &[handle], false, timeout)
}

/// `SignalObjectAndWait`: signal one object and park on another atomically.
/// A blocked import restarts here with only the wait pending, exactly as the
/// handwritten service resumed it. This direct handler refuses a nonzero
/// `alertable` with `ERROR_NOT_SUPPORTED` before the signal: it cannot run
/// guest APC code, and refusing after signaling would leave the first object
/// signaled by a call that failed. Engine dispatch uses
/// `start_signal_and_wait`.
pub(super) fn signal_object_and_wait(
    state: &Arc<ServicesState>,
    teb: u64,
    signal: u64,
    wait: u64,
    timeout: u32,
    alertable: u32,
) -> Result<u32, ExitReason> {
    if let Some(result) = resume_wait(state, teb) {
        return result.map(|value| value as u32);
    }
    if alertable != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED as u32);
    }
    signal_and_wait(state, teb, signal, wait, timeout).map(|value| value as u32)
}

/// `WaitForMultipleObjects`/`WaitForMultipleObjectsEx`: park on up to 64
/// objects, any or all. A nonzero `alertable` is refused with
/// `ERROR_NOT_SUPPORTED` after argument validation (see `wait_for_single`).
// Keep the ABI arguments and entry-point selector explicit in the service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn wait_for_multiple(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    count: u32,
    address: u64,
    all: u32,
    timeout: u32,
    alertable: u32,
    extended: bool,
) -> Result<u32, ExitReason> {
    if let Some(result) = resume_wait(state, teb) {
        return result.map(|value| value as u32);
    }
    let _ = extended;
    if !(1..=64).contains(&count) || address == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, WAIT_FAILED as u32);
    }
    if alertable != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED as u32);
    }
    let mut handles = [0; 64];
    let handles = &mut handles[..count as usize];
    for (index, handle) in handles.iter_mut().enumerate() {
        let slot = address
            .checked_add(index as u64 * 8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        *handle = memory.read_u64(slot).map_err(ExitReason::MemoryFault)?;
    }
    run_pending_children_for_wait(state, handles, memory);
    wait_for_objects(state, teb, handles, all != 0, timeout).map(|value| value as u32)
}

/// Dispatched `WaitForSingleObjectEx` start: an alertable wait first runs any
/// queued user APC (returning WAIT_IO_COMPLETION after it), otherwise it is
/// the ordinary single-object wait. The direct handler above still refuses
/// `alertable` because a plain host call cannot run guest APC code.
pub(super) fn start_wait_single(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    timeout: u32,
    alertable: u32,
    extended: bool,
) -> Result<CallbackStart, ExitReason> {
    if alertable != 0
        && let Some(start) = super::threads::begin_apc(state, teb)
    {
        return Ok(start);
    }
    wait_for_single(state, memory, teb, handle, timeout, 0, extended)
        .map(|value| CallbackStart::Return(u64::from(value)))
}

/// Dispatched `WaitForMultipleObjectsEx` start; see [`start_wait_single`].
pub(super) fn start_wait_multiple(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    count: u32,
    address: u64,
    all: u32,
    timeout: u32,
    alertable: u32,
    extended: bool,
) -> Result<CallbackStart, ExitReason> {
    if alertable != 0
        && let Some(start) = super::threads::begin_apc(state, teb)
    {
        return Ok(start);
    }
    wait_for_multiple(
        state, memory, teb, count, address, all, timeout, 0, extended,
    )
    .map(|value| CallbackStart::Return(u64::from(value)))
}

/// Signal `handle` without waiting, for the APC path of
/// `SignalObjectAndWait`: Windows signals the first object before it runs a
/// queued APC, and the APC path must not consume a signal from the second.
fn signal_object_handle(state: &ServicesState, teb: u64, handle: u64) -> Result<(), u32> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: signal,
        access,
    }) = objects.handles.get(&handle)
    else {
        return Err(ERROR_INVALID_HANDLE);
    };
    let signal = Arc::clone(signal);
    let access = *access;
    let wake = {
        let mut object = signal.lock().expect("guest waitable state");
        let wake = signal_waitable(&mut object, access, teb)?;
        if wake {
            // Release the object's own blocked waits under its lock: they
            // proceed on the object condition, not on a scheduler turn.
            notify_object_wake(&signal);
        }
        wake
    };
    if wake {
        wake_object_waiters(state);
    }
    Ok(())
}

/// Wait on one already-validated handle without signaling anything.
fn wait_on_object_handle(
    state: &Arc<ServicesState>,
    teb: u64,
    handle: u64,
    timeout: u32,
) -> Result<u64, ExitReason> {
    let object = {
        let objects = state.objects.lock().expect("guest object state");
        match waitable_for_handle(objects.handles.get(&handle), handle) {
            Ok(object) => Arc::clone(object),
            Err(error) => return state.fail(teb, error, WAIT_FAILED),
        }
    };
    wait_for_resolved_objects(state, teb, &[&object], &[handle], false, timeout)
}

/// Dispatched `SignalObjectAndWait` start. When an APC is already queued the
/// first object is still signaled, then the APC runs and the call returns
/// WAIT_IO_COMPLETION without touching the second object.
pub(super) fn start_signal_and_wait(
    state: &Arc<ServicesState>,
    teb: u64,
    signal: u64,
    wait: u64,
    timeout: u32,
    alertable: u32,
) -> Result<CallbackStart, ExitReason> {
    if alertable != 0 {
        let was_parked = state
            .threads
            .lock()
            .expect("guest thread table")
            .waits
            .contains_key(&teb);
        // A fresh call signals first, even when APC delivery wins over the
        // wait below. A parked call already signaled on its first entry.
        if !was_parked && let Err(error) = signal_object_handle(state, teb, signal) {
            return state
                .fail(teb, error, WAIT_FAILED)
                .map(CallbackStart::Return);
        }
        if let Some(start) = super::threads::begin_apc(state, teb) {
            return Ok(start);
        }
        if was_parked {
            return signal_object_and_wait(state, teb, signal, wait, timeout, 0)
                .map(|value| CallbackStart::Return(u64::from(value)));
        }
        return wait_on_object_handle(state, teb, wait, timeout)
            .map(|value| CallbackStart::Return(u64::from(value)));
    }
    signal_object_and_wait(state, teb, signal, wait, timeout, 0)
        .map(|value| CallbackStart::Return(u64::from(value)))
}

pub(super) fn waitable_for_handle(
    object: Option<&GuestObject>,
    handle: u64,
) -> Result<&Arc<Mutex<Waitable>>, u32> {
    match object {
        Some(GuestObject::Waitable { state, access }) => {
            if access & SYNCHRONIZE == 0 {
                return Err(ERROR_ACCESS_DENIED);
            }
            Ok(state)
        }
        Some(GuestObject::ChildProcess(process)) => Ok(&process.signal),
        Some(_) => Err(ERROR_NOT_SUPPORTED),
        None if matches!(handle, super::CURRENT_THREAD | super::CURRENT_PROCESS) => {
            Err(ERROR_NOT_SUPPORTED)
        }
        None => Err(ERROR_INVALID_HANDLE),
    }
}

/// Wake parked waiters promptly: `signal()` sets the cooperative switch
/// flag (which another call may consume via `take_switch`), so every
/// object-wake site also bumps the wake generation the scheduler samples
/// to retry blocked threads -- the same pairing the WakeByAddress sites
/// use. The object's own condition is the primary wake for a waiter parked
/// by `park_on_object_wait` (the call sites notify it under the object
/// lock); the generation bump covers the other wait shapes parked on
/// `host_threads::WaitPark` and any retry the scheduler still owes them.
fn wake_object_waiters(state: &ServicesState) {
    state.hooks.signal();
    state.hooks.bump_wake_generation();
}

/// Publish the wake for a thread object whose exit code was just set
/// outside the ordinary signal path (thread exit and process shutdown):
/// the object's own condition first, then the scheduler's generation, the
/// same pairing a signal makes. Without it a thread parked in
/// `WaitForSingleObject(thread handle)` only wakes on the bounded backstop
/// instead of exactly when the thread ends.
pub(super) fn notify_thread_object_exit(state: &ServicesState, object: &Arc<Mutex<Waitable>>) {
    notify_object_wake(object);
    wake_object_waiters(state);
}

/// One blocked wait's notification channel, registered on every object the
/// wait names. A signal path bumps the generation and notifies while it
/// still holds the object's lock, so the blocked thread sleeps directly on
/// the object's condition instead of the process-wide scheduler park that a
/// turn loop has to drain.
struct ObjectWake {
    /// Bumped by every signal of any registered object. A waiter samples it
    /// before re-checking readiness and only sleeps when it is unchanged, so
    /// a signal that lands between the check and the sleep is never lost.
    generation: Mutex<u64>,
    changed: Condvar,
}

impl ObjectWake {
    fn new() -> Self {
        Self {
            generation: Mutex::new(0),
            changed: Condvar::new(),
        }
    }

    fn generation(&self) -> u64 {
        *self.generation.lock().expect("object wake")
    }

    /// Record a signal and release every waiter sharing this channel.
    fn notify(&self) {
        let mut generation = self.generation.lock().expect("object wake");
        *generation = generation.wrapping_add(1);
        self.changed.notify_all();
    }
}

/// Waiter channels registered per waitable, keyed by the waitable's stable
/// `Arc` address. Entries are weak: a wait that ends leaves nothing behind,
/// and the next registration or signal prunes the dead entries.
fn object_wakes() -> &'static Mutex<BTreeMap<usize, Vec<Weak<ObjectWake>>>> {
    static WAKES: OnceLock<Mutex<BTreeMap<usize, Vec<Weak<ObjectWake>>>>> = OnceLock::new();
    WAKES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Register `wake` as a waiter on `object`, so a later signal of the object
/// reaches it. Registration is not a wake decision: a signal that lands
/// before it is caught by the waiter's readiness re-check.
fn register_object_wake(object: &Arc<Mutex<Waitable>>, wake: &Arc<ObjectWake>) {
    let key = Arc::as_ptr(object) as usize;
    let mut map = object_wakes().lock().expect("object wake registry");
    let entries = map.entry(key).or_default();
    entries.retain(|entry| entry.strong_count() > 0);
    entries.push(Arc::downgrade(wake));
}

/// Removes one waiter's registration from every object it registered on.
/// Kept as a guard so an early return from the blocking loop leaves nothing
/// behind: without it the registry would retain a dead weak entry for every
/// object that is never signalled again.
struct ObjectWakeRegistration<'a> {
    // The park caller already pins every object through deregistration.
    objects: &'a [Arc<Mutex<Waitable>>],
    wake: &'a Arc<ObjectWake>,
}

impl Drop for ObjectWakeRegistration<'_> {
    fn drop(&mut self) {
        let wake = Arc::as_ptr(self.wake);
        let mut map = object_wakes().lock().expect("object wake registry");
        for object in self.objects {
            let key = Arc::as_ptr(object) as usize;
            let Some(entries) = map.get_mut(&key) else {
                continue;
            };
            entries.retain(|entry| !std::ptr::eq(entry.as_ptr(), wake));
            if entries.is_empty() {
                map.remove(&key);
            }
        }
    }
}

/// Wake every wait registered on `object`. The signal paths call this while
/// they still hold the object lock, so the notification is ordered after the
/// state change it reports; the waiter's generation check closes the window
/// between its readiness re-check and its sleep either way.
fn notify_object_wake(object: &Arc<Mutex<Waitable>>) {
    let key = Arc::as_ptr(object) as usize;
    let wakes: Vec<Arc<ObjectWake>> = {
        let mut map = object_wakes().lock().expect("object wake registry");
        let Some(entries) = map.get_mut(&key) else {
            return;
        };
        entries.retain(|entry| entry.strong_count() > 0);
        let wakes: Vec<Arc<ObjectWake>> = entries.iter().filter_map(Weak::upgrade).collect();
        if entries.is_empty() {
            map.remove(&key);
        }
        wakes
    };
    for wake in wakes {
        wake.notify();
    }
}

/// Block thread `id` directly on the conditions of every object its parked
/// wait names, instead of the process-wide scheduler park that a turn loop
/// must drain. Returns `false` when `id` is not parked on objects, so the
/// caller keeps its own park. Returns `true` when the wait is ready, the
/// backstop expires, or the pool shuts down: the caller re-probes and runs
/// its owner rescue either way.
///
/// The 1 s backstop is only a safety net for a signal path that does not
/// notify the object; the normal wake is the object's own condition.
pub(crate) fn park_on_object_wait(
    state: &ServicesState,
    id: u32,
    shutdown: &std::sync::atomic::AtomicBool,
    backstop: Duration,
) -> bool {
    let objects = {
        let table = state.threads.lock().expect("guest thread table");
        let Some(thread) = table.threads.get(&id) else {
            return false;
        };
        match table.waits.get(&thread.teb) {
            Some(Pending::Objects(wait)) => wait.objects.clone(),
            _ => return false,
        }
    };
    park_on_condition(
        &objects,
        || {
            // The probe takes the thread table and try-locks the objects; it
            // runs without the wake lock, because a signaler may hold one of
            // those while it waits for it.
            let now = state.clock.performance_count();
            let table = state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get(&id) else {
                return true;
            };
            // A wait resumed or replaced while this worker parked is done
            // here: report ready so the caller re-evaluates instead of
            // sleeping to the backstop on an object wait that no longer
            // exists.
            if !matches!(thread.run, super::threads::RunState::Blocked(_))
                || !matches!(table.waits.get(&thread.teb), Some(Pending::Objects(_)))
            {
                return true;
            }
            matches!(table.wait_probe_snapshot(id, now), WaitProbe::Ready)
        },
        shutdown,
        backstop,
    )
}

/// The blocking loop shared by object waits: register one wake on every
/// object, re-check readiness, and sleep on the objects' condition until a
/// signal or the backstop. Returns `true` on readiness, backstop or
/// shutdown; the caller re-probes either way. Pure of the scheduler: no
/// turn loop and no dispatch run here.
fn park_on_condition(
    objects: &[Arc<Mutex<Waitable>>],
    ready: impl Fn() -> bool,
    shutdown: &std::sync::atomic::AtomicBool,
    backstop: Duration,
) -> bool {
    let wake = Arc::new(ObjectWake::new());
    for object in objects {
        register_object_wake(object, &wake);
    }
    let _registration = ObjectWakeRegistration {
        objects,
        wake: &wake,
    };
    let deadline = Instant::now() + backstop;
    let mut observed = wake.generation();
    loop {
        if shutdown.load(std::sync::atomic::Ordering::Acquire) {
            return true;
        }
        if ready() {
            return true;
        }
        let generation = wake.generation.lock().expect("object wake");
        if *generation != observed {
            // A signal landed after the sample above: re-probe instead of
            // sleeping on it.
            observed = *generation;
            continue;
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return true;
        };
        let (generation, _) = wake
            .changed
            .wait_timeout(generation, left)
            .expect("object wake");
        observed = *generation;
    }
}

fn signal_and_wait(
    state: &ServicesState,
    teb: u64,
    signal_handle: u64,
    wait_handle: u64,
    timeout: u32,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: signal,
        access,
    }) = objects.handles.get(&signal_handle)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, WAIT_FAILED);
    };
    let (signal, access, wait) = {
        let wait = match waitable_for_handle(objects.handles.get(&wait_handle), wait_handle) {
            Ok(wait) => wait,
            Err(error) => return state.fail(teb, error, WAIT_FAILED),
        };
        (Arc::clone(signal), *access, Arc::clone(wait))
    };
    // Signal under the object-table lock, like `SetEvent` and the other
    // release paths: a waiter parking on the signaled object through
    // `wait_for_objects` holds that lock across its check-and-park, so
    // this signal either lands before its check (seen) or after its park
    // (latched for its resume), never in the window between. Dropping the
    // table lock first (the previous shape) reopened that window here.
    let wake = {
        let mut object = signal.lock().expect("guest waitable state");
        match signal_waitable(&mut object, access, teb) {
            Ok(wake) => {
                if wake {
                    notify_object_wake(&signal);
                }
                wake
            }
            Err(error) => return state.fail(teb, error, WAIT_FAILED),
        }
    };
    if wake {
        wake_object_waiters(state);
    }
    drop(objects);
    // The scheduler only switches after the service returns. Drop the signal
    // lock before waiting, including when the two handles name one object.
    wait_for_resolved_objects(state, teb, &[&wait], &[wait_handle], false, timeout)
}

fn signal_waitable(object: &mut Waitable, access: u32, teb: u64) -> Result<bool, u32> {
    match object {
        Waitable::Event {
            manual_reset,
            signaled,
            pending,
            ..
        } => {
            if access & EVENT_MODIFY_STATE == 0 {
                return Err(ERROR_ACCESS_DENIED);
            }
            if *manual_reset {
                *signaled = true;
            } else if *signaled {
                // A stored signal already covers one waiter; each further set
                // must release another one instead of collapsing into the
                // boolean. A fresh wait that takes the stored signal clears
                // the count again, so at most one signal survives when no
                // waiter consumes it.
                *pending += 1;
            } else {
                *signaled = true;
            }
            Ok(true)
        }
        Waitable::Semaphore { count, maximum, .. } => {
            if access & SEMAPHORE_MODIFY_STATE == 0 {
                return Err(ERROR_ACCESS_DENIED);
            }
            if *count == *maximum {
                return Err(ERROR_TOO_MANY_POSTS);
            }
            *count += 1;
            Ok(true)
        }
        Waitable::Mutex {
            owner, recursion, ..
        } => {
            if *owner != Some(teb) {
                return Err(ERROR_NOT_OWNER);
            }
            *recursion = (*recursion).saturating_sub(1);
            if *recursion == 0 {
                *owner = None;
                return Ok(true);
            }
            Ok(false)
        }
        Waitable::Thread { .. } => Err(ERROR_INVALID_HANDLE),
    }
}

/// Run any deferred `CreateProcess` children the wait names before the wait
/// resolves: the machine has no concurrent processes, so the child executes
/// exactly here, where the synchronous world can no longer proceed without
/// it. A parent waiting on several children runs them in handle order, as
/// close to simultaneous as the one-processor machine comes.
pub(super) fn run_pending_children_for_wait(
    state: &Arc<ServicesState>,
    handles: &[u64],
    memory: &mut crate::memory::GuestMemory,
) {
    // When no child is pending there is nothing for the object-table
    // walk below to find, so a busy-polling wait does not take the
    // object-table lock merely to confirm that. A contended lock falls
    // through to the exact walk below rather than racing the spawner.
    match state.pending_children.try_lock() {
        Ok(children) if children.is_empty() => return,
        Ok(_) | Err(_) => {}
    }
    for handle in handles {
        let process_id = {
            let objects = state.objects.lock().expect("guest object state");
            match objects.handles.get(handle) {
                Some(GuestObject::ChildProcess(process)) => Some(process.id),
                _ => None,
            }
        };
        if let Some(process_id) = process_id {
            super::crt::run_pending_child(state, process_id, memory);
        }
    }
}

pub(super) fn wait_for_objects(
    state: &ServicesState,
    teb: u64,
    handles: &[u64],
    all: bool,
    timeout: u32,
) -> Result<u64, ExitReason> {
    poll_graphics_fence_events(state);
    // Resolve the handles to objects under the object table, but do not
    // keep that table locked through the wait: the parking path takes the
    // thread table and every waited object's lock, and holding the global
    // object table across them serializes every other wait in the process
    // (the futex-manager semaphores have ~17 waiters each) behind one
    // park. The resolved `Arc`s keep the objects alive if a handle is
    // closed meanwhile, exactly as a Windows wait holds its objects, and
    // the check-and-park window is still closed by the post-insert
    // re-evaluation in `wait_for_resolved_objects`.
    let mut waitables: Vec<Arc<Mutex<Waitable>>> = Vec::with_capacity(handles.len());
    {
        let objects = state.objects.lock().expect("guest object state");
        for (index, handle) in handles.iter().enumerate() {
            // A repeated handle is invalid only for a wait-all, which could
            // otherwise consume the same object twice. A wait-any names the
            // object at its lowest index (the dedup in `try_satisfy_pulsed`)
            // and takes that one signal once, so duplicates are allowed there.
            if all && handles[..index].contains(handle) {
                return state.fail(teb, ERROR_INVALID_PARAMETER, WAIT_FAILED);
            }
            let event = match waitable_for_handle(objects.handles.get(handle), *handle) {
                Ok(event) => event,
                Err(error) => return state.fail(teb, error, WAIT_FAILED),
            };
            if all
                && waitables
                    .iter()
                    .any(|existing| Arc::ptr_eq(existing, event))
            {
                return state.fail(teb, ERROR_INVALID_PARAMETER, WAIT_FAILED);
            }
            waitables.push(Arc::clone(event));
        }
    }
    let waitables: Vec<&Arc<Mutex<Waitable>>> = waitables.iter().collect();
    wait_for_resolved_objects(state, teb, &waitables, handles, all, timeout)
}

/// Per-object anti-barging reservations for a fresh wait, aligned with
/// `waitables`: entry `i` is true when a *different* thread is already
/// parked on object `i`.
///
/// A runnable thread that polls (timeout 0) or freshly waits on a
/// consumable lock object — an auto-reset event's latch, a semaphore's
/// posted count, or a mutex the holder has just freed — between the
/// holder's release and the parked waiter's dispatch otherwise consumes
/// that one unit itself: the parked waiter then resumes, finds nothing,
/// and re-parks INFINITE with no signal left — deterministically, every
/// release, while the barging thread keeps running. Speeding up the
/// wake dispatch cannot fix that shape (the unit is already gone), so a
/// fresh wait must leave a unit reserved for an already-parked waiter
/// untouched: a zero-timeout poll reports `WAIT_TIMEOUT`, a blocking
/// fresh wait parks behind the existing waiter, and the parked waiter
/// takes the unit on its retry. `PulseEvent` readiness is not reserved
/// (a pulse releases every waiter parked at the time), and neither are
/// manual-reset events or thread objects (no consumption to steal), nor
/// a mutex's current owner re-acquiring it recursively (it already
/// holds the mutex, so it steals nothing from the waiter). A multi-object
/// wait-all waiter is not reserved for either: it cannot consume one
/// member until every member is ready, so preserving a single unit for it
/// withholds that unit from threads that could use it now -- including the
/// thread that must ready its other members, which is a cooperative-
/// scheduler deadlock. It may be starved by fresh bargers instead, but it
/// can never be blocked by a unit it could not have taken; the
/// scheduler's oldest-first dispatch still favours it.
///
/// The caller passes the already-held thread table: `wait_for_resolved_objects`
/// holds it across the reservation sample, the fresh check, the park insert
/// and the post-insert re-evaluation, so no waiter can park in the window
/// between the sample and the insert (a waiter that parked there would be
/// invisible to the sample while the post-insert re-evaluation still used
/// the stale flags, letting this wait barge the latch out from under it).
/// A `try_lock` here would also silently drop every reservation whenever
/// the table was contended, reopening exactly the lost-wake window this
/// scan exists to close. The reservation lifts by itself when the parked
/// waiter's entry is removed (resume, deadline, or thread end through the
/// scheduler's own cleanup of that entry).
fn parked_reservations(
    table: &ThreadTable,
    teb: u64,
    waitables: &[&Arc<Mutex<Waitable>>],
    now: u64,
) -> Vec<bool> {
    let mut reserved = vec![false; waitables.len()];
    let suspended = suspended_tebs(table);
    for (index, object) in waitables.iter().enumerate() {
        reserved[index] = table.waits.iter().any(|(&waiter, pending)| {
            !suspended.contains(&waiter)
                && waiter != teb
                && matches!(pending, Pending::Objects(wait)
                    if wait.deadline.is_none_or(|deadline| now < deadline)
                        && (!wait.all || wait.objects.len() == 1)
                        && wait.objects.iter().any(|parked| Arc::ptr_eq(parked, object)))
        });
    }
    reserved
}

/// Whether `waitable` currently holds one consumable unit a fresh wait
/// could take from an older parked waiter: a set auto-reset event, a
/// semaphore with count above zero, or a free (unowned) mutex. A mutex
/// owned by the waiter itself is not such a unit for the owner —
/// recursive acquisition by the current owner does not deprive a parked
/// waiter, which is waiting for the final release. Manual-reset events
/// and thread objects are never consumable, so never preserved.
fn consumable_latch_present(waitable: &Waitable) -> bool {
    match waitable {
        Waitable::Event {
            manual_reset: false,
            signaled,
            pending,
            ..
        } => *signaled || *pending > 0,
        Waitable::Event { .. } => false,
        Waitable::Semaphore { count, .. } => *count > 0,
        Waitable::Mutex { owner, .. } => owner.is_none(),
        Waitable::Thread { .. } => false,
    }
}

/// TEBs of suspended threads. A suspended waiter cannot take anything
/// (docs/runtime/threads.md: "A wait is not satisfied while its thread is
/// suspended"), so it neither reserves a latch nor holds one back from a
/// reset. A wait with no thread entry (a restored or synthetic park) is not
/// suspended. Collected once per scan: checking every thread for every
/// waiter and object made the reservation quadratic in the blocked set (17
/// futex waiters x 17 threads on every fresh park of the shared slot
/// semaphore). A Vec (usually empty, hence no allocation) beats a set here:
/// suspensions are rare and few, so the linear membership test is cheaper.
fn suspended_tebs(table: &ThreadTable) -> Vec<u64> {
    table
        .threads
        .values()
        .filter(|thread| thread.suspend != 0)
        .map(|thread| thread.teb)
        .collect()
}

/// Whether a waiter that could actually consume a unit of `object` is parked
/// on it: the same eligibility [`parked_reservations`] applies (live,
/// unsuspended, unexpired, and able to take one member). Used by
/// `ResetEvent` so it does not retract a release already assigned to such a
/// waiter.
fn parked_on_object(table: &ThreadTable, object: &Arc<Mutex<Waitable>>, now: u64) -> bool {
    let suspended = suspended_tebs(table);
    table.waits.iter().any(|(&waiter, pending)| {
        !suspended.contains(&waiter)
            && matches!(pending, Pending::Objects(wait)
                if wait.deadline.is_none_or(|deadline| now < deadline)
                    && (!wait.all || wait.objects.len() == 1)
                    && wait.objects.iter().any(|parked| Arc::ptr_eq(parked, object)))
    })
}

/// `PulseEvent` epochs aligned with `waitables`, taken before the wait
/// is first evaluated so a pulse landing between the evaluation and the
/// park is recorded as the waiter's snapshot being advanced, never lost.
/// Every epoch is read under one hold of all distinct waitables, in
/// pointer order like `try_satisfy_pulsed`, so the snapshot is a single
/// cut: a pulse landing while the waiter is inside its wait call counts
/// for every member, or for none. Reading one lock at a time gave each
/// member its own cut — a pulse arriving between two reads was
/// already-seen for the later member, hanging a wait-all
/// movie-to-gameplay transition whose pulses land back to back.
/// Duplicated handles share the epoch read at their lowest index.
fn pulse_snapshot(waitables: &[&Arc<Mutex<Waitable>>]) -> Vec<u64> {
    // The common shape is one object (the futex-manager slot semaphore):
    // no ordering, dedup or aligned fill is needed, and this runs on every
    // fresh park, so skip the three temporary vectors.
    if let [object] = waitables {
        return vec![object.lock().expect("guest waitable state").pulse_epoch()];
    }
    let mut order: Vec<(usize, &Arc<Mutex<Waitable>>)> = waitables
        .iter()
        .enumerate()
        .map(|(index, object)| (index, *object))
        .collect();
    order.sort_by_key(|(_, object)| Arc::as_ptr(*object) as usize);
    let mut distinct: Vec<(usize, &Arc<Mutex<Waitable>>)> = Vec::with_capacity(order.len());
    for entry in order {
        if !distinct
            .iter()
            .any(|(_, object)| Arc::ptr_eq(object, entry.1))
        {
            distinct.push(entry);
        }
    }
    let mut guards = Vec::with_capacity(distinct.len());
    for (_, object) in &distinct {
        guards.push(object.lock().expect("guest waitable state"));
    }
    let mut epochs = vec![0; waitables.len()];
    for (index, object) in waitables.iter().enumerate() {
        if let Some(position) = distinct
            .iter()
            .position(|(_, other)| Arc::ptr_eq(other, object))
        {
            epochs[index] = guards[position].pulse_epoch();
        }
    }
    epochs
}

fn wait_for_resolved_objects(
    state: &ServicesState,
    teb: u64,
    waitables: &[&Arc<Mutex<Waitable>>],
    // Guest handles naming `waitables`, for the park trace only: the wait
    // keeps the objects, so a handle closed or renumbered after parking
    // cannot change it. Empty when the caller has no handle form.
    handles: &[u64],
    all: bool,
    timeout: u32,
) -> Result<u64, ExitReason> {
    // Re-entry guard: a thread with a parked object wait is retrying
    // that same blocked call (every service entry checks `resume_wait`
    // first; direct `wait_for_objects` callers may not). Evaluate the
    // parked wait against its stored pulse snapshot instead of taking a
    // fresh snapshot and overwriting the pending entry: a fresh snapshot
    // reads a pulse that landed while parked as already-seen, and the
    // re-park below would then park the waiter forever on pulse-only
    // readiness (the signaled latch survives a re-snapshot; a pulse does
    // not). `resume_parked_wait` is the fence-poll-free core of
    // `resume_wait`; it answers `None` when this thread has no parked
    // object wait, so one table lock both tests and evaluates the park
    // (the previous shape locked once just to ask `already_parked` and
    // again to resume). Fence polling happened in the caller and must not
    // repeat here: it re-takes the object table.
    if let Some(result) = resume_parked_wait(state, teb) {
        return result;
    }
    // Zero-timeout single-object fast path (the busy-poll shape: a guest
    // spinning on `WaitForSingleObject(h, 0)`). A fresh wait never reads
    // a pulse snapshot — pulses only ready waiters parked before them —
    // and this call never parks, so the snapshot and the anti-barging
    // reservation scan below are needed only when the object is actually
    // ready. Peek at readiness under the object's own lock (the decision
    // linearises at that hold, exactly as in `try_satisfy_pulsed`): when
    // not ready the poll is a plain `WAIT_TIMEOUT` with no snapshot, no
    // thread-table walk and none of the evaluation's allocations.
    // A ready object falls through to the full evaluation unchanged, so
    // consumption, anti-barging preservation and the mutex recursion
    // limit keep their existing semantics.
    if timeout == 0 && waitables.len() == 1 {
        let ready = waitables[0]
            .lock()
            .expect("guest waitable state")
            .is_ready(teb);
        if !ready {
            return Ok(WAIT_TIMEOUT);
        }
    }
    // Snapshotted before the fresh evaluation: a pulse with no waiter
    // parked yet is at or below every snapshot, so it never latches for
    // this wait; a pulse after this point advances past the snapshot.
    let pulse_epochs = pulse_snapshot(waitables);
    // Keep the objects themselves: closing a handle or changing the guest's
    // handle array does not change a wait already in progress.
    let pending = Pending::Objects(PendingWait {
        objects: waitables.iter().copied().map(Arc::clone).collect(),
        pulse_epochs,
        all,
        deadline: state.deadline(timeout),
    });
    // One continuous hold of the thread table across the reservation
    // sample, the fresh check, the park insert and the post-insert
    // re-evaluation. Sampling reservations and then inserting under
    // separate holds left a window: a waiter that parked in it was absent
    // from the sample, so the re-evaluation below used stale flags and
    // could consume the latch out from under that older waiter, which then
    // re-parked with no signal left. Keeping the table means no waiter can
    // park between the sample and the insert, so the sample is exactly
    // "parked before me". Lock order is threads-then-waitables, already
    // used by the re-evaluation and the abandonment path.
    let mut table = state.threads.lock().expect("guest thread table");
    // Anti-barging reservations (see `parked_reservations`), reused for the
    // post-insert re-evaluation below: both must leave a latch reserved for
    // a waiter parked before this call untouched.
    let reserved = parked_reservations(&table, teb, waitables, state.clock.performance_count());
    // Check-and-park: the in-module release paths (SetEvent,
    // ReleaseSemaphore/Mutex, abandonment, SignalObjectAndWait) mutate
    // their waitable under its own lock, so a signal cannot land between
    // the `try_satisfy` check below and the Pending insert while the
    // waiter holds that object's lock. Signaler paths outside this module
    // mutate the waitable under its own lock only (child-process
    // completion, DirectStorage event landings, thread exit), and
    // host-thread signalers are not serialized with this thread at all,
    // so the window is closed at the park itself instead: after inserting
    // the pending entry, re-evaluate against the stored snapshot (below).
    // A signal landing in the window is then consumed by this call rather
    // than left latched behind a park the scheduler already sampled as
    // tried at the current wake generation.
    if let Some(result) = try_satisfy_pulsed(waitables, None, all, teb, Some(&reserved)) {
        return result;
    }
    if timeout == 0 {
        return Ok(WAIT_TIMEOUT);
    }
    if !state.hooks.is_attached() {
        return state.fail(teb, ERROR_NOT_SUPPORTED, WAIT_FAILED);
    }
    // Sampled park trace: first 200 parks per TEB, then every 10,000th;
    // the pointer list is only formatted when sampled.
    if event_trace_wanted(EVENT_TRACE_PARK, teb, || {
        waitables.iter().map(|w| Arc::as_ptr(w) as u64).collect()
    }) {
        let ptrs: Vec<String> = waitables
            .iter()
            .map(|w| format!("{:p}", Arc::as_ptr(w)))
            .collect();
        // Handles beside the object pointers: the log then ties a parked
        // wait's host objects to the guest handles that name them, which
        // is what lets a later set/wake trace be attributed to a creator.
        let handles: Vec<String> = handles
            .iter()
            .map(|handle| format!("{handle:#x}"))
            .collect();
        eprintln!(
            "[event-trace] park teb={teb:#x} handles={handles:?} ptrs={ptrs:?} all={all} timeout={timeout} gen={}",
            state.hooks.wake_generation()
        );
    }
    table.waits.insert(teb, pending);
    // Post-insert re-evaluation (see the check-and-park note above): a
    // signal that landed between the `try_satisfy` check and the insert
    // is visible now — as a latched auto-reset signal or an advanced
    // pulse epoch against the stored snapshot — and this call consumes
    // it and returns satisfied instead of parking on top of it. When
    // nothing landed, this is the ordinary still-blocked outcome and the
    // pending entry (original snapshot and deadline) stays in place for
    // the scheduler's next retry. The re-evaluation carries the
    // reservations sampled under this same table hold: a signal landing
    // in the check-and-park window readies this waiter only when no older
    // waiter was already parked on that latch — otherwise the latch stays
    // for the older waiter and this call parks behind it. Pulse readiness
    // still readies this waiter (and leaves the latch) either way.
    if let Some(result) =
        resume_parked_wait_reserved_locked(state, &mut table, teb, Some(&reserved))
    {
        return result;
    }
    Err(ExitReason::GuestBlocked)
}

/// Continue the wait this thread is blocked in, if any. A signaled object
/// is consumed even when this retry runs after the deadline; the timeout
/// is only reported when nothing is ready. Waits carry no signal-arrival
/// timestamp, so a signal that landed before the deadline is reliably
/// honoured despite the late retry, and one landing in the narrow window
/// between the deadline passing and this retry is indistinguishable from
/// it and also honoured -- the documented late-retry tolerance, not a
/// claim that arrival time is recorded.
pub(super) fn resume_wait(state: &ServicesState, teb: u64) -> Option<Result<u64, ExitReason>> {
    poll_graphics_fence_events(state);
    resume_parked_wait(state, teb)
}

/// `resume_wait` without the graphics-fence poll, for callers that
/// already hold the object-table lock (`wait_for_objects` polled before
/// locking it, and `signal_event_handle` inside the poll re-takes that
/// lock) or that re-evaluate a wait they just parked. Lock order here is
/// threads-then-waitables, matching the abandonment path's
/// objects-then-threads-then-waitable nesting under any outer
/// object-table hold.
fn resume_parked_wait(state: &ServicesState, teb: u64) -> Option<Result<u64, ExitReason>> {
    resume_parked_wait_reserved(state, teb, None)
}

/// `resume_parked_wait` with per-object latch reservations aligned with
/// the parked wait's objects. Only the post-insert re-evaluation in
/// `wait_for_resolved_objects` passes reservations (sampled before the
/// insert, so they name waiters parked *before* this one); a scheduler
/// retry passes `None` — the scheduler dispatches parked waiters
/// oldest-first, and that order, not a reservation, decides which
/// parked waiter takes a latch both of them could claim.
fn resume_parked_wait_reserved(
    state: &ServicesState,
    teb: u64,
    reserved: Option<&[bool]>,
) -> Option<Result<u64, ExitReason>> {
    let mut table = state.threads.lock().expect("guest thread table");
    resume_parked_wait_reserved_locked(state, &mut table, teb, reserved)
}

/// [`resume_parked_wait_reserved`] under an already-held thread table, so a
/// caller that must keep the table across its park insert and this
/// re-evaluation (see `wait_for_resolved_objects`) can do so without
/// dropping and re-taking it in between.
fn resume_parked_wait_reserved_locked(
    state: &ServicesState,
    table: &mut ThreadTable,
    teb: u64,
    reserved: Option<&[bool]>,
) -> Option<Result<u64, ExitReason>> {
    let Some(Pending::Objects(pending)) = table.waits.get(&teb) else {
        return None;
    };
    // Consume the word-wake hint for this TEB now, whatever this wait's
    // shape and whatever the outcome below. A hint noted while a
    // multi-object or wait-all park was in place is never used to complete
    // that park, so leaving it set would let it complete a later
    // single-object wait with no signal behind it.
    let word_woken = state.take_word_woken(teb);
    let expired = pending
        .deadline
        .is_some_and(|deadline| state.clock.performance_count() >= deadline);
    // A timed wait is over once its deadline has passed (docs/runtime/
    // threads.md): an object signaled after that stays signaled for the next
    // wait instead of being taken by this expired one. Reporting the timeout
    // first, without consuming anything, is what makes a late signal
    // observable exactly once afterwards rather than silently swallowed.
    if expired {
        table.waits.remove(&teb);
        return Some(Ok(WAIT_TIMEOUT));
    }
    // A single-object park (the futex-manager slot semaphores) evaluates
    // from a stack slice: collecting into a Vec here allocated on every
    // scheduler recheck of every parked waiter.
    let satisfied = if let [object] = pending.objects.as_slice() {
        try_satisfy_pulsed(
            &[object],
            Some(&pending.pulse_epochs),
            pending.all,
            teb,
            reserved,
        )
    } else {
        let objects: Vec<&Arc<Mutex<Waitable>>> = pending.objects.iter().collect();
        try_satisfy_pulsed(
            &objects,
            Some(&pending.pulse_epochs),
            pending.all,
            teb,
            reserved,
        )
    };
    // Hybrid word wake: a host helper observed the parked futex word
    // change, or the scheduler's bounded futex recheck
    // (XENORA_FUTEX_RECHECK=1) decided the waiter has waited long enough.
    // The hint itself was taken unconditionally above; whether it may
    // complete this wait is decided below.
    // A word wake is a hint to recheck, never a signal. It may complete an
    // event wait (the guest re-reads the latch and re-parks harmlessly),
    // but not a wait whose success has to correspond to a real state change:
    //
    // A semaphore wait is a counting permit: the guest's wait wrapper
    // (PE 0x144e7f340) parks on the slot semaphore and unconditionally
    // unregisters its waiter slot (0x144e7f370) as soon as the wait
    // returns. Completing it from a word change without consuming a
    // count therefore frees a slot that the futex word can still name;
    // the next waiter on that word then gets `0x1455aa3b0 == false`
    // forever (that helper returns false for a slot whose byte has bit 7
    // set, i.e. a free slot), which is the observed livelock, and a pop
    // can also run on an empty queue.
    //
    // A mutex wait is ownership: returning success without taking the
    // mutex hands the guest a lock it does not hold. Its later
    // ReleaseMutex then fails with ERROR_NOT_OWNER (the guest owner word
    // is left cleared with waiter bits set) while this thread re-enters
    // the wait on a mutex Xenora still calls free, the observed spin. The
    // futex helper's re-CAS cannot repair kernel-mutex ownership.
    //
    // Only a genuine release/post completes these waits; the release path
    // already bumps the wake generation, so a real signal retries the
    // waiter through `satisfied`.
    let word_wake_completes = !pending.all
        && pending.objects.len() == 1
        && !matches!(
            &*pending.objects[0].lock().expect("guest waitable state"),
            Waitable::Semaphore { .. } | Waitable::Mutex { .. }
        );
    let result =
        satisfied.or_else(|| (word_wake_completes && word_woken).then_some(Ok(WAIT_OBJECT_0)));
    // Correlated resume trace (sampled like park, or filtered to one
    // waitable): log completed waits with waiter TEB, inner identities
    // and the wake generation at resume.
    let resume_value = match &result {
        Some(Ok(value)) => Some(*value),
        _ => None,
    };
    let resume_ptrs: Vec<u64> = if event_trace_enabled() || event_trace_id_filter().is_some() {
        pending
            .objects
            .iter()
            .map(|object| Arc::as_ptr(object) as u64)
            .collect()
    } else {
        Vec::new()
    };
    if result.is_some() {
        table.waits.remove(&teb);
    }
    if let Some(value) = resume_value
        && event_trace_wanted(EVENT_TRACE_RESUME, teb, || resume_ptrs.clone())
    {
        eprintln!(
            "[event-trace] resume_wait teb={teb:#x} result={value:#x} ptrs={resume_ptrs:?} gen={}",
            state.hooks.wake_generation()
        );
    }
    Some(result.unwrap_or(Err(ExitReason::GuestBlocked)))
}

/// Consume the objects if the wait is satisfied now.
///
/// The readiness predicate and the consumption happen under one hold of
/// every distinct object's lock, acquired in pointer order so concurrent
/// waits cannot deadlock on lock ordering. Checking and consuming under
/// separate lock acquisitions (the previous shape) let a racing waiter
/// take the same auto-reset signal twice, drove a semaphore count
/// negative, and -- for a wait-all whose check passed before a concurrent
/// `ResetEvent` but consumed after it -- resurrected a manual-reset event
/// through the old unconditional `consume`. Holding every lock across
/// check-and-consume makes successful waits linearise at the hold, makes
/// a failed wait-all consume nothing (there is no take-then-restore), and
/// means a reset racing a wait-all either lands entirely before the hold
/// (the wait sees the event not ready) or entirely after it (the wait
/// legitimately succeeded first). Single-object paths (`SetEvent`,
/// `ResetEvent`, releases) take only that object's lock, so they cannot
/// form a cycle with this sorted multi-lock hold.
#[cfg(test)]
fn try_satisfy(
    waitables: &[&Arc<Mutex<Waitable>>],
    all: bool,
    teb: u64,
) -> Option<Result<u64, ExitReason>> {
    try_satisfy_pulsed(waitables, None, all, teb, None)
}

/// One-object case of [`try_satisfy_pulsed`], which is the common shape:
/// the futex-manager slot semaphores are single-object waits and every
/// scheduler recheck of one runs here. Exactly the general path's decision
/// for `waitables.len() == 1` (one distinct object at position 0, wait
/// index 0), without the three temporary vectors and the sort/dedup.
fn try_satisfy_one(
    object: &Arc<Mutex<Waitable>>,
    snapshot: Option<u64>,
    teb: u64,
    reserved: bool,
) -> Option<Result<u64, ExitReason>> {
    let mut guard = object.lock().expect("guest waitable state");
    if !guard.is_ready_with_pulse(teb, snapshot) {
        return None;
    }
    let advanced = guard.pulse_advanced(snapshot);
    if reserved && !advanced && consumable_latch_present(&guard) {
        return None;
    }
    if guard.at_recursion_limit() {
        eprintln!(
            "[mutant-limit] teb={teb:#x} mutex recursion at the i32::MAX limit (STATUS_MUTANT_LIMIT_EXCEEDED; trapping as an unsupported exception)"
        );
        return Some(Err(ExitReason::IllegalInstruction(0xFE)));
    }
    let latch_is_preserved = reserved && consumable_latch_present(&guard);
    let via_pulse = advanced && (!guard.is_ready(teb) || latch_is_preserved);
    let abandoned = guard.consume_satisfied(teb, via_pulse, snapshot.is_some());
    Some(Ok(if abandoned {
        WAIT_ABANDONED_0
    } else {
        WAIT_OBJECT_0
    }))
}

/// `try_satisfy` for a parked waiter: `pulse_epochs` is the snapshot the
/// waiter took when it parked, aligned with `waitables`. An event whose
/// epoch advanced past its snapshot is ready for this waiter (and only
/// waiters parked before the pulse, since later waiters snapshot the
/// newer epoch). A fresh wait passes `None` and pulses never ready it.
/// `reserved`, aligned with `waitables` when present, preserves a
/// consumable unit (auto-reset latch, semaphore count, or free mutex —
/// see `consumable_latch_present`) for a waiter parked before this one:
/// a reserved member does not ready this wait on that unit alone, and a
/// pulse that also readied it leaves the unit in place for the older
/// waiter.
fn try_satisfy_pulsed(
    waitables: &[&Arc<Mutex<Waitable>>],
    pulse_epochs: Option<&[u64]>,
    all: bool,
    teb: u64,
    reserved: Option<&[bool]>,
) -> Option<Result<u64, ExitReason>> {
    if let [object] = waitables {
        return try_satisfy_one(
            object,
            pulse_epochs.and_then(|epochs| epochs.first().copied()),
            teb,
            reserved
                .and_then(|flags| flags.first().copied())
                .unwrap_or(false),
        );
    }
    // Distinct objects in stable pointer order (the sort is stable, so a
    // duplicated object keeps its lowest wait index; wait-all callers
    // reject duplicates upstream, wait-any takes the first ready index).
    let mut order: Vec<(usize, &Arc<Mutex<Waitable>>)> = waitables
        .iter()
        .enumerate()
        .map(|(index, object)| (index, *object))
        .collect();
    order.sort_by_key(|(_, object)| Arc::as_ptr(*object) as usize);
    let mut distinct: Vec<(usize, &Arc<Mutex<Waitable>>)> = Vec::with_capacity(order.len());
    for entry in order {
        if !distinct
            .iter()
            .any(|(_, object)| Arc::ptr_eq(object, entry.1))
        {
            distinct.push(entry);
        }
    }
    // Lock every distinct object in pointer order and hold all guards
    // until the consumption below is done.
    let mut guards = Vec::with_capacity(distinct.len());
    for (_, object) in &distinct {
        guards.push(object.lock().expect("guest waitable state"));
    }
    let snapshot =
        |position: usize| pulse_epochs.and_then(|epochs| epochs.get(distinct[position].0).copied());
    let reserved_at = |position: usize| {
        reserved
            .and_then(|flags| flags.get(distinct[position].0).copied())
            .unwrap_or(false)
    };
    // A reserved consumable unit currently present (see
    // `consumable_latch_present`) is preserved for the older parked
    // waiter, so it does not ready this (fresh or just-parked) wait;
    // pulse-advanced readiness is never preserved away, since a pulse
    // releases every waiter parked before it.
    let latch_preserved = |position: usize| {
        reserved_at(position)
            && !guards[position].pulse_advanced(snapshot(position))
            && consumable_latch_present(&guards[position])
    };
    let mut ready: Vec<usize> = distinct
        .iter()
        .enumerate()
        .filter_map(|(position, _)| {
            (guards[position].is_ready_with_pulse(teb, snapshot(position))
                && !latch_preserved(position))
            .then_some(position)
        })
        .collect();
    if ready.is_empty() || (all && ready.len() != distinct.len()) {
        return None;
    }
    // Report and consume in wait-index order, as before.
    ready.sort_by_key(|&position| distinct[position].0);
    if !all {
        ready.truncate(1);
    }
    if ready
        .iter()
        .any(|&position| guards[position].at_recursion_limit())
    {
        // Windows raises STATUS_MUTANT_LIMIT_EXCEEDED; exceptions are unsupported.
        // Name the cause in the fault report: the dispatcher's [fe-fault]
        // line only identifies the wait service, not the mutant limit.
        eprintln!(
            "[mutant-limit] teb={teb:#x} mutex recursion at the i32::MAX limit (STATUS_MUTANT_LIMIT_EXCEEDED; trapping as an unsupported exception)"
        );
        return Some(Err(ExitReason::IllegalInstruction(0xFE)));
    }
    let first = distinct[ready[0]].0 as u64;
    let mut abandoned = None;
    for &position in &ready {
        // Pulse-only readiness suppresses consumption (the pulse leaves
        // no latch to take). A member that is also signal-ready — an
        // auto-reset latch that landed after the park, on top of the
        // pulse — consumes its latch: the wait linearises at this hold,
        // so exactly one waiter takes the one signal. A reserved latch
        // (an older waiter parked on it before this wait) is the one
        // exception: this waiter completes on the pulse alone and the
        // latch stays for the older waiter.
        let latch_is_preserved =
            reserved_at(position) && consumable_latch_present(&guards[position]);
        let via_pulse = guards[position].pulse_advanced(snapshot(position))
            && (!guards[position].is_ready(teb) || latch_is_preserved);
        if guards[position].consume_satisfied(teb, via_pulse, pulse_epochs.is_some()) {
            abandoned.get_or_insert(distinct[position].0 as u64);
        }
    }
    Some(Ok(match abandoned {
        Some(index) => WAIT_ABANDONED_0 + index,
        None => WAIT_OBJECT_0 + first,
    }))
}

impl ServicesState {
    /// Release every mutex owned by a guest thread that has ended.
    pub(super) fn abandon_mutexes(&self, teb: u64) {
        // Thread-end trace pruning (before any other lock, so the counter
        // mutex stays a leaf): `end_thread` calls this only after removing
        // the thread, and the dead thread emits no further park/resume
        // traces for its TEB.
        prune_event_trace_thread(teb);
        let objects = self.objects.lock().expect("guest object state");
        let table = self.threads.lock().expect("guest thread table");
        let handles = objects.handles.values().filter_map(|object| match object {
            GuestObject::Waitable { state, .. } => Some(state),
            _ => None,
        });
        // A waiter keeps an object alive after its last handle is closed.
        let waiting = table.waits.values().flat_map(|pending| match pending {
            Pending::Objects(wait) => wait.objects.as_slice(),
            _ => &[],
        });
        let mut freed: Vec<Arc<Mutex<Waitable>>> = Vec::new();
        for object in handles.chain(waiting) {
            if let Waitable::Mutex {
                owner,
                recursion,
                abandoned,
                ..
            } = &mut *object.lock().expect("guest waitable state")
                && *owner == Some(teb)
            {
                (*owner, *recursion, *abandoned) = (None, 0, true);
                freed.push(Arc::clone(object));
            }
        }
        drop(table);
        drop(objects);
        // Abandoning is a release: wake parked waiters promptly (the
        // object's own condition plus the generation bump) instead of
        // relying on the caller's later signal. The woken waiter re-checks
        // under the object lock and consumes as WAIT_ABANDONED, so exactly
        // one waiter proceeds.
        for object in &freed {
            notify_object_wake(object);
        }
        if !freed.is_empty() {
            wake_object_waiters(self);
        }
    }
}

// Keep the ABI arguments and entry-point selector explicit in the service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_semaphore_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    count: i32,
    maximum: i32,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    create_semaphore_inner(
        state,
        memory,
        teb,
        SemaphoreRequest {
            attributes,
            count,
            maximum,
            name,
            wide,
            access: SEMAPHORE_ALL_ACCESS,
        },
    )
}

// Keep the ABI arguments and entry-point selector explicit in the service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_semaphore_ex_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    count: i32,
    maximum: i32,
    name: u64,
    wide: bool,
    flags: u64,
    access: u64,
) -> Result<u64, ExitReason> {
    if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
        eprintln!(
            "[semaphore-ex] attributes={:#x} count={} maximum={} name={:#x} flags_raw={:#x} flags32={:#x} access={:#x}",
            attributes, count, maximum, name, flags, flags as u32, access
        );
    }
    // Windows reserve `flags` for future use and require it to be zero.
    if (flags as u32) != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    create_semaphore_inner(
        state,
        memory,
        teb,
        SemaphoreRequest {
            attributes,
            count,
            maximum,
            name,
            wide,
            access: access as u32,
        },
    )
}

struct SemaphoreRequest {
    attributes: u64,
    count: i32,
    maximum: i32,
    name: u64,
    wide: bool,
    access: u32,
}

fn create_semaphore_inner(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    request: SemaphoreRequest,
) -> Result<u64, ExitReason> {
    let SemaphoreRequest {
        attributes,
        count,
        maximum,
        name,
        wide,
        access,
    } = request;
    validate_security_attributes(memory, attributes)?;
    if access & !SEMAPHORE_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let name = match name {
        0 => None,
        address => match read_semaphore_name(memory, address, wide) {
            Ok(text) => Some(text),
            Err(error) => return state.fail(teb, error, 0),
        },
    };
    if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
        eprintln!("[semaphore-create] normalized={name:?} count={count} maximum={maximum}");
    }
    let mut objects = state.objects.lock().expect("guest object state");
    if let Some(text) = &name
        && (find_named_mutex(&objects, state, text).is_some()
            || find_named_event200(&objects, state, text).is_some()
            || super::file_mapping::named_mapping203(&objects, state, text).is_some())
    {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    if let Some(text) = &name
        && let Some(object) = find_semaphore(&objects, state, text)
    {
        let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
        if handle != 0 {
            state.set_last_error(teb, ERROR_ALREADY_EXISTS);
            if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
                eprintln!(
                    "[semaphore-create] reused handle={handle:#x} last-error={ERROR_ALREADY_EXISTS}"
                );
            }
        }
        return Ok(handle);
    }
    if maximum <= 0 || count < 0 || count > maximum {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let named = name.is_some();
    let object = Arc::new(Mutex::new(Waitable::Semaphore {
        count,
        maximum,
        name: name.map(|text| SemaphoreName {
            owner: Arc::downgrade(state),
            text,
        }),
    }));
    let handle = insert_waitable_handle(&mut objects, state, teb, object, access)?;
    if named && handle != 0 {
        state.set_last_error(teb, 0);
        if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
            eprintln!("[semaphore-create] new handle={handle:#x}");
        }
    }
    Ok(handle)
}

pub(super) fn open_semaphore_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    access: u64,
    inherit: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let access = access as u32;
    if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
        eprintln!(
            "[semaphore-open] access={access:#x} inherit={inherit:#x} name={name:#x} wide={wide}"
        );
    }
    if inherit != 0 || access & !SEMAPHORE_ALL_ACCESS != 0 {
        if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
            eprintln!("[semaphore-open] rejected=inheritance-or-access");
        }
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if name == 0 {
        return state.fail(teb, ERROR_INVALID_NAME, 0);
    }
    let text = match read_semaphore_name(memory, name, wide) {
        Ok(name) => name,
        Err(error) => {
            if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
                eprintln!("[semaphore-open] rejected=name error={error}");
            }
            return state.fail(teb, error, 0);
        }
    };
    if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
        eprintln!("[semaphore-open] normalized={text:?}");
    }
    let mut objects = state.objects.lock().expect("guest object state");
    let Some(object) = find_semaphore(&objects, state, &text) else {
        if std::env::var_os("XENORA_SEMAPHORE_TRACE").is_some() {
            eprintln!("[semaphore-open] rejected=not-found");
        }
        return state.fail(teb, ERROR_FILE_NOT_FOUND, 0);
    };
    insert_waitable_handle(&mut objects, state, teb, object, access)
}

/// `XENORA_HANDLE_TRACE_RANGE=0xLO-0xHI`: log every wait/release on
/// handles in the range (bounded per handle), for tracing one guest
/// futex/semaphore family end to end (who waits, who releases, who
/// holds). Disabled cost: one cached env parse + range compare.
fn handle_trace_wanted(handle: u64) -> bool {
    static RANGE: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    let range = RANGE.get_or_init(|| {
        let raw = std::env::var("XENORA_HANDLE_TRACE_RANGE").ok()?;
        let (lo, hi) = raw.split_once('-')?;
        let parse = |s: &str| u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
        Some((parse(lo)?, parse(hi)?))
    });
    match range {
        Some((lo, hi)) => (*lo..=*hi).contains(&handle),
        None => false,
    }
}

fn trace_wait_target(state: &Arc<ServicesState>, handle: u64, teb: u64, timeout: u32) {
    let detail = {
        let objects = state.objects.lock().expect("guest object state");
        match objects.handles.get(&handle) {
            Some(GuestObject::Waitable {
                state: waitable,
                access,
            }) => {
                let ptr = Arc::as_ptr(waitable) as u64;
                let guard = waitable.lock().expect("guest waitable state");
                let kind = match &*guard {
                    Waitable::Event {
                        manual_reset,
                        signaled,
                        ..
                    } => format!("Event(manual={manual_reset},signaled={signaled})"),
                    Waitable::Semaphore { count, maximum, .. } => {
                        format!("Semaphore(count={count},max={maximum})")
                    }
                    Waitable::Mutex { owner, .. } => format!("Mutex(owner={owner:?})"),
                    Waitable::Thread { id, .. } => format!("Thread(id={id})"),
                };
                format!("timeout={timeout} ptr={ptr:#x} kind={kind} access={access:#x}")
            }
            Some(_) => format!("timeout={timeout} non-waitable"),
            None => format!("timeout={timeout} unmapped"),
        }
    };
    trace_handle_range("wait", handle, teb, &detail);
}

/// Whether a handle-range event with per-handle sequence `n` is printed.
///
/// Waits repeat by the thousand (a poll loop), so they are sampled. Inserts
/// and releases are rare state changes and are exactly the events a
/// handshake trace is read for: dropping a release because the same handle
/// had already been waited on 12,000 times makes a completed C->D handshake
/// look like "D was never posted". They are therefore never sampled out.
fn handle_trace_sampled(kind: &str, n: u64) -> bool {
    kind != "wait" || n <= 200 || n % 1000 == 0
}

fn trace_handle_range(kind: &str, handle: u64, teb: u64, detail: &str) {
    if !handle_trace_wanted(handle) {
        return;
    }
    static COUNTS: OnceLock<Mutex<BTreeMap<u64, u64>>> = OnceLock::new();
    let counts = COUNTS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let n = {
        let mut counts = counts.lock().expect("handle trace counts");
        *counts.entry(handle).and_modify(|c| *c += 1).or_insert(1)
    };
    if handle_trace_sampled(kind, n) {
        eprintln!("[handle-trace] {kind} handle={handle:#x} teb={teb:#x} n={n} {detail}");
    }
}

pub(super) fn release_semaphore_typed(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    amount: i32,
    output: u64,
) -> Result<u64, ExitReason> {
    if amount <= 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: waitable,
        access,
    }) = objects.handles.get(&handle)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let waitable_ptr = Arc::as_ptr(waitable) as u64;
    let waitable_object = Arc::clone(waitable);
    let mut waitable = waitable.lock().expect("guest waitable state");
    let Waitable::Semaphore { count, maximum, .. } = &mut *waitable else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if access & SEMAPHORE_MODIFY_STATE == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    if amount > *maximum - *count {
        return state.fail(teb, ERROR_TOO_MANY_POSTS, 0);
    }
    if output != 0 && memory.write_u32(output, *count as u32).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    *count += amount;
    trace_handle_range(
        "release",
        handle,
        teb,
        &format!("amount={amount} count_now={count} ptr={waitable_ptr:#x}"),
    );
    // Sampled release trace: first 200 per kind, then every 10,000th.
    if event_trace_wanted(EVENT_TRACE_RELEASE_SEMAPHORE, 0, move || vec![waitable_ptr]) {
        eprintln!(
            "[event-trace] ReleaseSemaphore handle={handle:#x} ptr={waitable_ptr:#x} teb={teb:#x} amount={amount} count_now={count} gen={}",
            state.hooks.wake_generation()
        );
    }
    // Still under the semaphore lock: release its own blocked waits on the
    // object condition before the process-wide generation.
    notify_object_wake(&waitable_object);
    wake_object_waiters(state);
    Ok(1)
}

pub(super) fn release_semaphore_shared(
    state: &Arc<ServicesState>,
    memory: &crate::memory::SharedMemory<'_>,
    teb: u64,
    handle: u64,
    amount: i32,
    output: u64,
) -> Result<u64, ExitReason> {
    if amount <= 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: waitable,
        access,
    }) = objects.handles.get(&handle)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let waitable_object = Arc::clone(waitable);
    let mut waitable = waitable.lock().expect("guest waitable state");
    let Waitable::Semaphore { count, maximum, .. } = &mut *waitable else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if access & SEMAPHORE_MODIFY_STATE == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    if amount > *maximum - *count {
        return state.fail(teb, ERROR_TOO_MANY_POSTS, 0);
    }
    if output != 0 && memory.write_u32(output, *count as u32).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    *count += amount;
    notify_object_wake(&waitable_object);
    wake_object_waiters(state);
    Ok(1)
}

/// Stall-breaker token injection for a futex-style semaphore waiter
/// (see `threads::force_semaphore_token_for_id`): adds one count to a
/// `maximum > 1` semaphore sitting at zero and wakes its waiters. The
/// guest futex loop re-CASes its lock word after waking, so a spurious
/// token costs one failed CAS and a re-park; a lost release (releaser
/// freed the word but its semaphore post never landed) is recovered.
/// Token-as-lock semaphores (`maximum == 1`) are never forced.
///
/// That recheck premise is verified for the lock-word futex shape the
/// breaker was added for; it is NOT established for a ticket/count wait
/// on the same primitive shape (a ring consumer that proceeds on wake
/// without re-reading its count would copy an unwritten slot on a
/// forced token). This function cannot distinguish the two waiters --
/// it sees only the waitable -- so every injection is logged
/// unconditionally (the scheduler rate-limits injections to one per
/// parked thread per 4096 turns after a 50,000-turn park, bounding the
/// volume): a `[stall-breaker]` line immediately before a guest fault
/// on a thread parked on this semaphore is the discriminator for that
/// case, and `XENORA_STALL_BREAKER=0` is the A/B switch.
pub(super) fn force_semaphore_token(
    state: &ServicesState,
    waitable: &Arc<Mutex<Waitable>>,
) -> bool {
    let waitable_ptr = Arc::as_ptr(waitable) as u64;
    let maximum = {
        let mut guard = waitable.lock().expect("guest waitable state");
        let Waitable::Semaphore { count, maximum, .. } = &mut *guard else {
            return false;
        };
        if *maximum <= 1 || *count != 0 {
            return false;
        }
        *count += 1;
        notify_object_wake(waitable);
        *maximum
    };
    static FORCED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = FORCED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    eprintln!(
        "[stall-breaker] forced semaphore token ptr={waitable_ptr:#x} occurrence={n} count=0->1 maximum={maximum} gen={} (waiter recheck unverified; object waits excluded by caller)",
        state.hooks.wake_generation()
    );
    wake_object_waiters(state);
    true
}

pub(super) fn create_event_typed(
    state: &ServicesState,
    teb: u64,
    attributes: u64,
    manual_reset: u64,
    signaled: u64,
    name: u64,
) -> Result<u64, ExitReason> {
    // This entry receives no guest memory, so a non-null
    // `SECURITY_ATTRIBUTES` cannot be readability-checked here the way the
    // memory-carrying create paths check it; it is accepted and its
    // contents ignored (Xenora has no ACL model).
    let _ = attributes;
    if name != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let handle = insert_waitable(
        state,
        teb,
        Waitable::Event {
            manual_reset: manual_reset as u32 != 0,
            signaled: signaled as u32 != 0,
            pending: 0,
            pulse_epoch: 0,
        },
        EVENT_ALL_ACCESS,
    )?;
    trace_handle_transition(
        "create_event_typed",
        handle,
        teb,
        &format!(
            "manual_reset={} initial={}",
            manual_reset as u32 != 0,
            signaled as u32 != 0
        ),
    );
    Ok(handle)
}

/// Memory-carrying legacy `CreateEvent` entry: a null name takes the
/// plain path above; a named one unifies onto the shared named-event
/// creation (wide or narrow per the entry point) instead of the
/// memory-less entry's not-supported refusal.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_event_typed_mem(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    manual_reset: u64,
    signaled: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    if name == 0 {
        return create_event_typed(state, teb, attributes, manual_reset, signaled, name);
    }
    let flags = u32::from(manual_reset as u32 != 0) | 2 * u32::from(signaled as u32 != 0);
    create_named_event_inner(
        state,
        memory,
        teb,
        attributes,
        name,
        flags,
        EVENT_ALL_ACCESS,
        wide,
    )
}

/// Memory-carrying legacy `CreateEventEx` entry, unified onto the named
/// path the same way.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_event_ex_typed_mem(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    name: u64,
    flags: u64,
    access: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    if name == 0 {
        return create_event_ex_inner(state, Some(memory), teb, attributes, name, flags, access);
    }
    create_named_event_inner(
        state,
        memory,
        teb,
        attributes,
        name,
        flags as u32,
        access as u32,
        wide,
    )
}

pub(super) fn create_event_ex_typed(
    state: &ServicesState,
    teb: u64,
    attributes: u64,
    name: u64,
    flags: u64,
    access: u64,
) -> Result<u64, ExitReason> {
    // Legacy entry with no guest memory (see `create_event_typed`): a
    // non-null `SECURITY_ATTRIBUTES` is accepted unchecked here; the
    // memory-carrying named-event path validates it before creating.
    create_event_ex_inner(state, None, teb, attributes, name, flags, access)
}

#[allow(clippy::too_many_arguments)]
fn create_event_ex_inner(
    state: &ServicesState,
    memory: Option<&GuestMemory>,
    teb: u64,
    attributes: u64,
    name: u64,
    flags: u64,
    access: u64,
) -> Result<u64, ExitReason> {
    if let Some(memory) = memory {
        validate_security_attributes(memory, attributes)?;
    }
    let flags = flags as u32;
    let access = access as u32;
    if name != 0 || access & !EVENT_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if flags & !(CREATE_EVENT_MANUAL_RESET | CREATE_EVENT_INITIAL_SET) != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let handle = insert_waitable(
        state,
        teb,
        Waitable::Event {
            manual_reset: flags & CREATE_EVENT_MANUAL_RESET != 0,
            signaled: flags & CREATE_EVENT_INITIAL_SET != 0,
            pending: 0,
            pulse_epoch: 0,
        },
        access,
    )?;
    trace_handle_transition(
        "create_event",
        handle,
        teb,
        &format!(
            "manual_reset={} initial={}",
            flags & CREATE_EVENT_MANUAL_RESET != 0,
            flags & CREATE_EVENT_INITIAL_SET != 0
        ),
    );
    Ok(handle)
}

pub(super) fn set_or_reset_event_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
    signaled: bool,
) -> Result<u64, ExitReason> {
    // Resolve the object and its access grant, then let the object table go:
    // the reset path below has to take the thread table before the waitable
    // (the park's lock order), and the object table is never held across
    // that. The `Arc` keeps the waitable alive, exactly as a wait does.
    let (object, access) = {
        let objects = state.objects.lock().expect("guest object state");
        let Some(GuestObject::Waitable {
            state: waitable,
            access,
        }) = objects.handles.get(&handle)
        else {
            return state.fail(teb, ERROR_INVALID_HANDLE, 0);
        };
        (Arc::clone(waitable), *access)
    };
    let event_ptr = Arc::as_ptr(&object);
    // A Set is remembered in the object itself, so the waitable lock is all
    // it needs. A Reset must not retract a signal that already released a
    // parked waiter -- Windows resets an auto-reset event at release time,
    // and the released waiter has not retried yet -- so it takes the thread
    // table first and decides under one hold of both locks. Lock order is
    // threads-then-waitables, the same order the park and the abandonment
    // path use; the Set path takes no thread table at all.
    let table = if signaled {
        None
    } else {
        Some(state.threads.lock().expect("guest thread table"))
    };
    let mut waitable = object.lock().expect("guest waitable state");
    let Waitable::Event {
        manual_reset,
        signaled: current,
        pending,
        ..
    } = &mut *waitable
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if access & EVENT_MODIFY_STATE == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    if signaled {
        if *manual_reset {
            *current = true;
        } else if *current {
            *pending += 1;
        } else {
            *current = true;
        }
    } else {
        // The release a parked waiter was woken for is already its own: it
        // was assigned when the event was set, exactly like the `pending`
        // count a set burst leaves. Clearing the latch here would strand it
        // on a wait that can never be retried satisfied. A waiter that
        // cannot consume the latch (a multi-object wait-all) or that will
        // never run (expired, suspended) does not hold the reset back, the
        // same eligibility `parked_reservations` applies.
        let released_to_waiter = !*manual_reset
            && *current
            && table.as_ref().is_some_and(|table| {
                parked_on_object(table, &object, state.clock.performance_count())
            });
        if !released_to_waiter {
            *current = false;
        }
    }
    drop(table);
    if signaled {
        // Under the event lock (the thread table is already gone): release
        // this object's own blocked waits on its condition.
        notify_object_wake(&object);
    }
    drop(waitable);
    trace_handle_transition("set_or_reset", handle, teb, &format!("signaled={signaled}"));
    // Sampled set/reset trace: first 200 per kind (set vs reset), then
    // every 10,000th.
    if event_trace_wanted(EVENT_TRACE_SET_OR_RESET, u64::from(signaled), || {
        vec![event_ptr as u64]
    }) {
        eprintln!(
            "[event-trace] set_or_reset handle={handle:#x} ptr={event_ptr:p} signaled={signaled} teb={teb:#x} gen={}",
            state.hooks.wake_generation()
        );
    }
    if signaled {
        wake_object_waiters(state);
    }
    Ok(1)
}

/// `PulseEvent`: release the threads currently waiting on the event
/// without signaling it. Only the pulse epoch advances, so waiters
/// parked before the pulse observe the advance and complete, while the
/// event keeps its signaled state and later waiters block as before.
pub(super) fn pulse_event_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: event,
        access,
    }) = objects.handles.get(&handle)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let event_ptr = Arc::as_ptr(event);
    let event_object = Arc::clone(event);
    let mut event = event.lock().expect("guest waitable state");
    let Waitable::Event { pulse_epoch, .. } = &mut *event else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if access & EVENT_MODIFY_STATE == 0 {
        return state.fail(teb, ERROR_ACCESS_DENIED, 0);
    }
    *pulse_epoch = pulse_epoch.wrapping_add(1);
    trace_handle_transition("pulse_event", handle, teb, &format!("epoch={pulse_epoch}"));
    if event_trace_wanted(EVENT_TRACE_PULSE_EVENT, 0, || vec![event_ptr as u64]) {
        eprintln!(
            "[event-trace] pulse_event handle={handle:#x} ptr={event_ptr:p} epoch={pulse_epoch} teb={teb:#x} gen={}",
            state.hooks.wake_generation()
        );
    }
    notify_object_wake(&event_object);
    wake_object_waiters(state);
    Ok(1)
}

pub(super) fn validate_event_handle(state: &ServicesState, handle: u64) -> bool {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: event,
        access,
    }) = objects.handles.get(&handle)
    else {
        return false;
    };
    if access & EVENT_MODIFY_STATE == 0 {
        return false;
    }
    matches!(
        &*event.lock().expect("guest waitable state"),
        Waitable::Event { .. }
    )
}

#[track_caller]
pub(super) fn signal_event_handle(state: &ServicesState, handle: u64) -> bool {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: event,
        access,
    }) = objects.handles.get(&handle)
    else {
        return false;
    };
    if access & EVENT_MODIFY_STATE == 0 {
        return false;
    }
    let event_ptr = Arc::as_ptr(event);
    let event_object = Arc::clone(event);
    let mut event = event.lock().expect("guest waitable state");
    let Waitable::Event {
        manual_reset,
        signaled: current,
        pending,
        ..
    } = &mut *event
    else {
        return false;
    };
    if *manual_reset {
        *current = true;
    } else if *current {
        *pending += 1;
    } else {
        *current = true;
    }
    // Sampled signal trace: first 200 per kind, then every 10,000th.
    // File, audio and graphics completions share this signal path.
    if event_trace_handle_filter().contains(&handle) {
        trace_handle_transition(
            "signal_handle_host",
            handle,
            0,
            &format!(
                "ptr={event_ptr:p} gen={} source={} thread={:?}",
                state.hooks.wake_generation(),
                std::panic::Location::caller(),
                std::thread::current().name()
            ),
        );
    }
    if event_trace_wanted(EVENT_TRACE_SIGNAL_HANDLE, 0, || vec![event_ptr as u64]) {
        eprintln!(
            "[event-trace] signal_handle handle={handle:#x} ptr={event_ptr:p} signaler=host gen={}",
            state.hooks.wake_generation()
        );
    }
    notify_object_wake(&event_object);
    wake_object_waiters(state);
    true
}

// Bounded fence-poll watchdog diagnostics. Diagnostics only: the helpers
// never fail, signal, or otherwise change what the guest observes, and they
// skip counting if a static lock is contended or poisoned. At the wait sites
// in this module `poll_ready_fence_events` exposes only ready Win32 event
// handles, not the pending fence, so the stall key there is site-scoped; the
// D3D12 command-method sites pass their queue/fence handles explicitly.
//
// Keys are small integers `(site, fence)` into fixed static slot arrays:
// call sites must not `format!` a String per poll (QueueExecute /
// QueueSignal / FenceCompleted run per guest command). The watchdog as a
// whole is opt-in behind a cached OnceLock gate (modelled on
// `dxil_drop_trace_enabled` in `d3d12_device/dxil.rs`): with diagnostics
// off, the keyed helpers return immediately having touched no lock and no
// allocation. The legacy `&str` shims below remain only so not-yet-migrated
// call sites in `d3d12_device/command_method.rs` (outside this change's
// scope) still compile; they hash the caller's string into the same
// integer slots instead of storing it.
const FENCE_POLL_DIAG_CAP: usize = 64;
const FENCE_STALL_POLL_THRESHOLD: u64 = 1_000_000;
const FENCE_STALL_ELAPSED: std::time::Duration = std::time::Duration::from_secs(30);

/// Fence-poll watchdog site tags: the `site` half of a `(site, fence)` key.
pub(super) const FENCE_POLL_SITE_EVENTS: u8 = 0;
pub(super) const FENCE_POLL_SITE_QUEUE_EXECUTE: u8 = 1;
pub(super) const FENCE_POLL_SITE_QUEUE_SIGNAL: u8 = 2;
pub(super) const FENCE_POLL_SITE_FENCE_COMPLETED: u8 = 3;
pub(super) const FENCE_POLL_SITE_FENCE_SIGNAL: u8 = 4;
/// Hash of a legacy `&str` key, for the unmigrated `&str` shims below.
pub(super) const FENCE_POLL_SITE_LEGACY: u8 = 5;

/// Cached fence-poll-watchdog gate: `XENORA_FENCE_POLL_TRACE` set, or the
/// existing `XENORA_EVENT_TRACE=1` gate for this module. Parsed once, so
/// the hot poll path pays one OnceLock load when diagnostics are off.
pub(super) fn fence_poll_diag_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_FENCE_POLL_TRACE").is_some() || event_trace_enabled()
    })
}

#[derive(Clone, Copy)]
struct FenceStallSlot {
    site: u8,
    occupied: bool,
    reported: bool,
    fence: u64,
    first_not_ready: Option<std::time::Instant>,
    polls: u64,
}

impl FenceStallSlot {
    const EMPTY: Self = Self {
        site: 0,
        occupied: false,
        reported: false,
        fence: 0,
        first_not_ready: None,
        polls: 0,
    };

    fn matches(&self, site: u8, fence: u64) -> bool {
        self.occupied && self.site == site && self.fence == fence
    }
}

static FENCE_STALL_SLOTS: Mutex<[FenceStallSlot; FENCE_POLL_DIAG_CAP]> =
    Mutex::new([FenceStallSlot::EMPTY; FENCE_POLL_DIAG_CAP]);

#[derive(Clone, Copy)]
struct FencePollErrorSlot {
    site: u8,
    occupied: bool,
    fence: u64,
    error_hash: u64,
}

impl FencePollErrorSlot {
    const EMPTY: Self = Self {
        site: 0,
        occupied: false,
        fence: 0,
        error_hash: 0,
    };

    fn matches(&self, site: u8, fence: u64, error_hash: u64) -> bool {
        self.occupied && self.site == site && self.fence == fence && self.error_hash == error_hash
    }
}

static FENCE_POLL_ERROR_SLOTS: Mutex<[FencePollErrorSlot; FENCE_POLL_DIAG_CAP]> =
    Mutex::new([FencePollErrorSlot::EMPTY; FENCE_POLL_DIAG_CAP]);

/// Allocation-free FNV-1a 64-bit hash, used only inside this diagnostic
/// (legacy-key hashing and error dedupe). Collisions merely merge two
/// diagnostic keys in the capped slot arrays; nothing guest-visible is
/// keyed by it.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_continue(0xcbf2_9ce4_8422_2325, bytes)
}

/// `fmt::Write` sink that FNV-1a-hashes everything written to it, so a
/// `GraphicsError`'s `Debug` text can be deduped without formatting a
/// String for it.
struct Fnv1aHasher(u64);

impl std::fmt::Write for Fnv1aHasher {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.0 = fnv1a_64_continue(self.0, text.as_bytes());
        Ok(())
    }
}

fn fnv1a_64_continue(mut hash: u64, bytes: &[u8]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn graphics_error_hash(error: &crate::graphics::GraphicsError) -> u64 {
    use std::fmt::Write as _;
    let mut hasher = Fnv1aHasher(0xcbf2_9ce4_8422_2325);
    let _ = write!(hasher, "{error:?}");
    hasher.0
}

/// Log label for a `(site, fence)` key, built only on the report/first-error
/// path (once per streak / distinct error), never per poll. Shapes track
/// the previous `format!` keys as closely as the integer key allows: the
/// variable tail (signalled value, executed list handles) is not part of
/// the key and is no longer shown.
fn fence_poll_site_label(site: u8, fence: u64) -> String {
    match site {
        FENCE_POLL_SITE_EVENTS => "events-poll".to_owned(),
        FENCE_POLL_SITE_QUEUE_EXECUTE => format!("QueueExecute queue={fence:#x}"),
        FENCE_POLL_SITE_QUEUE_SIGNAL => format!("QueueSignal fence={fence:#x}"),
        FENCE_POLL_SITE_FENCE_COMPLETED => format!("FenceCompleted fence={fence:#x}"),
        FENCE_POLL_SITE_FENCE_SIGNAL => format!("FenceSignal fence={fence:#x}"),
        FENCE_POLL_SITE_LEGACY => format!("fence-poll key={fence:#x}"),
        _ => format!("fence-poll site={site} fence={fence:#x}"),
    }
}

/// One watchdog step over a slot array. `now` is a parameter so tests can
/// drive the 30s threshold without sleeping. Returns `(polls,
/// elapsed_secs)` exactly once per not-ready streak, when the poll count
/// exceeds 1M or the streak exceeds 30s (unchanged thresholds).
fn fence_stall_observe_slots(
    slots: &mut [FenceStallSlot],
    site: u8,
    fence: u64,
    ready_any: bool,
    now: std::time::Instant,
) -> Option<(u64, u64)> {
    if ready_any {
        if let Some(slot) = slots.iter_mut().find(|slot| slot.matches(site, fence)) {
            *slot = FenceStallSlot::EMPTY;
        }
        return None;
    }
    let index = match slots.iter().position(|slot| slot.matches(site, fence)) {
        Some(index) => index,
        None => match slots.iter().position(|slot| !slot.occupied) {
            Some(index) => {
                slots[index] = FenceStallSlot {
                    site,
                    occupied: true,
                    reported: false,
                    fence,
                    first_not_ready: Some(now),
                    polls: 0,
                };
                index
            }
            None => return None,
        },
    };
    let entry = &mut slots[index];
    entry.polls = entry.polls.saturating_add(1);
    let first = entry.first_not_ready.unwrap_or(now);
    let elapsed = now
        .checked_duration_since(first)
        .unwrap_or(std::time::Duration::ZERO);
    if !entry.reported
        && (entry.polls > FENCE_STALL_POLL_THRESHOLD || elapsed > FENCE_STALL_ELAPSED)
    {
        entry.reported = true;
        Some((entry.polls, elapsed.as_secs()))
    } else {
        None
    }
}

/// Insert `(site, fence, error_hash)` into the error-dedupe slots;
/// returns true only for the first occurrence (and only while a slot is
/// free), mirroring the previous capped `Vec<String>` dedupe.
fn fence_poll_error_fresh(
    slots: &mut [FencePollErrorSlot],
    site: u8,
    fence: u64,
    error_hash: u64,
) -> bool {
    if slots
        .iter()
        .any(|slot| slot.matches(site, fence, error_hash))
    {
        return false;
    }
    match slots.iter().position(|slot| !slot.occupied) {
        Some(index) => {
            slots[index] = FencePollErrorSlot {
                site,
                occupied: true,
                fence,
                error_hash,
            };
            true
        }
        None => false,
    }
}

/// Record one fence poll that drained at least one ready event (`ready_any`)
/// or none, keyed by small integers `(site, fence)`. A none streak emits
/// one `[fence-stall]` line per streak once it exceeds the poll or elapsed
/// threshold above. Returns true only on the poll that reports. No-ops
/// (returning false) while the watchdog gate is off.
pub(super) fn note_fence_poll_outcome_keyed(site: u8, fence: u64, ready_any: bool) -> bool {
    if !fence_poll_diag_enabled() {
        return false;
    }
    let report = {
        let mut slots = match FENCE_STALL_SLOTS.try_lock() {
            Ok(slots) => slots,
            Err(_) => return false,
        };
        fence_stall_observe_slots(
            &mut *slots,
            site,
            fence,
            ready_any,
            std::time::Instant::now(),
        )
    };
    if let Some((polls, elapsed_secs)) = report {
        eprintln!(
            "[fence-stall] {} polls={polls} elapsed_secs={elapsed_secs}",
            fence_poll_site_label(site, fence)
        );
        return true;
    }
    false
}

/// Report a failed `poll_ready_fence_events` once per distinct `(site,
/// fence)` key and error kind (up to the cap), and count the poll as
/// not-ready for stall purposes. The caller keeps its previous behaviour
/// of treating the poll as empty.
pub(super) fn note_fence_poll_error_keyed(
    site: u8,
    fence: u64,
    error: &crate::graphics::GraphicsError,
) {
    if !fence_poll_diag_enabled() {
        return;
    }
    let fresh = {
        let mut seen = match FENCE_POLL_ERROR_SLOTS.try_lock() {
            Ok(seen) => seen,
            Err(_) => return,
        };
        fence_poll_error_fresh(&mut *seen, site, fence, graphics_error_hash(error))
    };
    if fresh {
        eprintln!(
            "[fence-poll-error] {} error={error:?}",
            fence_poll_site_label(site, fence)
        );
    }
    note_fence_poll_outcome_keyed(site, fence, false);
}

fn legacy_poll_key(key: &str) -> (u8, u64) {
    if key == "events-poll" {
        (FENCE_POLL_SITE_EVENTS, 0)
    } else {
        (FENCE_POLL_SITE_LEGACY, fnv1a_64(key.as_bytes()))
    }
}

/// Record one fence poll by legacy string key. Compatibility shim for the
/// not-yet-migrated `d3d12_device/command_method.rs` call sites, which
/// still `format!` their key before calling; new call sites should use
/// [`note_fence_poll_outcome_keyed`] with a `FENCE_POLL_SITE_*` tag and a
/// queue/fence handle so no String is built per poll.
pub(super) fn note_fence_poll_outcome(key: &str, ready_any: bool) -> bool {
    if !fence_poll_diag_enabled() {
        return false;
    }
    let (site, fence) = legacy_poll_key(key);
    note_fence_poll_outcome_keyed(site, fence, ready_any)
}

/// Legacy-`&str` counterpart of [`note_fence_poll_error_keyed`]; see
/// [`note_fence_poll_outcome`] for why this shim exists.
pub(super) fn note_fence_poll_error(key: &str, error: &crate::graphics::GraphicsError) {
    if !fence_poll_diag_enabled() {
        return;
    }
    let (site, fence) = legacy_poll_key(key);
    note_fence_poll_error_keyed(site, fence, error)
}

pub(super) fn poll_graphics_fence_events(state: &ServicesState) {
    // Fast path: with no fence-event registration, no queue-completion
    // registration and no held queue signal, the poll below can only
    // return an empty ready list (see `GraphicsContext::
    // has_pending_fence_work`). Busy-polling guests reach this function
    // several times per zero-timeout wait (the `resume_wait` entry check
    // and `wait_for_objects`), so skipping the poll's per-queue drains,
    // clock reads and Vec allocations there is the difference between a
    // poll costing two graphics-lock holds with allocation and one
    // costing a predicate scan. The stall diagnostic still counts the
    // poll as not-ready, exactly as the empty poll result did.
    {
        let graphics = state.graphics.lock().expect("guest graphics state");
        if !graphics.has_pending_fence_work() {
            drop(graphics);
            note_fence_poll_outcome_keyed(FENCE_POLL_SITE_EVENTS, 0, false);
            return;
        }
    }
    let (polled, pending) = {
        let mut graphics = state.graphics.lock().expect("guest graphics state");
        let polled = graphics.poll_ready_fence_events();
        // Sampled under the same lock: only a poll that found nothing can
        // be a stall, and the pending registrations are what name it.
        let pending = match &polled {
            Ok(ready) if ready.is_empty() => graphics.pending_fence_event_summary(),
            _ => Vec::new(),
        };
        (polled, pending)
    };
    let ready = match polled {
        Ok(ready) => {
            if note_fence_poll_outcome_keyed(FENCE_POLL_SITE_EVENTS, 0, !ready.is_empty())
                && !pending.is_empty()
            {
                let detail = pending
                    .iter()
                    .map(|(fence, requested, completed, event)| {
                        format!("fence={fence:#x} requested={requested} completed={completed} event={event:#x}")
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                eprintln!("[fence-stall-pending] {detail}");
            }
            ready
        }
        Err(error) => {
            note_fence_poll_error_keyed(FENCE_POLL_SITE_EVENTS, 0, &error);
            Vec::new()
        }
    };
    for handle in ready {
        signal_event_handle(state, handle);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_mutex_ex_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    name: u64,
    flags: u64,
    access: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let flags = flags as u32;
    let access = access as u32;
    if std::env::var_os("XENORA_MUTEX_TRACE").is_some() {
        eprintln!(
            "[mutex-ex] attributes={attributes:#x} name={name:#x} flags={flags:#x} access={access:#x} wide={wide}"
        );
    }
    validate_security_attributes(memory, attributes)?;
    if access & !MUTEX_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if flags & !CREATE_MUTEX_INITIAL_OWNER != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    insert_mutex(
        state,
        memory,
        teb,
        flags & CREATE_MUTEX_INITIAL_OWNER != 0,
        access,
        name,
        wide,
    )
}

pub(super) fn release_mutex_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    let objects = state.objects.lock().expect("guest object state");
    let Some(GuestObject::Waitable {
        state: waitable, ..
    }) = objects.handles.get(&handle)
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    let waitable_object = Arc::clone(waitable);
    let mut waitable = waitable.lock().expect("guest waitable state");
    let Waitable::Mutex {
        owner, recursion, ..
    } = &mut *waitable
    else {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    };
    if *owner != Some(teb) {
        return state.fail(teb, ERROR_NOT_OWNER, 0);
    }
    *recursion = (*recursion).saturating_sub(1);
    if *recursion == 0 {
        *owner = None;
        // Under the mutex lock: the release is what a blocked waiter on this
        // object is waiting for.
        notify_object_wake(&waitable_object);
        wake_object_waiters(state);
    }
    Ok(1)
}

pub(super) fn create_mutex_typed(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    teb: u64,
    attributes: u64,
    initial_owner: u64,
    name: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    validate_security_attributes(memory, attributes)?;
    insert_mutex(
        state,
        memory,
        teb,
        initial_owner as u32 != 0,
        MUTEX_ALL_ACCESS,
        name,
        wide,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::MockClock;

    #[test]
    fn semaphore_names_follow_process_and_live_handles() {
        let parent = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let child = parent.child_for_spawn();
        assert!(Arc::ptr_eq(&parent.objects, &child.objects));
        let name = "SharedTable";
        let object = Arc::new(Mutex::new(Waitable::Semaphore {
            count: 1,
            maximum: 1,
            name: Some(SemaphoreName {
                owner: Arc::downgrade(&parent),
                text: name.into(),
            }),
        }));
        let mut objects = parent.objects.lock().unwrap();
        let handle =
            insert_waitable_handle(&mut objects, &parent, 0, object.clone(), SYNCHRONIZE).unwrap();
        assert!(find_semaphore(&objects, &parent, name).is_some());
        assert!(find_semaphore(&objects, &child, name).is_none());
        objects.handles.remove(&handle).unwrap();
        assert!(find_semaphore(&objects, &parent, name).is_none());
        // A retained pending wait can still see the old object.
        assert!(object.lock().unwrap().is_ready(0));
    }

    const TEST_TEB: u64 = 0xE000;
    const TEST_BASE: u64 = 0x1_0000;
    const TEST_ATTRS: u64 = 0x1_0100;
    const TEST_OUT: u64 = 0x1_0200;
    const TEST_NAME: u64 = 0x1_0300;
    const TEST_UNMAPPED: u64 = 0xDEAD_0000;

    fn test_state() -> (Arc<ServicesState>, GuestMemory) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                TEST_BASE,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        // Any readable record is accepted; its contents are ignored.
        memory.write_bytes(TEST_ATTRS, &[0xFF; 24]).unwrap();
        (state, memory)
    }

    fn poll(state: &Arc<ServicesState>, memory: &mut GuestMemory, handle: u64) -> u64 {
        u64::from(wait_for_single(state, memory, TEST_TEB, handle, 0, 0, false).unwrap())
    }

    #[test]
    fn security_attributes_accepted_when_readable_and_fault_when_not() {
        let (state, mut memory) = test_state();

        // A readable (even nonsensical) record is accepted everywhere a
        // `SECURITY_ATTRIBUTES` pointer is taken, and null still works.
        assert_ne!(
            create_semaphore_typed(&state, &memory, TEST_TEB, TEST_ATTRS, 0, 1, 0, true).unwrap(),
            0
        );
        assert_ne!(
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 1, 0, true).unwrap(),
            0
        );
        assert_ne!(
            create_semaphore_ex_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                0,
                1,
                0,
                true,
                0,
                SEMAPHORE_ALL_ACCESS as u64,
            )
            .unwrap(),
            0
        );
        // `CreateSemaphoreEx` reserves its flags: nonzero is invalid.
        assert_eq!(
            create_semaphore_ex_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                0,
                1,
                0,
                true,
                1,
                SEMAPHORE_ALL_ACCESS as u64,
            )
            .unwrap(),
            0
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_INVALID_PARAMETER);
        assert_ne!(
            create_mutex_typed(&state, &memory, TEST_TEB, TEST_ATTRS, 0, 0, true).unwrap(),
            0
        );
        assert_ne!(
            create_mutex_ex_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                0,
                0,
                MUTEX_ALL_ACCESS as u64,
                true,
            )
            .unwrap(),
            0
        );
        assert_ne!(
            create_named_event200(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                0,
                2,
                EVENT_ALL_ACCESS
            )
            .unwrap(),
            0
        );
        let wide: Vec<u8> = "AttrsEvent"
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        memory.write_bytes(TEST_NAME, &wide).unwrap();
        assert_ne!(
            create_named_event200(
                &state,
                &memory,
                TEST_TEB,
                TEST_ATTRS,
                TEST_NAME,
                2,
                EVENT_ALL_ACCESS,
            )
            .unwrap(),
            0
        );

        // An unreadable record faults instead of creating the object, on
        // each memory-carrying create path, including a record that only
        // partly fits in the mapping.
        for result in [
            create_semaphore_typed(&state, &memory, TEST_TEB, TEST_UNMAPPED, 0, 1, 0, true),
            create_mutex_typed(&state, &memory, TEST_TEB, TEST_UNMAPPED, 0, 0, true),
            create_mutex_ex_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_UNMAPPED,
                0,
                0,
                MUTEX_ALL_ACCESS as u64,
                true,
            ),
            create_named_event200(
                &state,
                &memory,
                TEST_TEB,
                TEST_UNMAPPED,
                0,
                2,
                EVENT_ALL_ACCESS,
            ),
            create_semaphore_typed(
                &state,
                &memory,
                TEST_TEB,
                TEST_BASE + 0x1000 - 8,
                0,
                1,
                0,
                true,
            ),
        ] {
            assert!(
                matches!(result, Err(ExitReason::MemoryFault(_))),
                "{result:?}"
            );
        }
    }

    /// A release or insert is a one-off state change and must always be
    /// printed, however many waits the same handle accumulated first. The
    /// C->D phase handshake in a long boot polls D thousands of times, so a
    /// release sampled by the shared per-handle counter was invisible and the
    /// completed handshake read as "D was never posted".
    #[test]
    fn handle_trace_keeps_every_release_and_insert_past_the_wait_sample() {
        assert!(handle_trace_sampled("wait", 1));
        assert!(handle_trace_sampled("wait", 200));
        assert!(!handle_trace_sampled("wait", 201));
        assert!(!handle_trace_sampled("wait", 12_001));
        assert!(handle_trace_sampled("wait", 13_000));
        for n in [1, 201, 1_001, 12_001, 999_999] {
            assert!(
                handle_trace_sampled("release", n),
                "a release at sequence {n} was sampled out"
            );
            assert!(
                handle_trace_sampled("insert", n),
                "an insert at sequence {n} was sampled out"
            );
        }
    }

    #[test]
    fn release_semaphore_fails_whole_beyond_the_maximum() {
        let (state, mut memory) = test_state();
        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 1, 2, 0, true).unwrap();
        assert_ne!(semaphore, 0);
        memory.write_u32(TEST_OUT, 0xDEAD_BEEF).unwrap();

        // Posting more than the remaining headroom fails whole: the count
        // and the previous-count output are both left untouched.
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 2, TEST_OUT).unwrap(),
            0
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_TOO_MANY_POSTS);
        assert_eq!(memory.read_u32(TEST_OUT).unwrap(), 0xDEAD_BEEF);

        // A fitting release writes the previous count (still the original
        // one, proving the failed post changed nothing) before incrementing.
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, TEST_OUT).unwrap(),
            1
        );
        assert_eq!(memory.read_u32(TEST_OUT).unwrap(), 1);
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, TEST_OUT).unwrap(),
            0
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_TOO_MANY_POSTS);
        assert_eq!(memory.read_u32(TEST_OUT).unwrap(), 1);

        // The count reached the maximum exactly twice.
        assert_eq!(poll(&state, &mut memory, semaphore), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, semaphore), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, semaphore), WAIT_TIMEOUT);
    }

    #[test]
    fn force_semaphore_token_recovers_only_futex_semaphores_at_zero() {
        let (state, mut memory) = test_state();
        let arc_for = |handle: u64| {
            let objects = state.objects.lock().expect("guest object state");
            match objects.handles.get(&handle) {
                Some(GuestObject::Waitable { state, .. }) => Arc::clone(state),
                _other => panic!("expected waitable {handle:#x}"),
            }
        };
        // Futex-style semaphore at zero: one forced token, consumed once.
        let futex =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 32767, 0, true).unwrap();
        assert!(force_semaphore_token(&state, &arc_for(futex)));
        assert_eq!(poll(&state, &mut memory, futex), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, futex), WAIT_TIMEOUT);
        // Not forced twice in a row while a token is already posted.
        assert!(force_semaphore_token(&state, &arc_for(futex)));
        assert!(!force_semaphore_token(&state, &arc_for(futex)));
        assert_eq!(poll(&state, &mut memory, futex), WAIT_OBJECT_0);
        // Token-as-lock semaphore (maximum 1) is never forced.
        let token_lock =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 1, 0, true).unwrap();
        assert!(!force_semaphore_token(&state, &arc_for(token_lock)));
        assert_eq!(poll(&state, &mut memory, token_lock), WAIT_TIMEOUT);
    }

    #[test]
    fn signal_object_and_wait_fails_whole_at_the_semaphore_maximum() {
        let (state, mut memory) = test_state();
        let signal = create_semaphore_typed(&state, &memory, TEST_TEB, 0, 1, 1, 0, true).unwrap();
        let wait = create_event_typed(&state, TEST_TEB, 0, 0, 1, 0).unwrap();
        assert_ne!(signal, 0);
        assert_ne!(wait, 0);

        // Signaling a full semaphore posts nothing and does not wait: the
        // wait object stays signaled for a later poll.
        assert_eq!(
            signal_object_and_wait(&state, TEST_TEB, signal, wait, 0, 0).unwrap(),
            WAIT_FAILED as u32
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_TOO_MANY_POSTS);
        assert_eq!(poll(&state, &mut memory, signal), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, signal), WAIT_TIMEOUT);
        assert_eq!(poll(&state, &mut memory, wait), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, wait), WAIT_TIMEOUT);
    }

    #[test]
    fn set_before_wait_latches_and_auto_reset_consumes_once() {
        let (state, mut memory) = test_state();
        // Auto-reset, initially clear, signaled with no waiter parked: the
        // latch persists in the object itself and the next wait takes it.
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_ne!(event, 0);
        set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap();
        assert_eq!(poll(&state, &mut memory, event), WAIT_OBJECT_0);
        // Exactly one consumption: the signal is gone for the next waiter.
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
    }

    #[test]
    fn zero_timeout_poll_consumes_auto_reset_event() {
        let (state, mut memory) = test_state();
        // Created signaled; a zero-timeout poll is a real wait: it takes
        // the auto-reset signal instead of merely observing it.
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 1, 0).unwrap();
        assert_ne!(event, 0);
        assert_eq!(poll(&state, &mut memory, event), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
        // An unsignaled zero-timeout poll times out without inventing one.
        let clear = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_eq!(poll(&state, &mut memory, clear), WAIT_TIMEOUT);
    }

    #[test]
    fn zero_timeout_poll_on_empty_semaphore_times_out_without_consuming_later_post() {
        let (state, mut memory) = test_state();
        // The busy-poll shape: repeated zero-timeout polls of an empty
        // semaphore take the not-ready fast path and must neither invent
        // a unit nor disturb the count a later release posts.
        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 1, 0, true).unwrap();
        for _ in 0..3 {
            assert_eq!(poll(&state, &mut memory, semaphore), WAIT_TIMEOUT);
        }
        release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, 0).unwrap();
        assert_eq!(poll(&state, &mut memory, semaphore), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, semaphore), WAIT_TIMEOUT);
    }

    #[test]
    fn two_waiters_one_signal_exactly_one_consumes() {
        // Concurrent host threads race the predicate-plus-consume in
        // `try_satisfy` for a single auto-reset signal (and, in the second
        // loop, a single semaphore count). Exactly one waiter may win;
        // the loser must observe nothing ready, and the semaphore count
        // must land on zero, never negative.
        for _ in 0..50 {
            let event = Arc::new(Mutex::new(Waitable::Event {
                manual_reset: false,
                signaled: true,
                pending: 0,
                pulse_epoch: 0,
            }));
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let mut waiters = Vec::new();
            for teb in [TEST_TEB, TEST_TEB + 0x1000] {
                let event = Arc::clone(&event);
                let barrier = Arc::clone(&barrier);
                waiters.push(std::thread::spawn(move || {
                    barrier.wait();
                    try_satisfy(&[&event], false, teb)
                }));
            }
            let results: Vec<_> = waiters
                .into_iter()
                .map(|waiter| waiter.join().unwrap())
                .collect();
            assert_eq!(
                results
                    .iter()
                    .filter(|result| matches!(result, Some(Ok(WAIT_OBJECT_0))))
                    .count(),
                1,
                "{results:?}"
            );
            assert_eq!(results.iter().filter(|result| result.is_none()).count(), 1);
            assert!(!event.lock().unwrap().is_ready(TEST_TEB));
        }
        for _ in 0..50 {
            let semaphore = Arc::new(Mutex::new(Waitable::Semaphore {
                count: 1,
                maximum: 1,
                name: None,
            }));
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let mut waiters = Vec::new();
            for teb in [TEST_TEB, TEST_TEB + 0x1000] {
                let semaphore = Arc::clone(&semaphore);
                let barrier = Arc::clone(&barrier);
                waiters.push(std::thread::spawn(move || {
                    barrier.wait();
                    try_satisfy(&[&semaphore], false, teb)
                }));
            }
            let results: Vec<_> = waiters
                .into_iter()
                .map(|waiter| waiter.join().unwrap())
                .collect();
            assert_eq!(
                results
                    .iter()
                    .filter(|result| matches!(result, Some(Ok(WAIT_OBJECT_0))))
                    .count(),
                1,
                "{results:?}"
            );
            assert_eq!(results.iter().filter(|result| result.is_none()).count(), 1);
            assert!(matches!(
                &*semaphore.lock().unwrap(),
                Waitable::Semaphore { count: 0, .. }
            ));
        }
    }

    #[test]
    fn wait_all_failure_preserves_signals_and_reset_is_not_resurrected() {
        let (state, mut memory) = test_state();
        let manual = create_event_typed(&state, TEST_TEB, 0, 1, 1, 0).unwrap();
        let auto = create_event_typed(&state, TEST_TEB, 0, 0, 1, 0).unwrap();
        let blocker = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_ne!(manual, 0);
        assert_ne!(auto, 0);
        assert_ne!(blocker, 0);

        // Wait-all with one member unready consumes nothing: both signals
        // survive the failed wait intact (no partial take to roll back).
        assert_eq!(
            wait_for_objects(&state, TEST_TEB, &[manual, blocker], true, 0).unwrap(),
            WAIT_TIMEOUT
        );
        assert_eq!(poll(&state, &mut memory, manual), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, auto), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, auto), WAIT_TIMEOUT);

        // Re-signal the auto event, then reset the manual one. A wait-all
        // over the pair must still fail (manual not ready), must not
        // consume the auto signal, and must not resurrect the manual one
        // through an unconditional take (the give-back shape).
        set_or_reset_event_typed(&state, TEST_TEB, auto, true).unwrap();
        set_or_reset_event_typed(&state, TEST_TEB, manual, false).unwrap();
        assert_eq!(
            wait_for_objects(&state, TEST_TEB, &[manual, auto], true, 0).unwrap(),
            WAIT_TIMEOUT
        );
        assert_eq!(poll(&state, &mut memory, manual), WAIT_TIMEOUT);
        assert_eq!(poll(&state, &mut memory, auto), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, auto), WAIT_TIMEOUT);
    }

    #[test]
    fn duplicate_handle_in_wait_any_takes_lowest_index_once_but_wait_all_fails() {
        let (state, mut memory) = test_state();
        let manual = create_event_typed(&state, TEST_TEB, 0, 1, 1, 0).unwrap();
        let auto = create_event_typed(&state, TEST_TEB, 0, 0, 1, 0).unwrap();
        let blocker = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_ne!(manual, 0);
        assert_ne!(auto, 0);
        assert_ne!(blocker, 0);

        // Wait-any over a repeated handle is a valid wait on that object at
        // its lowest index; a manual-reset signal is not consumed by it.
        assert_eq!(
            wait_for_objects(&state, TEST_TEB, &[manual, manual], false, 0).unwrap(),
            WAIT_OBJECT_0
        );
        assert_eq!(poll(&state, &mut memory, manual), WAIT_OBJECT_0);

        // The lowest ready index wins and takes the auto-reset signal
        // exactly once, even though the handle appears twice after it.
        assert_eq!(
            wait_for_objects(&state, TEST_TEB, &[blocker, auto, auto], false, 0).unwrap(),
            WAIT_OBJECT_0 + 1
        );
        assert_eq!(poll(&state, &mut memory, auto), WAIT_TIMEOUT);

        // A repeated unsignaled handle times out rather than failing: the
        // duplicate is not an error in a wait-any.
        assert_eq!(
            wait_for_objects(&state, TEST_TEB, &[blocker, blocker], false, 0).unwrap(),
            WAIT_TIMEOUT
        );

        // The parked form carries the repeated object too: resuming takes
        // the lowest index and consumes the signal once.
        let parked = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_ne!(parked, 0);
        let parked_arc = waitable_arc(&state, parked);
        park_wait(
            &state,
            TEST_TEB + 0x1000,
            vec![Arc::clone(&parked_arc), parked_arc],
            false,
        );
        assert!(matches!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Err(ExitReason::GuestBlocked))
        ));
        set_or_reset_event_typed(&state, TEST_TEB, parked, true).unwrap();
        assert_eq!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Ok(WAIT_OBJECT_0))
        );
        assert_eq!(poll(&state, &mut memory, parked), WAIT_TIMEOUT);

        // The same repetition in a wait-all stays WAIT_FAILED with
        // ERROR_INVALID_PARAMETER and consumes nothing.
        set_or_reset_event_typed(&state, TEST_TEB, auto, true).unwrap();
        assert_eq!(
            wait_for_objects(&state, TEST_TEB, &[auto, auto], true, 0).unwrap(),
            WAIT_FAILED
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_INVALID_PARAMETER);
        assert_eq!(poll(&state, &mut memory, auto), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, auto), WAIT_TIMEOUT);
    }

    #[test]
    fn wait_all_racing_reset_does_not_resurrect_manual_event() {
        // The waiter thread cannot enter `try_satisfy`'s hold while this
        // thread holds the manual event's lock; clearing `signaled`
        // through that held guard is exactly a `ResetEvent` landing before
        // the waiter's predicate runs. The failed wait-all (the blocker is
        // never ready) must leave the event cleared.
        let manual = Arc::new(Mutex::new(Waitable::Event {
            manual_reset: true,
            signaled: true,
            pending: 0,
            pulse_epoch: 0,
        }));
        let blocker = Arc::new(Mutex::new(Waitable::Event {
            manual_reset: false,
            signaled: false,
            pending: 0,
            pulse_epoch: 0,
        }));
        let mut guard = manual.lock().unwrap();
        let waiter_manual = Arc::clone(&manual);
        let waiter_blocker = Arc::clone(&blocker);
        let waiter = std::thread::spawn(move || {
            try_satisfy(&[&waiter_manual, &waiter_blocker], true, TEST_TEB)
        });
        if let Waitable::Event { signaled, .. } = &mut *guard {
            *signaled = false;
        }
        drop(guard);
        assert_eq!(waiter.join().unwrap(), None);
        assert!(
            matches!(
                &*manual.lock().unwrap(),
                Waitable::Event {
                    signaled: false,
                    ..
                }
            ),
            "reset manual event was resurrected by the failed wait-all"
        );
        assert!(!blocker.lock().unwrap().is_ready(TEST_TEB));
    }

    fn waitable_arc(state: &Arc<ServicesState>, handle: u64) -> Arc<Mutex<Waitable>> {
        let objects = state.objects.lock().unwrap();
        match objects.handles.get(&handle) {
            Some(GuestObject::Waitable { state, .. }) => Arc::clone(state),
            _ => panic!("handle {handle:#x} is not a waitable"),
        }
    }

    /// Park `teb` on `waitables` exactly as `wait_for_resolved_objects`
    /// does: pulse epochs snapshotted at park time.
    fn park_wait(
        state: &Arc<ServicesState>,
        teb: u64,
        waitables: Vec<Arc<Mutex<Waitable>>>,
        all: bool,
    ) {
        let refs: Vec<&Arc<Mutex<Waitable>>> = waitables.iter().collect();
        let pulse_epochs = pulse_snapshot(&refs);
        state.threads.lock().unwrap().waits.insert(
            teb,
            Pending::Objects(PendingWait {
                objects: waitables,
                pulse_epochs,
                all,
                deadline: None,
            }),
        );
    }

    #[test]
    fn pulse_wakes_parked_waiter_and_leaves_event_nonsignaled() {
        let (state, mut memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waitable = waitable_arc(&state, event);
        park_wait(
            &state,
            TEST_TEB + 0x1000,
            vec![Arc::clone(&waitable)],
            false,
        );
        assert!(matches!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Err(ExitReason::GuestBlocked))
        ));
        assert_eq!(pulse_event_typed(&state, TEST_TEB, event).unwrap(), 1);
        assert!(matches!(
            &*waitable.lock().unwrap(),
            Waitable::Event {
                signaled: false,
                pulse_epoch: 1,
                ..
            }
        ));
        assert_eq!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Ok(WAIT_OBJECT_0))
        );
        // The parked wait is consumed; the pulse left no signal behind.
        assert!(resume_wait(&state, TEST_TEB + 0x1000).is_none());
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
        assert!(!waitable.lock().unwrap().is_ready(TEST_TEB));
    }

    #[test]
    fn zero_count_positive_word_release_bumps_the_wake_generation() {
        let (state, mut memory) = test_state();
        // Count 0: every token is gone, the shape left by the futex
        // manager's packed acquire consuming the last permit.
        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 1, 0, true).unwrap();
        let waitable = waitable_arc(&state, semaphore);
        let waiter = TEST_TEB + 0x1000;
        park_wait(&state, waiter, vec![Arc::clone(&waitable)], false);
        assert!(matches!(
            resume_wait(&state, waiter),
            Some(Err(ExitReason::GuestBlocked))
        ));
        let before = state.hooks.wake_generation();
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, 0).unwrap(),
            1
        );
        assert!(
            state.hooks.wake_generation() > before,
            "a semaphore release must bump the scheduler wake generation"
        );
        assert_eq!(resume_wait(&state, waiter), Some(Ok(WAIT_OBJECT_0)));
    }

    #[test]
    fn bounded_futex_recheck_does_not_fabricate_a_semaphore_completion() {
        let (state, memory) = test_state();
        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 1, 0, true).unwrap();
        let waitable = waitable_arc(&state, semaphore);
        let waiter = TEST_TEB + 0x1000;
        park_wait(&state, waiter, vec![Arc::clone(&waitable)], false);
        assert!(matches!(
            resume_wait(&state, waiter),
            Some(Err(ExitReason::GuestBlocked))
        ));
        // The scheduler's bounded recheck marks the TEB exactly like a word
        // wake. A word change is not a signal: the title's wait wrapper
        // unregisters its futex slot unconditionally after the wait, so a
        // fabricated return without a consumed count would free a slot the
        // futex word may still name. The wait must stay parked.
        state.note_word_woken(waiter);
        assert!(matches!(
            resume_wait(&state, waiter),
            Some(Err(ExitReason::GuestBlocked))
        ));
        match &*waitable.lock().unwrap() {
            Waitable::Semaphore { count, .. } => assert_eq!(*count, 0),
            _ => panic!("expected a semaphore"),
        }
    }

    #[test]
    fn word_wake_does_not_free_a_futex_slot_the_word_still_names() {
        // Models the title's slot protocol (PE 0x140006180/0x1455aa3b0/
        // 0x144e7f340/0x144e7f370): a waiter registers on slot `s` of the
        // futex word, parks on the slot semaphore, and unregisters on
        // return. If Xenora completes the park from a word change alone,
        // the slot is freed while the word still names it; the next
        // register on `s` must then fail (0x1455aa3b0 returns false for a
        // free slot) forever. Here the slot's refcount is the semaphore:
        // a fabricated completion leaves no token, so the slot cannot be
        // re-registered.
        let (state, mut memory) = test_state();
        let slot = create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 1, 0, true).unwrap();
        let slot_state = waitable_arc(&state, slot);
        let waiter = TEST_TEB + 0x1000;
        park_wait(&state, waiter, vec![Arc::clone(&slot_state)], false);
        assert!(matches!(
            resume_wait(&state, waiter),
            Some(Err(ExitReason::GuestBlocked))
        ));
        // A word change (another waiter arriving, or the wake helper
        // detaching the slot) is not a posted permit.
        state.note_word_woken(waiter);
        assert!(
            matches!(
                resume_wait(&state, waiter),
                Some(Err(ExitReason::GuestBlocked))
            ),
            "the parked wait must not complete without a semaphore token"
        );
        // The genuine producer still posts, and that completes the wait
        // by consuming the count (the slot refcount stays balanced).
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, slot, 1, 0).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, waiter), Some(Ok(WAIT_OBJECT_0)));
        match &*slot_state.lock().unwrap() {
            Waitable::Semaphore { count, .. } => assert_eq!(*count, 0),
            _ => panic!("expected a semaphore"),
        }
    }

    /// The boundary of the word-wake rule: a word change is a recheck hint
    /// that may complete an event wait (the guest re-reads the latch and
    /// re-parks harmlessly), but a semaphore wait is a counting permit and
    /// completes only when a real post transfers one.
    #[test]
    fn word_wake_hint_completes_an_event_but_never_a_semaphore_permit() {
        let (state, mut memory) = test_state();

        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let event_state = waitable_arc(&state, event);
        let event_waiter = TEST_TEB + 0x1000;
        park_wait(&state, event_waiter, vec![Arc::clone(&event_state)], false);
        assert!(matches!(
            resume_wait(&state, event_waiter),
            Some(Err(ExitReason::GuestBlocked))
        ));
        state.note_word_woken(event_waiter);
        assert_eq!(
            resume_wait(&state, event_waiter),
            Some(Ok(WAIT_OBJECT_0)),
            "an event wait may use the word wake as a recheck hint"
        );

        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 1, 0, true).unwrap();
        let semaphore_state = waitable_arc(&state, semaphore);
        let semaphore_waiter = TEST_TEB + 0x2000;
        park_wait(
            &state,
            semaphore_waiter,
            vec![Arc::clone(&semaphore_state)],
            false,
        );
        assert!(matches!(
            resume_wait(&state, semaphore_waiter),
            Some(Err(ExitReason::GuestBlocked))
        ));
        // The futex-manager shape: a word change with no permit behind it.
        state.note_word_woken(semaphore_waiter);
        assert!(
            matches!(
                resume_wait(&state, semaphore_waiter),
                Some(Err(ExitReason::GuestBlocked))
            ),
            "a word wake must not stand in for a semaphore permit"
        );
        match &*semaphore_state.lock().unwrap() {
            Waitable::Semaphore { count, .. } => assert_eq!(*count, 0),
            _ => panic!("expected a semaphore"),
        }
        // A real post is the only thing that completes it, and the permit is
        // consumed by the waiter.
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, 0).unwrap(),
            1
        );
        assert_eq!(
            resume_wait(&state, semaphore_waiter),
            Some(Ok(WAIT_OBJECT_0))
        );
        match &*semaphore_state.lock().unwrap() {
            Waitable::Semaphore { count, .. } => assert_eq!(*count, 0),
            _ => panic!("expected a semaphore"),
        }
    }

    #[test]
    fn stale_word_wake_from_a_multi_object_wait_does_not_complete_a_later_wait() {
        let (state, _memory) = test_state();
        let teb = TEST_TEB + 0x1000;
        let first = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let second = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        // Park a multi-object wait and note a word wake. That hint is never
        // used to complete a multi-object park, so it must not survive it.
        park_wait(
            &state,
            teb,
            vec![waitable_arc(&state, first), waitable_arc(&state, second)],
            false,
        );
        state.note_word_woken(teb);
        assert!(matches!(
            resume_wait(&state, teb),
            Some(Err(ExitReason::GuestBlocked))
        ));
        // The same TEB now parks on one event. Nothing signaled it, so the
        // stale hint must not complete this wait.
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        park_wait(&state, teb, vec![waitable_arc(&state, event)], false);
        assert!(
            matches!(resume_wait(&state, teb), Some(Err(ExitReason::GuestBlocked))),
            "a word wake noted for an earlier multi-object wait completed a later wait"
        );
    }

    #[test]
    fn pulse_with_no_waiters_does_not_latch_for_a_later_waiter() {
        let (state, mut memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_eq!(pulse_event_typed(&state, TEST_TEB, event).unwrap(), 1);
        // No waiter was parked: the next wait blocks (times out at 0).
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
        let waitable = waitable_arc(&state, event);
        park_wait(&state, TEST_TEB + 0x1000, vec![waitable], false);
        assert!(
            matches!(
                resume_wait(&state, TEST_TEB + 0x1000),
                Some(Err(ExitReason::GuestBlocked))
            ),
            "a waiter parked after the pulse must not be readied by it"
        );
        // A fresh pulse while parked does wake it.
        assert_eq!(pulse_event_typed(&state, TEST_TEB, event).unwrap(), 1);
        assert_eq!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Ok(WAIT_OBJECT_0))
        );
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
    }

    #[test]
    fn pulse_wakes_all_current_waiters() {
        let (state, mut memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waitable = waitable_arc(&state, event);
        park_wait(
            &state,
            TEST_TEB + 0x1000,
            vec![Arc::clone(&waitable)],
            false,
        );
        park_wait(
            &state,
            TEST_TEB + 0x2000,
            vec![Arc::clone(&waitable)],
            false,
        );
        assert_eq!(pulse_event_typed(&state, TEST_TEB, event).unwrap(), 1);
        // One pulse readies every waiter parked at the time: neither
        // consumption clears the epoch for the other waiter.
        assert_eq!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Ok(WAIT_OBJECT_0))
        );
        assert_eq!(
            resume_wait(&state, TEST_TEB + 0x2000),
            Some(Ok(WAIT_OBJECT_0))
        );
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
    }

    #[test]
    fn pulse_snapshot_one_cut_shared_by_duplicate_handles() {
        // A duplicated handle shares the single epoch read for its
        // waitable: one pulse while parked on the duplicate wait-any
        // satisfies it once at the lowest index and latches nothing.
        let (state, mut memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waitable = waitable_arc(&state, event);
        park_wait(
            &state,
            TEST_TEB + 0x1000,
            vec![Arc::clone(&waitable), waitable],
            false,
        );
        assert_eq!(pulse_event_typed(&state, TEST_TEB, event).unwrap(), 1);
        assert_eq!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Ok(WAIT_OBJECT_0))
        );
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
    }

    #[test]
    fn wait_all_pulse_satisfies_its_member_for_a_parked_waiter() {
        let (state, mut memory) = test_state();
        let pulsed = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let other = create_event_typed(&state, TEST_TEB, 0, 1, 1, 0).unwrap();
        park_wait(
            &state,
            TEST_TEB + 0x1000,
            vec![waitable_arc(&state, pulsed), waitable_arc(&state, other)],
            true,
        );
        // The manual member is ready but the pulsed member is not.
        assert!(matches!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Err(ExitReason::GuestBlocked))
        ));
        assert_eq!(pulse_event_typed(&state, TEST_TEB, pulsed).unwrap(), 1);
        assert_eq!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Ok(WAIT_OBJECT_0))
        );
        // The pulse touched only its own epoch: the pulsed event stays
        // nonsignaled, the manual member keeps its signal.
        assert_eq!(poll(&state, &mut memory, pulsed), WAIT_TIMEOUT);
        assert_eq!(poll(&state, &mut memory, other), WAIT_OBJECT_0);
    }

    #[test]
    fn pulse_event_validates_handle_and_modify_state() {
        let (state, _memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let semaphore =
            create_semaphore_typed(&state, &GuestMemory::new(), TEST_TEB, 0, 0, 1, 0, true)
                .unwrap();
        assert_eq!(pulse_event_typed(&state, TEST_TEB, semaphore).unwrap(), 0);
        assert_eq!(state.last_error(TEST_TEB), ERROR_INVALID_HANDLE);
        assert_eq!(pulse_event_typed(&state, TEST_TEB, 0x9999).unwrap(), 0);
        assert_eq!(state.last_error(TEST_TEB), ERROR_INVALID_HANDLE);
        // A handle without EVENT_MODIFY_STATE is refused and the epoch
        // does not advance: a waiter parked on it stays blocked.
        let restricted =
            create_event_ex_typed(&state, TEST_TEB, 0, 0, 0, SYNCHRONIZE as u64).unwrap();
        assert_ne!(restricted, 0);
        park_wait(
            &state,
            TEST_TEB + 0x1000,
            vec![waitable_arc(&state, restricted)],
            false,
        );
        assert_eq!(pulse_event_typed(&state, TEST_TEB, restricted).unwrap(), 0);
        assert_eq!(state.last_error(TEST_TEB), ERROR_ACCESS_DENIED);
        assert!(matches!(
            resume_wait(&state, TEST_TEB + 0x1000),
            Some(Err(ExitReason::GuestBlocked))
        ));
        assert_eq!(pulse_event_typed(&state, TEST_TEB, event).unwrap(), 1);
    }

    fn attach_main(state: &Arc<ServicesState>, memory: &GuestMemory) {
        let main = crate::cpu::CpuState {
            gs_base: TEST_TEB,
            ..crate::cpu::CpuState::default()
        };
        state.attach_scheduler(&main, memory).unwrap();
    }

    fn mutex_owner_recursion(waitable: &Arc<Mutex<Waitable>>) -> (Option<u64>, u32, bool) {
        match &*waitable.lock().unwrap() {
            Waitable::Mutex {
                owner,
                recursion,
                abandoned,
                ..
            } => (*owner, *recursion, *abandoned),
            _ => panic!("expected mutex"),
        }
    }

    #[test]
    fn mutex_recursive_acquire_partial_release_then_wakes_one_waiter() {
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let other_teb = TEST_TEB + 0x1000;
        // Created with TEST_TEB as initial owner (recursion 1).
        let mutex = create_mutex_typed(&state, &memory, TEST_TEB, 0, 1, 0, true).unwrap();
        let waitable = waitable_arc(&state, mutex);
        // Recursive acquire by the owner never parks: recursion rises to 2.
        assert_eq!(poll(&state, &mut memory, mutex), WAIT_OBJECT_0);
        assert_eq!(mutex_owner_recursion(&waitable), (Some(TEST_TEB), 2, false));
        assert_eq!(poll(&state, &mut memory, mutex), WAIT_OBJECT_0);
        assert_eq!(mutex_owner_recursion(&waitable), (Some(TEST_TEB), 3, false));
        // Another thread cannot take it while any recursion entry is held.
        assert_eq!(
            wait_for_single(&state, &mut memory, other_teb, mutex, 0, 0, false).unwrap(),
            WAIT_TIMEOUT as u32
        );
        // Partial releases preserve ownership/recursion and fire no wake.
        let generation = state.hooks.wake_generation();
        assert_eq!(release_mutex_typed(&state, TEST_TEB, mutex).unwrap(), 1);
        assert_eq!(release_mutex_typed(&state, TEST_TEB, mutex).unwrap(), 1);
        assert_eq!(state.hooks.wake_generation(), generation);
        assert_eq!(mutex_owner_recursion(&waitable), (Some(TEST_TEB), 1, false));
        // The final release frees the mutex and bumps the wake generation
        // (central signal() bumps it; wake_object_waiters pairs both).
        assert_eq!(release_mutex_typed(&state, TEST_TEB, mutex).unwrap(), 1);
        assert!(state.hooks.wake_generation() > generation);
        assert_eq!(mutex_owner_recursion(&waitable), (None, 0, false));
        // Exactly one waiter proceeds: the other thread takes it...
        assert_eq!(
            wait_for_single(&state, &mut memory, other_teb, mutex, 0, 0, false).unwrap(),
            WAIT_OBJECT_0 as u32
        );
        assert_eq!(
            mutex_owner_recursion(&waitable),
            (Some(other_teb), 1, false)
        );
        // ...and the former owner is now refused.
        assert_eq!(poll(&state, &mut memory, mutex), WAIT_TIMEOUT);
        state.detach_scheduler(&mut memory, None);
    }

    /// A park resolves its handles under the object table and then takes the
    /// thread table (resume, snapshot, insert). It must not keep the object
    /// table across that second lock: every other wait in the process needs
    /// it, and the futex-manager slot semaphores have ~17 waiters each.
    /// Choreography: this thread holds the thread table, the waiter blocks on
    /// it inside the park, and the object table must stay available while it
    /// waits. Fails on the previous shape (object table held while gated),
    /// passes once the park drops it after resolving the handles.
    #[test]
    fn multi_waiter_park_does_not_hold_the_object_table() {
        let (state, memory) = test_state();
        attach_main(&state, &memory);
        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 32767, 0, true).unwrap();
        let waitable = waitable_arc(&state, semaphore);
        // Older waiters on the same slot semaphore: the contention shape.
        for index in 1..=3 {
            park_wait(
                &state,
                TEST_TEB + index * 0x1000,
                vec![Arc::clone(&waitable)],
                false,
            );
        }
        let waiter_teb = TEST_TEB + 0x4000;
        let threads_guard = state.threads.lock().unwrap();
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiter_started = Arc::clone(&started);
        let waiter_state = Arc::clone(&state);
        let waiter = std::thread::spawn(move || {
            waiter_started.store(true, std::sync::atomic::Ordering::SeqCst);
            wait_for_objects(&waiter_state, waiter_teb, &[semaphore], false, INFINITE)
        });
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::yield_now();
        }
        // Time for the waiter to reach the thread-table gate. While it waits
        // there, the object table must be available to everyone else.
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            state.objects.try_lock().is_ok(),
            "the object table is held while a park waits for the thread table"
        );
        drop(threads_guard);
        assert!(matches!(
            waiter.join().unwrap(),
            Err(ExitReason::GuestBlocked)
        ));
    }

    /// The one-object fast path must decide and consume exactly like the
    /// general path: same result, same resulting object state, across every
    /// waitable kind and the reservation/pulse combinations that change the
    /// decision.
    #[test]
    fn single_object_fast_path_matches_the_general_path() {
        fn case(build: impl Fn() -> Waitable, snapshot: Option<u64>, reserved: bool) {
            let fast = Arc::new(Mutex::new(build()));
            let general = Arc::new(Mutex::new(build()));
            let fast_result = try_satisfy_one(&fast, snapshot, TEST_TEB, reserved);
            let epochs = snapshot.map(|epoch| vec![epoch]);
            let reservations = reserved.then(|| vec![true]);
            let general_result = try_satisfy_pulsed(
                &[&general],
                epochs.as_deref(),
                false,
                TEST_TEB,
                reservations.as_deref(),
            );
            assert_eq!(fast_result, general_result);
            assert_eq!(
                fast.lock().unwrap().describe(),
                general.lock().unwrap().describe()
            );
        }
        let event = |manual_reset, signaled, pending, pulse_epoch| {
            move || Waitable::Event {
                manual_reset,
                signaled,
                pending,
                pulse_epoch,
            }
        };
        for reserved in [false, true] {
            case(event(false, true, 0, 0), None, reserved);
            case(event(false, false, 2, 0), None, reserved);
            case(event(true, true, 0, 0), None, reserved);
            // A pulse after the snapshot readies without consuming.
            case(event(false, false, 0, 1), Some(0), reserved);
            // A pulse at or below the snapshot is already seen.
            case(event(false, false, 0, 1), Some(1), reserved);
        }
        case(
            || Waitable::Semaphore {
                count: 2,
                maximum: 32767,
                name: None,
            },
            None,
            false,
        );
        for owner in [None, Some(TEST_TEB), Some(TEST_TEB + 0x1000)] {
            for abandoned in [false, true] {
                case(
                    move || Waitable::Mutex {
                        owner,
                        recursion: u32::from(owner.is_some()),
                        abandoned,
                        name: None,
                    },
                    None,
                    false,
                );
            }
        }
        for exit_code in [None, Some(7)] {
            case(move || Waitable::Thread { id: 3, exit_code }, None, false);
        }
    }

    /// One semaphore permit releases exactly one parked waiter, oldest
    /// first, and leaves nothing half-resumed: the remaining waiters stay
    /// parked and a fresh poll times out.
    #[test]
    fn one_semaphore_permit_releases_exactly_one_parked_waiter() {
        let (state, mut memory) = test_state();
        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 32767, 0, true).unwrap();
        let waitable = waitable_arc(&state, semaphore);
        let waiters: Vec<u64> = (1..=4).map(|index| TEST_TEB + index * 0x1000).collect();
        for &waiter in &waiters {
            park_wait(&state, waiter, vec![Arc::clone(&waitable)], false);
        }
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, 0).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, waiters[0]), Some(Ok(WAIT_OBJECT_0)));
        for &waiter in &waiters[1..] {
            assert!(matches!(
                resume_wait(&state, waiter),
                Some(Err(ExitReason::GuestBlocked))
            ));
        }
        // The one permit is gone and no waiter took it twice.
        assert_eq!(poll(&state, &mut memory, semaphore), WAIT_TIMEOUT);
    }

    #[test]
    fn mutex_release_by_non_owner_fails_without_waking_waiter() {
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let owner_teb = TEST_TEB;
        let waiter_teb = TEST_TEB + 0x1000;
        let intruder_teb = TEST_TEB + 0x2000;
        let mutex = create_mutex_typed(&state, &memory, owner_teb, 0, 1, 0, true).unwrap();
        let waitable = waitable_arc(&state, mutex);
        // Park the waiter exactly as an INFINITE wait does.
        park_wait(&state, waiter_teb, vec![Arc::clone(&waitable)], false);
        assert!(matches!(
            resume_wait(&state, waiter_teb),
            Some(Err(ExitReason::GuestBlocked))
        ));
        // Non-owner releases (parked waiter and a third thread) fail with
        // ERROR_NOT_OWNER, change nothing, and fire no wake.
        for teb in [waiter_teb, intruder_teb] {
            let generation = state.hooks.wake_generation();
            assert_eq!(release_mutex_typed(&state, teb, mutex).unwrap(), 0);
            assert_eq!(state.last_error(teb), ERROR_NOT_OWNER);
            assert_eq!(state.hooks.wake_generation(), generation);
            assert_eq!(
                mutex_owner_recursion(&waitable),
                (Some(owner_teb), 1, false)
            );
            assert!(matches!(
                resume_wait(&state, waiter_teb),
                Some(Err(ExitReason::GuestBlocked))
            ));
        }
        // The owner's release wakes the waiter, which re-checks under the
        // lock and takes ownership exactly once.
        let generation = state.hooks.wake_generation();
        assert_eq!(release_mutex_typed(&state, owner_teb, mutex).unwrap(), 1);
        assert!(state.hooks.wake_generation() > generation);
        assert_eq!(resume_wait(&state, waiter_teb), Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(
            mutex_owner_recursion(&waitable),
            (Some(waiter_teb), 1, false)
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn abandoned_mutex_wakes_waiter_with_abandoned_result() {
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let waiter_teb = TEST_TEB + 0x1000;
        let mutex = create_mutex_typed(&state, &memory, TEST_TEB, 0, 1, 0, true).unwrap();
        let waitable = waitable_arc(&state, mutex);
        park_wait(&state, waiter_teb, vec![Arc::clone(&waitable)], false);
        // Owner ends without releasing: abandonment itself wakes waiters.
        let generation = state.hooks.wake_generation();
        state.abandon_mutexes(TEST_TEB);
        assert!(state.hooks.wake_generation() > generation);
        assert_eq!(mutex_owner_recursion(&waitable), (None, 0, true));
        // The woken waiter consumes as abandoned and becomes the owner
        // with recursion 1; the abandoned flag is taken.
        assert_eq!(resume_wait(&state, waiter_teb), Some(Ok(WAIT_ABANDONED_0)));
        assert_eq!(
            mutex_owner_recursion(&waitable),
            (Some(waiter_teb), 1, false)
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn legacy_create_event_a_unifies_onto_named_path() {
        let (state, mut memory) = test_state();
        // Narrow (ANSI) name, as CreateEventA passes it.
        memory.write_bytes(TEST_NAME, b"LegacyEvt\0").unwrap();
        let first =
            create_event_typed_mem(&state, &memory, TEST_TEB, 0, 1, 1, TEST_NAME, false).unwrap();
        assert_ne!(first, 0);
        assert_eq!(state.last_error(TEST_TEB), 0);
        // A second create of the same name opens the same object.
        let second =
            create_event_typed_mem(&state, &memory, TEST_TEB, 0, 0, 0, TEST_NAME, false).unwrap();
        assert_ne!(second, 0);
        assert_ne!(second, first);
        assert_eq!(state.last_error(TEST_TEB), ERROR_ALREADY_EXISTS);
        assert!(Arc::ptr_eq(
            &waitable_arc(&state, first),
            &waitable_arc(&state, second)
        ));
        // Manual-reset + initially signaled from the first create: both
        // handles observe the latched signal, and it is not consumed.
        assert_eq!(poll(&state, &mut memory, first), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, first), WAIT_OBJECT_0);
        // The Ex form joins the same named object.
        let third = create_event_ex_typed_mem(
            &state,
            &memory,
            TEST_TEB,
            0,
            TEST_NAME,
            0,
            EVENT_ALL_ACCESS as u64,
            false,
        )
        .unwrap();
        assert!(Arc::ptr_eq(
            &waitable_arc(&state, first),
            &waitable_arc(&state, third)
        ));
        // An unreadable name is refused, not created.
        assert_eq!(
            create_event_typed_mem(&state, &memory, TEST_TEB, 0, 0, 0, TEST_UNMAPPED, false,)
                .unwrap(),
            0
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_NOT_SUPPORTED);
    }

    #[test]
    fn parent_parked_on_event_resumes_when_child_signals() {
        // Codex case 2: the parent parks INFINITE on an event; the child
        // (another TEB) signals it; the parent's resume consumes exactly
        // that signal.
        let (state, mut memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let parent_teb = TEST_TEB;
        let child_teb = TEST_TEB + 0x1000;
        park_wait(&state, parent_teb, vec![waitable_arc(&state, event)], false);
        assert!(matches!(
            resume_wait(&state, parent_teb),
            Some(Err(ExitReason::GuestBlocked))
        ));
        assert_eq!(
            set_or_reset_event_typed(&state, child_teb, event, true).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, parent_teb), Some(Ok(WAIT_OBJECT_0)));
        // Auto-reset: the consumption took the signal with it.
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
        assert!(resume_wait(&state, parent_teb).is_none());
    }

    #[test]
    fn two_parked_waiters_one_auto_reset_signal_exactly_one_resumes() {
        // Codex case 4 at the parked-wait level: one SetEvent releases
        // exactly one of two parked waiters; the loser stays parked
        // until a second signal.
        let (state, _memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waitable = waitable_arc(&state, event);
        for teb in [TEST_TEB + 0x1000, TEST_TEB + 0x2000] {
            park_wait(&state, teb, vec![Arc::clone(&waitable)], false);
        }
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        let first = resume_wait(&state, TEST_TEB + 0x1000);
        let second = resume_wait(&state, TEST_TEB + 0x2000);
        let consumed = [first, second]
            .iter()
            .filter(|result| matches!(result, Some(Ok(WAIT_OBJECT_0))))
            .count();
        assert_eq!(consumed, 1, "{first:?} {second:?}");
        // Whichever lost is still parked (GuestBlocked), not timed out.
        let loser = if matches!(first, Some(Ok(WAIT_OBJECT_0))) {
            TEST_TEB + 0x2000
        } else {
            TEST_TEB + 0x1000
        };
        assert!(matches!(
            resume_wait(&state, loser),
            Some(Err(ExitReason::GuestBlocked))
        ));
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, loser), Some(Ok(WAIT_OBJECT_0)));
    }

    #[test]
    fn signal_before_park_satisfies_first_wait_without_parking() {
        // Codex case 5: signal lands before the wait begins; the first
        // (INFINITE) wait takes it immediately and never registers a
        // park, and the signal is gone for the next waiter.
        let (state, mut memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        let waiter = TEST_TEB + 0x1000;
        assert_eq!(
            wait_for_single(&state, &mut memory, waiter, event, INFINITE, 0, false).unwrap(),
            WAIT_OBJECT_0 as u32
        );
        assert!(!state.threads.lock().unwrap().waits.contains_key(&waiter));
        assert_eq!(
            wait_for_single(&state, &mut memory, waiter, event, 0, 0, false).unwrap(),
            WAIT_TIMEOUT as u32
        );
    }

    #[test]
    fn signal_between_check_and_park_is_consumed_by_the_parking_wait() {
        // The window this pins: signaler paths that mutate the waitable
        // under its own lock only (child completion, DirectStorage
        // landings, host threads) are not excluded by the object-table
        // lock the handle-based park path holds, so a signal can land
        // after the fresh `try_satisfy` check fails but before the
        // Pending insert. The parking call must re-evaluate after the
        // insert and return satisfied instead of parking on top of the
        // latched signal.
        //
        // Choreography: the waiter is gated at the thread-table lock
        // (the insert point) while the event is signaled, so the signal
        // provably lands after its check and before its park completes.
        // The event lock held first makes the waiter's arrival before
        // its check deterministic; after releasing it the waiter cannot
        // pass the insert gate until the test signals and drops the
        // thread-table guard, so the bounded spin only has to cover the
        // waiter's uncontended snapshot+check path.
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waitable = waitable_arc(&state, event);
        let waiter_teb = TEST_TEB + 0x1000;
        let event_guard = waitable.lock().unwrap();
        let threads_guard = state.threads.lock().unwrap();
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let waiter_state = Arc::clone(&state);
        let waiter_started = Arc::clone(&started);
        let waiter_object = Arc::clone(&waitable);
        let waiter = std::thread::spawn(move || {
            waiter_started.store(true, std::sync::atomic::Ordering::SeqCst);
            let result = wait_for_resolved_objects(
                &waiter_state,
                waiter_teb,
                &[&waiter_object],
                &[],
                false,
                INFINITE,
            );
            let _ = sender.send(result);
        });
        // The waiter cannot pass its pulse snapshot while this guard is
        // held, so once it has started it is certainly queued behind
        // the event lock; releasing it lets exactly the snapshot and
        // the (failing) check run before the insert gate stops it.
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::yield_now();
        }
        drop(event_guard);
        let spin_start = std::time::Instant::now();
        while spin_start.elapsed() < std::time::Duration::from_millis(500) {
            std::thread::yield_now();
        }
        // Signal while the waiter is gated at the insert: the latch
        // lands after its check failed and before its park completes.
        // `set_or_reset_event_typed` takes the object table and the
        // waitable lock only, never the thread table held here.
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        drop(threads_guard);
        let result = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("parking wait returned");
        waiter.join().unwrap();
        // Satisfied by the parking call itself: it never parks on top
        // of the signal that landed in its check-and-park window.
        assert_eq!(result, Ok(WAIT_OBJECT_0));
        assert!(
            !state
                .threads
                .lock()
                .unwrap()
                .waits
                .contains_key(&waiter_teb)
        );
        // The one signal was consumed exactly once.
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn waiter_parked_before_a_signal_is_not_barged_by_a_stale_reservation_sample() {
        // A fresh wait samples the anti-barging reservations, then checks and
        // parks. An older waiter that parks after that sample but before the
        // insert is invisible to it, so the post-insert re-evaluation used
        // stale flags and the fresh wait consumed the signal the older waiter
        // had been woken for; the older waiter then re-parked with nothing
        // left. Holding the thread table across sample, check, insert and
        // re-evaluation closes that window (and a contended table no longer
        // silently drops every reservation).
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waitable = waitable_arc(&state, event);
        let parked = TEST_TEB + 0x1000;
        let fresh = TEST_TEB + 0x2000;
        // Hold the event so the fresh wait queues at its pulse snapshot.
        let event_guard = waitable.lock().unwrap();
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let waiter_state = Arc::clone(&state);
        let waiter_object = Arc::clone(&waitable);
        let waiter_started = Arc::clone(&started);
        let waiter = std::thread::spawn(move || {
            waiter_started.store(true, std::sync::atomic::Ordering::SeqCst);
            let result = wait_for_resolved_objects(
                &waiter_state,
                fresh,
                &[&waiter_object],
                &[],
                false,
                INFINITE,
            );
            let _ = sender.send(result);
        });
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::yield_now();
        }
        // Let the waiter pass the re-entry guard and block on the event.
        std::thread::sleep(std::time::Duration::from_millis(500));
        // Now hold the thread table, park the older waiter and signal the
        // event. The fresh wait has not sampled its reservations yet.
        let mut table = state.threads.lock().unwrap();
        table.waits.insert(
            parked,
            Pending::Objects(PendingWait {
                objects: vec![Arc::clone(&waitable)],
                pulse_epochs: vec![0],
                all: false,
                deadline: None,
            }),
        );
        {
            let mut event = event_guard;
            if let Waitable::Event { signaled, .. } = &mut *event {
                *signaled = true;
            }
        }
        // Give the fresh wait time to reach the reservation scan: it blocks
        // on the table instead of sampling an empty set.
        std::thread::sleep(std::time::Duration::from_millis(250));
        drop(table);
        let result = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("fresh wait returned");
        waiter.join().unwrap();
        assert!(
            matches!(result, Err(ExitReason::GuestBlocked)),
            "the fresh wait barged the signal: {result:?}"
        );
        assert_eq!(resume_wait(&state, parked), Some(Ok(WAIT_OBJECT_0)));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn alertable_waits_are_refused_instead_of_silently_blocking() {
        // The direct handler cannot run guest APC code, so it must fail
        // explicitly - even for an already-signaled object - instead of
        // blocking like the non-alertable form. Engine dispatch goes through
        // the callback start, which delivers APCs (see
        // `apc_queued_to_parked_alertable_waiter_wakes_it_and_runs`).
        let (state, mut memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 1, 1, 0).unwrap();
        assert_eq!(
            wait_for_single(&state, &mut memory, TEST_TEB, event, 0, 1, true).unwrap(),
            WAIT_FAILED as u32
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_NOT_SUPPORTED);
        memory.write_u64(TEST_BASE, event).unwrap();
        assert_eq!(
            wait_for_multiple(
                &state,
                &mut memory,
                TEST_TEB,
                1,
                TEST_BASE,
                0,
                INFINITE,
                1,
                true
            )
            .unwrap(),
            WAIT_FAILED as u32
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_NOT_SUPPORTED);
        // The refusal takes nothing: the manual-reset event stays signaled.
        assert_eq!(poll(&state, &mut memory, event), WAIT_OBJECT_0);
    }

    #[test]
    fn alertable_signal_and_wait_refuses_before_signaling() {
        let (state, mut memory) = test_state();
        let signal = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let wait = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_eq!(
            signal_object_and_wait(&state, TEST_TEB, signal, wait, 0, 1).unwrap(),
            WAIT_FAILED as u32
        );
        assert_eq!(state.last_error(TEST_TEB), ERROR_NOT_SUPPORTED);
        // Refused before the signal: the first object is untouched.
        assert_eq!(poll(&state, &mut memory, signal), WAIT_TIMEOUT);
    }

    #[test]
    fn spurious_wake_keeps_the_parked_wait_registered_for_the_next_signal() {
        // A wake that does not satisfy the wait (a generation bump with no
        // object change) must leave the pending entry in place: the retry
        // re-checks and re-parks, and the next real signal resumes the same
        // waiter instead of the wake being consumed and lost.
        let (state, _memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waiter = TEST_TEB + 0x1000;
        park_wait(&state, waiter, vec![waitable_arc(&state, event)], false);
        state.hooks.bump_wake_generation();
        assert!(matches!(
            resume_wait(&state, waiter),
            Some(Err(ExitReason::GuestBlocked))
        ));
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, waiter), Some(Ok(WAIT_OBJECT_0)));
    }

    #[test]
    fn timed_parked_wait_expires_at_deadline_and_a_signal_before_it_wins() {
        let (state, mut memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waitable = waitable_arc(&state, event);
        let first = TEST_TEB + 0x1000;
        let second = TEST_TEB + 0x2000;
        for teb in [first, second] {
            state.threads.lock().unwrap().waits.insert(
                teb,
                Pending::Objects(PendingWait {
                    objects: vec![Arc::clone(&waitable)],
                    pulse_epochs: vec![0],
                    all: false,
                    deadline: state.deadline(1),
                }),
            );
        }
        // A signal before the deadline resumes the first waiter early.
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, first), Some(Ok(WAIT_OBJECT_0)));
        // Past the deadline the unwoken waiter reports the timeout...
        state.clock.sleep(10_000);
        assert_eq!(resume_wait(&state, second), Some(Ok(WAIT_TIMEOUT)));
        // ...and a signal that lands after it stays latched for the next
        // wait instead of being consumed by the expired one.
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(poll(&state, &mut memory, event), WAIT_OBJECT_0);
    }

    #[test]
    fn parked_waiter_latch_is_not_barged_by_fresh_poll_or_fresh_wait() {
        // The registry-lock shape: a worker parks INFINITE on an
        // auto-reset lock event; the holder releases it with SetEvent;
        // before the worker's retry is dispatched, another runnable
        // thread polls the event (timeout 0) or freshly waits on it.
        // Neither may consume the one latch: barging leaves the parked
        // worker to resume, find nothing, and re-park INFINITE with no
        // signal left, on every release. The latch is reserved for the
        // already-parked worker until its own retry takes it.
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let worker = TEST_TEB + 0x1000;
        let barger = TEST_TEB + 0x2000;
        let late = TEST_TEB + 0x3000;
        park_wait(&state, worker, vec![waitable_arc(&state, event)], false);
        assert!(matches!(
            resume_wait(&state, worker),
            Some(Err(ExitReason::GuestBlocked))
        ));
        // Holder releases the lock event.
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        // A fresh zero-timeout poll by a runnable thread must not take
        // the reserved latch, and neither must the holder's own poll.
        assert_eq!(
            wait_for_single(&state, &mut memory, barger, event, 0, 0, false).unwrap(),
            WAIT_TIMEOUT as u32
        );
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
        // A fresh INFINITE wait parks behind the worker instead of
        // consuming the latch in its post-insert re-evaluation.
        let late_arc = waitable_arc(&state, event);
        assert!(matches!(
            wait_for_resolved_objects(&state, late, &[&late_arc], &[], false, INFINITE),
            Err(ExitReason::GuestBlocked)
        ));
        // The parked worker takes the one latch on its retry.
        assert_eq!(resume_wait(&state, worker), Some(Ok(WAIT_OBJECT_0)));
        // The late waiter is still parked: nothing was left for it.
        assert!(matches!(
            resume_wait(&state, late),
            Some(Err(ExitReason::GuestBlocked))
        ));
        // The next release wakes the late waiter.
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, late), Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);

        // Negative control: a manual-reset event is never reserved —
        // a fresh poll still observes its signal while a waiter is
        // parked on it, and the signal is not consumed by anyone.
        let manual = create_event_typed(&state, TEST_TEB, 0, 1, 0, 0).unwrap();
        park_wait(&state, worker, vec![waitable_arc(&state, manual)], false);
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, manual, true).unwrap(),
            1
        );
        assert_eq!(poll(&state, &mut memory, manual), WAIT_OBJECT_0);
        assert_eq!(resume_wait(&state, worker), Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(poll(&state, &mut memory, manual), WAIT_OBJECT_0);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn auto_reset_set_burst_releases_every_parked_waiter() {
        // Two SetEvent calls while two waiters are parked: Windows hands each
        // signal to a waiter directly, so both must be released. A single
        // boolean collapsed the burst into one and stranded the second waiter
        // INFINITE (the main_fifo deadlock).
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let (first, second) = (TEST_TEB + 0x1000, TEST_TEB + 0x2000);
        park_wait(&state, first, vec![waitable_arc(&state, event)], false);
        park_wait(&state, second, vec![waitable_arc(&state, event)], false);
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, first), Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(resume_wait(&state, second), Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn a_fresh_take_clears_the_stored_auto_reset_overflow() {
        // Two sets with nobody waiting keep one stored latch plus one counted
        // signal. The first fresh wait takes both (Windows never queues more
        // than one signal without waiters), so the second times out instead
        // of taking the overflow spuriously.
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(poll(&state, &mut memory, event), WAIT_OBJECT_0);
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn parked_waiter_semaphore_count_and_mutex_are_not_barged() {
        // The event latch reservation above has the same shape for the
        // other consumable waits a guest lock is built from: a worker
        // parked INFINITE on a semaphore (count 0) or mutex (held), the
        // holder releases one unit/ownership, and a runnable thread
        // polls before the scheduler dispatches the worker. The fresh
        // poll must not take the one count/free mutex: the worker would
        // resume, find nothing, and re-park INFINITE with no release
        // left. The owner's recursive acquire is exempt (it steals
        // nothing; the worker waits for the final release).
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let worker = TEST_TEB + 0x1000;
        let barger = TEST_TEB + 0x2000;
        let late = TEST_TEB + 0x3000;

        // Semaphore: one posted count is reserved for the parked worker.
        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 0, 1, 0, true).unwrap();
        park_wait(&state, worker, vec![waitable_arc(&state, semaphore)], false);
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, 0).unwrap(),
            1
        );
        assert_eq!(
            wait_for_single(&state, &mut memory, barger, semaphore, 0, 0, false).unwrap(),
            WAIT_TIMEOUT as u32
        );
        let late_arc = waitable_arc(&state, semaphore);
        assert!(matches!(
            wait_for_resolved_objects(&state, late, &[&late_arc], &[], false, INFINITE),
            Err(ExitReason::GuestBlocked)
        ));
        assert_eq!(resume_wait(&state, worker), Some(Ok(WAIT_OBJECT_0)));
        assert!(matches!(
            resume_wait(&state, late),
            Some(Err(ExitReason::GuestBlocked))
        ));
        assert_eq!(
            release_semaphore_typed(&state, &mut memory, TEST_TEB, semaphore, 1, 0).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, late), Some(Ok(WAIT_OBJECT_0)));

        // Mutex: the free mutex after the owner's final release is
        // reserved for the parked worker; a fresh poll times out and
        // leaves it unowned. The owner's recursive acquire while it
        // still holds the mutex is not a barge and still succeeds.
        let mutex = create_mutex_typed(&state, &memory, TEST_TEB, 0, 1, 0, true).unwrap();
        let waitable = waitable_arc(&state, mutex);
        park_wait(&state, worker, vec![Arc::clone(&waitable)], false);
        assert_eq!(poll(&state, &mut memory, mutex), WAIT_OBJECT_0);
        assert_eq!(mutex_owner_recursion(&waitable), (Some(TEST_TEB), 2, false));
        assert_eq!(release_mutex_typed(&state, TEST_TEB, mutex).unwrap(), 1);
        assert_eq!(release_mutex_typed(&state, TEST_TEB, mutex).unwrap(), 1);
        assert_eq!(mutex_owner_recursion(&waitable), (None, 0, false));
        assert_eq!(
            wait_for_single(&state, &mut memory, barger, mutex, 0, 0, false).unwrap(),
            WAIT_TIMEOUT as u32
        );
        assert_eq!(mutex_owner_recursion(&waitable), (None, 0, false));
        assert_eq!(resume_wait(&state, worker), Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(mutex_owner_recursion(&waitable), (Some(worker), 1, false));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn reset_does_not_retract_a_signal_released_to_a_parked_waiter() {
        // Windows resets an auto-reset event when it releases a waiter, so a
        // ResetEvent that lands before the released waiter retries must not
        // clear the release: the waiter would resume, find nothing, and
        // re-park INFINITE with no signal left. Here the waiter is parked
        // first, then the event is set and reset before its retry.
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waiter = TEST_TEB + 0x1000;
        park_wait(&state, waiter, vec![waitable_arc(&state, event)], false);
        assert!(matches!(
            resume_wait(&state, waiter),
            Some(Err(ExitReason::GuestBlocked))
        ));
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, false).unwrap(),
            1
        );
        assert_eq!(
            resume_wait(&state, waiter),
            Some(Ok(WAIT_OBJECT_0)),
            "the reset retracted the set that released the parked waiter"
        );
        // The release was taken exactly once: the event is clear again.
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);

        // Control: with no waiter parked, a set followed by a reset leaves
        // the event nonsignaled, so the next wait blocks as Windows does.
        let idle = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        set_or_reset_event_typed(&state, TEST_TEB, idle, true).unwrap();
        set_or_reset_event_typed(&state, TEST_TEB, idle, false).unwrap();
        assert_eq!(poll(&state, &mut memory, idle), WAIT_TIMEOUT);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn expired_timed_waiter_does_not_reserve_a_mutex() {
        // A timed waiter whose deadline has passed can only complete as
        // WAIT_TIMEOUT (the resume path reports the timeout before taking
        // anything). Reserving the mutex for it until it is dispatched would
        // block a runnable thread behind a wait that can never consume the
        // mutex; the reservation must lift at the deadline.
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let mutex = create_mutex_typed(&state, &memory, TEST_TEB, 0, 1, 0, true).unwrap();
        let waitable = waitable_arc(&state, mutex);
        let expired = TEST_TEB + 0x1000;
        let fresh = TEST_TEB + 0x2000;
        state.threads.lock().unwrap().waits.insert(
            expired,
            Pending::Objects(PendingWait {
                objects: vec![Arc::clone(&waitable)],
                pulse_epochs: vec![0],
                all: false,
                deadline: Some(state.clock.performance_count()),
            }),
        );
        assert_eq!(release_mutex_typed(&state, TEST_TEB, mutex).unwrap(), 1);
        assert_eq!(mutex_owner_recursion(&waitable), (None, 0, false));
        assert_eq!(
            wait_for_single(&state, &mut memory, fresh, mutex, 0, 0, false).unwrap(),
            WAIT_OBJECT_0 as u32,
            "an expired waiter must not reserve the free mutex"
        );
        assert_eq!(mutex_owner_recursion(&waitable), (Some(fresh), 1, false));
        assert_eq!(resume_wait(&state, expired), Some(Ok(WAIT_TIMEOUT)));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn mutex_release_hands_ownership_to_the_waiter_parked_before_it() {
        // Two threads: A owns the mutex, B parks INFINITE on it, A releases.
        // The release must publish a wake and leave the mutex takeable, and
        // B's retry must acquire it rather than merely observe it ready and
        // re-park. Bounded: the retry loop gives up after a fixed number of
        // attempts instead of spinning forever on a lost wake.
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let owner = TEST_TEB;
        let waiter = TEST_TEB + 0x1000;
        let mutex = create_mutex_typed(&state, &memory, owner, 0, 1, 0, true).unwrap();
        let waitable = waitable_arc(&state, mutex);
        park_wait(&state, waiter, vec![Arc::clone(&waitable)], false);
        assert!(matches!(
            resume_wait(&state, waiter),
            Some(Err(ExitReason::GuestBlocked))
        ));
        let generation = state.hooks.wake_generation();
        assert_eq!(release_mutex_typed(&state, owner, mutex).unwrap(), 1);
        assert!(
            state.hooks.wake_generation() > generation,
            "the release must publish a wake to the parked waiter"
        );
        assert_eq!(mutex_owner_recursion(&waitable), (None, 0, false));
        let mut result = resume_wait(&state, waiter);
        for _ in 0..8 {
            if !matches!(result, Some(Err(ExitReason::GuestBlocked))) {
                break;
            }
            result = resume_wait(&state, waiter);
        }
        assert_eq!(result, Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(mutex_owner_recursion(&waitable), (Some(waiter), 1, false));
        assert_eq!(release_mutex_typed(&state, waiter, mutex).unwrap(), 1);
        assert_eq!(mutex_owner_recursion(&waitable), (None, 0, false));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn word_wake_does_not_complete_a_mutex_wait_without_ownership() {
        // A word wake is a recheck hint, not a signal. With an older waiter
        // parked on the free mutex, the reservation keeps a fresh waiter from
        // taking it; a word wake must not then report WAIT_OBJECT_0 anyway,
        // because that hands the guest a mutex Xenora still calls free (its
        // ReleaseMutex later fails, leaving the guest owner word cleared with
        // waiter bits set while it re-enters the wait forever). The older
        // waiter is probe-ready on the free mutex, so the reservation is not
        // permanent: it acquires on its retry, and its release wakes the
        // newer waiter, which then really acquires.
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let mutex = create_mutex_typed(&state, &memory, TEST_TEB, 0, 1, 0, true).unwrap();
        let waitable = waitable_arc(&state, mutex);
        let older = TEST_TEB + 0x1000;
        let newer = TEST_TEB + 0x2000;
        park_wait(&state, older, vec![Arc::clone(&waitable)], false);
        assert_eq!(release_mutex_typed(&state, TEST_TEB, mutex).unwrap(), 1);
        assert_eq!(mutex_owner_recursion(&waitable), (None, 0, false));
        state.note_word_woken(newer);
        let result = wait_for_resolved_objects(&state, newer, &[&waitable], &[], false, INFINITE);
        assert!(
            matches!(result, Err(ExitReason::GuestBlocked)),
            "a word wake must not hand a mutex to a waiter that did not acquire it: {result:?}"
        );
        assert_eq!(mutex_owner_recursion(&waitable), (None, 0, false));
        // The reserved waiter can always make progress: the mutex is free,
        // so its probe is ready and its retry takes ownership.
        assert_eq!(resume_wait(&state, older), Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(mutex_owner_recursion(&waitable), (Some(older), 1, false));
        // Its release wakes the newer waiter, which acquires for real.
        let generation = state.hooks.wake_generation();
        assert_eq!(release_mutex_typed(&state, older, mutex).unwrap(), 1);
        assert!(state.hooks.wake_generation() > generation);
        assert_eq!(resume_wait(&state, newer), Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(mutex_owner_recursion(&waitable), (Some(newer), 1, false));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn wait_all_waiter_does_not_reserve_a_unit_it_cannot_consume() {
        // A parked wait-all waiter over [semaphore S, event E] cannot take S
        // until E is also signaled. Reserving S's posted count for it blocks
        // every other thread that only needs S -- including a thread that
        // would signal E -- so a fresh wait on S must still take the count.
        // (Windows semaphores make no FIFO promise: a later wait may win.)
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let semaphore =
            create_semaphore_typed(&state, &memory, TEST_TEB, 0, 1, 1, 0, true).unwrap();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let worker = TEST_TEB + 0x1000;
        let fresh = TEST_TEB + 0x2000;
        park_wait(
            &state,
            worker,
            vec![waitable_arc(&state, semaphore), waitable_arc(&state, event)],
            true,
        );
        // The wait-all cannot proceed while E is unsignaled.
        assert!(matches!(
            resume_wait(&state, worker),
            Some(Err(ExitReason::GuestBlocked))
        ));
        assert_eq!(
            wait_for_single(&state, &mut memory, fresh, semaphore, 0, 0, false).unwrap(),
            WAIT_OBJECT_0 as u32,
            "the wait-all waiter cannot consume S alone, so S must not be reserved"
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn pulse_plus_set_consumes_the_auto_reset_latch_exactly_once() {
        // A pulse readies every waiter parked before it without taking
        // any latch; a SetEvent after the pulse latches one signal. The
        // first resumed waiter must take that latch (consume-once), not
        // ride the pulse past it and leave the latch for a second
        // delivery to a later poller — while the second parked waiter
        // still completes on the pulse epoch alone.
        let (state, mut memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waitable = waitable_arc(&state, event);
        let first_teb = TEST_TEB + 0x1000;
        let second_teb = TEST_TEB + 0x2000;
        park_wait(&state, first_teb, vec![Arc::clone(&waitable)], false);
        park_wait(&state, second_teb, vec![Arc::clone(&waitable)], false);
        assert_eq!(pulse_event_typed(&state, TEST_TEB, event).unwrap(), 1);
        assert_eq!(
            set_or_reset_event_typed(&state, TEST_TEB, event, true).unwrap(),
            1
        );
        assert_eq!(resume_wait(&state, first_teb), Some(Ok(WAIT_OBJECT_0)));
        // The latch went with the first waiter: no second delivery.
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
        // The pulse epoch still readies the other parked waiter.
        assert_eq!(resume_wait(&state, second_teb), Some(Ok(WAIT_OBJECT_0)));
        assert_eq!(poll(&state, &mut memory, event), WAIT_TIMEOUT);
    }

    #[test]
    fn fresh_reentry_preserves_parked_pulse_snapshot() {
        // A direct `wait_for_objects` retry that bypasses the service
        // entries' `resume_wait` guard must still evaluate the parked
        // wait against its stored snapshot. Re-snapshotting on the
        // fresh entry would read the pulse that landed while parked as
        // already-seen and re-park the waiter on pulse-only readiness
        // forever.
        let (state, _memory) = test_state();
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        let waiter_teb = TEST_TEB + 0x1000;
        park_wait(&state, waiter_teb, vec![waitable_arc(&state, event)], false);
        assert_eq!(pulse_event_typed(&state, TEST_TEB, event).unwrap(), 1);
        assert_eq!(
            wait_for_objects(&state, waiter_teb, &[event], false, INFINITE).unwrap(),
            WAIT_OBJECT_0
        );
        assert!(
            !state
                .threads
                .lock()
                .unwrap()
                .waits
                .contains_key(&waiter_teb)
        );
    }

    #[test]
    fn event_trace_id_filter_parse_match_and_budget() {
        // §5B filtered mode: hex with or without 0x, garbage rejected.
        assert_eq!(parse_event_trace_id("0x1a2B"), Some(0x1a2b));
        assert_eq!(parse_event_trace_id("0X1A2B"), Some(0x1a2b));
        assert_eq!(parse_event_trace_id("1a2b"), Some(0x1a2b));
        assert_eq!(parse_event_trace_id("zz"), None);
        assert_eq!(parse_event_trace_id(""), None);
        assert_eq!(parse_event_trace_id("0x"), None);
        // Matching is by inner Arc identity among the transition's ptrs.
        assert!(event_trace_id_matches(Some(0x20), &[0x10, 0x20, 0x30]));
        assert!(!event_trace_id_matches(Some(0x99), &[0x10, 0x20]));
        assert!(!event_trace_id_matches(None, &[0x10]));
        assert!(!event_trace_id_matches(Some(0x20), &[]));
        // Filtered mode is bounded to the first 10,000 transitions.
        assert!(event_trace_filtered_due(1));
        assert!(event_trace_filtered_due(10_000));
        assert!(!event_trace_filtered_due(10_001));
    }

    #[test]
    fn event_trace_counters_cap_distinct_keys_and_prune_dead_teb() {
        let mut counts: BTreeMap<(u8, u64), u64> = BTreeMap::new();
        // Existing keys count normally up to saturation.
        assert_eq!(
            event_trace_count_next(&mut counts, EVENT_TRACE_PARK, 0x1, 2),
            1
        );
        assert_eq!(
            event_trace_count_next(&mut counts, EVENT_TRACE_PARK, 0x1, 2),
            2
        );
        assert_eq!(
            event_trace_count_next(&mut counts, EVENT_TRACE_RESUME, 0x1, 2),
            1
        );
        assert_eq!(counts.len(), 2);
        // A new key at saturation clears the map, then counts from 1.
        assert_eq!(
            event_trace_count_next(&mut counts, EVENT_TRACE_PARK, 0x2, 2),
            1
        );
        assert_eq!(counts.len(), 1);

        // Thread-end prune drops only that TEB's PARK/RESUME counters
        // (fresh map, generous cap so saturation cannot interfere).
        let mut counts: BTreeMap<(u8, u64), u64> = BTreeMap::new();
        event_trace_count_next(&mut counts, EVENT_TRACE_PARK, 0x2, 16);
        event_trace_count_next(&mut counts, EVENT_TRACE_RESUME, 0x2, 16);
        event_trace_count_next(&mut counts, EVENT_TRACE_PARK, 0x3, 16);
        event_trace_count_next(&mut counts, 0, 0x2, 16);
        event_trace_prune_thread(&mut counts, 0x2);
        assert!(!counts.contains_key(&(EVENT_TRACE_PARK, 0x2)));
        assert!(!counts.contains_key(&(EVENT_TRACE_RESUME, 0x2)));
        assert!(counts.contains_key(&(EVENT_TRACE_PARK, 0x3)));
        // Non-TEB-keyed kinds (here INSERT=0 keyed by variant) survive.
        assert!(counts.contains_key(&(0, 0x2)));
        // The production cap must stay a small fixed bound.
        assert_eq!(EVENT_TRACE_MAX_KEYS, 4096);
    }

    #[test]
    fn fence_stall_slots_report_once_per_streak_on_polls_or_elapsed() {
        let t0 = std::time::Instant::now();
        let mut slots = [FenceStallSlot::EMPTY; 4];
        // Poll-count threshold: report only strictly past 1M polls, once.
        assert_eq!(
            fence_stall_observe_slots(&mut slots, FENCE_POLL_SITE_FENCE_COMPLETED, 0x10, false, t0),
            None
        );
        let slot = slots
            .iter_mut()
            .find(|slot| slot.matches(FENCE_POLL_SITE_FENCE_COMPLETED, 0x10))
            .unwrap();
        slot.polls = FENCE_STALL_POLL_THRESHOLD;
        assert_eq!(
            fence_stall_observe_slots(&mut slots, FENCE_POLL_SITE_FENCE_COMPLETED, 0x10, false, t0),
            Some((FENCE_STALL_POLL_THRESHOLD + 1, 0))
        );
        // Same streak does not report again.
        assert_eq!(
            fence_stall_observe_slots(&mut slots, FENCE_POLL_SITE_FENCE_COMPLETED, 0x10, false, t0),
            None
        );
        // A ready poll clears the streak; the next none streak restarts.
        assert_eq!(
            fence_stall_observe_slots(&mut slots, FENCE_POLL_SITE_FENCE_COMPLETED, 0x10, true, t0),
            None
        );
        assert!(
            !slots
                .iter()
                .any(|slot| slot.matches(FENCE_POLL_SITE_FENCE_COMPLETED, 0x10))
        );
        // Elapsed threshold: 30s alone (few polls) also reports, once.
        assert_eq!(
            fence_stall_observe_slots(&mut slots, FENCE_POLL_SITE_FENCE_COMPLETED, 0x10, false, t0),
            None
        );
        assert_eq!(
            fence_stall_observe_slots(
                &mut slots,
                FENCE_POLL_SITE_FENCE_COMPLETED,
                0x10,
                false,
                t0 + std::time::Duration::from_secs(31)
            ),
            Some((2, 31))
        );
        // Distinct (site, fence) keys occupy distinct slots; at the cap a
        // new key is skipped counting rather than evicting an old one.
        let mut tiny = [FenceStallSlot::EMPTY; 2];
        fence_stall_observe_slots(&mut tiny, FENCE_POLL_SITE_EVENTS, 0, false, t0);
        fence_stall_observe_slots(&mut tiny, FENCE_POLL_SITE_QUEUE_SIGNAL, 0x20, false, t0);
        assert_eq!(
            fence_stall_observe_slots(&mut tiny, FENCE_POLL_SITE_FENCE_SIGNAL, 0x30, false, t0),
            None
        );
        assert!(
            !tiny
                .iter()
                .any(|slot| slot.matches(FENCE_POLL_SITE_FENCE_SIGNAL, 0x30))
        );
        // Production thresholds/bounds are the audited values.
        assert_eq!(FENCE_STALL_POLL_THRESHOLD, 1_000_000);
        assert_eq!(FENCE_STALL_ELAPSED, std::time::Duration::from_secs(30));
        assert_eq!(FENCE_POLL_DIAG_CAP, 64);
    }

    #[test]
    fn fence_poll_error_slots_dedupe_and_cap_and_labels_are_stable() {
        let mut slots = [FencePollErrorSlot::EMPTY; 2];
        assert!(fence_poll_error_fresh(
            &mut slots,
            FENCE_POLL_SITE_EVENTS,
            0,
            7
        ));
        assert!(!fence_poll_error_fresh(
            &mut slots,
            FENCE_POLL_SITE_EVENTS,
            0,
            7
        ));
        assert!(fence_poll_error_fresh(
            &mut slots,
            FENCE_POLL_SITE_EVENTS,
            0,
            8
        ));
        // Full: a third distinct error is not fresh (and not stored).
        assert!(!fence_poll_error_fresh(
            &mut slots,
            FENCE_POLL_SITE_EVENTS,
            0,
            9
        ));
        // Same error under a different fence is a different key, but the
        // array is full here so it still cannot be stored.
        assert!(!fence_poll_error_fresh(
            &mut slots,
            FENCE_POLL_SITE_EVENTS,
            1,
            7
        ));

        assert_eq!(
            fence_poll_site_label(FENCE_POLL_SITE_EVENTS, 0),
            "events-poll"
        );
        assert_eq!(
            fence_poll_site_label(FENCE_POLL_SITE_FENCE_COMPLETED, 0x1a2b),
            "FenceCompleted fence=0x1a2b"
        );
        assert_eq!(
            fence_poll_site_label(FENCE_POLL_SITE_QUEUE_EXECUTE, 0x10),
            "QueueExecute queue=0x10"
        );
        // Legacy shim: the one literal it can still name exactly, and a
        // stable allocation-free hash for everything else.
        assert_eq!(legacy_poll_key("events-poll"), (FENCE_POLL_SITE_EVENTS, 0));
        assert_eq!(
            legacy_poll_key("QueueSignal fence=0x1"),
            legacy_poll_key("QueueSignal fence=0x1")
        );
        assert_ne!(
            legacy_poll_key("QueueSignal fence=0x1"),
            legacy_poll_key("QueueSignal fence=0x2")
        );
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn named_event_creation_has_no_xenora_name_cap() {
        // A former 128-name sub-cap returned NULL+ERROR_NOT_ENOUGH_MEMORY
        // for the 129th distinct named event while handles remained,
        // unlike named mutexes/semaphores which have no name cap.
        let (state, mut memory) = test_state();
        for index in 0..140usize {
            let wide: Vec<u8> = format!("CappedEv{index}")
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
            memory.write_bytes(TEST_NAME, &wide).unwrap();
            let handle =
                create_named_event200(&state, &memory, TEST_TEB, 0, TEST_NAME, 2, EVENT_ALL_ACCESS)
                    .unwrap();
            assert_ne!(handle, 0, "named event {index} must create a handle");
        }
    }

    #[test]
    fn mutex_recursion_count_saturates_instead_of_wrapping() {
        // Consuming at u32::MAX must not wrap the count to 0 (a free
        // mutex still owned) or panic on overflow.
        let waitable = Arc::new(Mutex::new(Waitable::Mutex {
            owner: Some(TEST_TEB),
            recursion: u32::MAX,
            abandoned: false,
            name: None,
        }));
        let mut guard = waitable.lock().unwrap();
        assert!(!guard.consume_satisfied(TEST_TEB, false, false));
        match &*guard {
            Waitable::Mutex { recursion, .. } => assert_eq!(*recursion, u32::MAX),
            _ => unreachable!(),
        }
        drop(guard);
        // Releasing at a zero count must not wrap either: it frees the
        // mutex instead of leaving it owned at u32::MAX.
        let mut zeroed = Waitable::Mutex {
            owner: Some(TEST_TEB),
            recursion: 0,
            abandoned: false,
            name: None,
        };
        assert_eq!(signal_waitable(&mut zeroed, 0, TEST_TEB), Ok(true));
        match zeroed {
            Waitable::Mutex {
                owner, recursion, ..
            } => {
                assert_eq!(owner, None);
                assert_eq!(recursion, 0);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn mutant_recursion_limit_traps_without_consuming() {
        let waitable = Arc::new(Mutex::new(Waitable::Mutex {
            owner: Some(TEST_TEB),
            recursion: i32::MAX as u32,
            abandoned: false,
            name: None,
        }));
        let result = try_satisfy(&[&waitable], false, TEST_TEB);
        assert_eq!(
            result,
            Some(Err(ExitReason::IllegalInstruction(0xFE))),
            "STATUS_MUTANT_LIMIT_EXCEEDED shape is the unsupported-exception trap"
        );
        let guard = waitable.lock().unwrap();
        match &*guard {
            Waitable::Mutex {
                owner, recursion, ..
            } => {
                assert_eq!(*owner, Some(TEST_TEB));
                assert_eq!(*recursion, i32::MAX as u32);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn handle_exhaustion_is_a_documented_refusal_not_a_trap() {
        // Create* refusal contract: NULL handle + ERROR_NOT_ENOUGH_MEMORY,
        // never an 0xFE trap, when the handle table cannot mint a handle.
        let (state, _memory) = test_state();
        state.objects.lock().unwrap().last_handle = u64::MAX - 2;
        let handle = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert_eq!(handle, 0);
        assert_eq!(state.last_error(TEST_TEB), ERROR_NOT_ENOUGH_MEMORY);
    }

    #[test]
    fn poll_trace_slots_preserve_first_three_and_every_thousandth() {
        // Sampling predicate unchanged from the former locked-map version.
        for count in [1, 2, 3, 1000, 2000] {
            assert!(poll_trace_due(count), "count {count} should be due");
        }
        for count in [4, 5, 999, 1001] {
            assert!(!poll_trace_due(count), "count {count} should not be due");
        }

        // Slot index stays in range for arbitrary handles, pseudo-handles
        // included, but needs no locking or allocation to compute.
        for handle in [0, 1, 0x774, 0xFFFF_FFFF, u64::MAX] {
            assert!(poll_trace_slot(handle, POLL_TRACE_SLOTS) < POLL_TRACE_SLOTS);
        }

        // An 8-slot array stands in for the production table: handles
        // 0x10 and 0x11 land in distinct slots and count independently.
        let counters: Vec<AtomicU64> = (0..8).map(|_| AtomicU64::new(0)).collect();
        assert_eq!(poll_trace_next_count(&counters, 0x10), 1);
        assert_eq!(poll_trace_next_count(&counters, 0x10), 2);
        assert_eq!(poll_trace_next_count(&counters, 0x10), 3);
        assert_eq!(poll_trace_next_count(&counters, 0x10), 4);
        assert!(!poll_trace_due(4));
        assert_eq!(poll_trace_next_count(&counters, 0x11), 1);

        // The bounded-table approximation: 0x18 folds to 0x10's slot, so
        // it advances (and reports) that slot's merged counter.
        assert_eq!(poll_trace_next_count(&counters, 0x18), 5);

        // Driving the slot to 1000 lands exactly on the next due poll.
        let mut count = 5;
        for _ in 5..1000 {
            count = poll_trace_next_count(&counters, 0x10);
        }
        assert_eq!(count, 1000);
        assert!(poll_trace_due(count));
    }

    #[test]
    fn apc_queued_to_parked_alertable_waiter_wakes_it_and_runs() {
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        // The alertable wait parks on the unsignaled event.
        assert!(matches!(
            start_wait_single(&state, &mut memory, TEST_TEB, event, INFINITE, 1, true),
            Err(ExitReason::GuestBlocked)
        ));
        assert!(matches!(
            state.threads.lock().unwrap().waits.get(&TEST_TEB),
            Some(Pending::Objects(_))
        ));
        let generation = state.hooks.wake_generation();
        assert!(state.push_apc(
            state.thread_id,
            crate::services::threads::ApcEntry {
                routine: 0x1234,
                args: [7, 0, 0, 0],
            }
        ));
        assert!(
            state.hooks.wake_generation() > generation,
            "queueing an APC must wake the parked waiter"
        );
        let started = start_wait_single(&state, &mut memory, TEST_TEB, event, INFINITE, 1, true)
            .expect("the woken wait delivers its APC");
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = started
        else {
            panic!("expected the APC to run, got a plain return");
        };
        assert_eq!(entry, 0x1234);
        assert_eq!(args, [7, 0, 0, 0]);
        // The interrupted wait is over: it must not re-park after the APC.
        assert!(!state.threads.lock().unwrap().waits.contains_key(&TEST_TEB));
        // Only after the APC actually ran does the task report
        // WAIT_IO_COMPLETION, and it never reports it with an empty queue
        // and no APC run.
        assert!(matches!(
            task.resume(0, TEST_TEB, &mut memory),
            Ok(crate::imports::CallbackStep::Return(0xc0))
        ));
        assert!(state.take_apc(TEST_TEB).is_none());
    }

    #[test]
    fn apc_does_not_interrupt_a_non_alertable_wait() {
        let (state, mut memory) = test_state();
        attach_main(&state, &memory);
        let event = create_event_typed(&state, TEST_TEB, 0, 0, 0, 0).unwrap();
        assert!(state.push_apc(
            state.thread_id,
            crate::services::threads::ApcEntry {
                routine: 0x1234,
                args: [7, 0, 0, 0],
            }
        ));
        // A zero-timeout poll reports the object state, not the APC.
        assert!(matches!(
            start_wait_single(&state, &mut memory, TEST_TEB, event, 0, 0, true),
            Ok(CallbackStart::Return(value)) if value == WAIT_TIMEOUT
        ));
        // A blocking non-alertable wait parks and leaves the APC queued.
        assert!(matches!(
            start_wait_single(&state, &mut memory, TEST_TEB, event, INFINITE, 0, true),
            Err(ExitReason::GuestBlocked)
        ));
        let queued = state
            .threads
            .lock()
            .unwrap()
            .apcs
            .get(&state.thread_id)
            .map(|apcs| apcs.queue.len());
        assert_eq!(
            queued,
            Some(1),
            "the APC must stay queued for a later alertable wait"
        );
        state.threads.lock().unwrap().waits.remove(&TEST_TEB);
    }

    #[test]
    fn object_wait_borrows_snapshot_and_unregisters_only_its_own_wake() {
        let objects = [1, 2].map(|id| {
            Arc::new(Mutex::new(Waitable::Thread {
                id,
                exit_code: None,
            }))
        });
        let shutdown = std::sync::atomic::AtomicBool::new(false);
        let registered = |object: &Arc<Mutex<Waitable>>| {
            object_wakes()
                .lock()
                .unwrap()
                .get(&(Arc::as_ptr(object) as usize))
                .map_or(0, Vec::len)
        };
        park_on_condition(
            &objects[..1],
            || {
                park_on_condition(
                    &objects,
                    || {
                        assert_eq!(registered(&objects[0]), 2);
                        assert_eq!(registered(&objects[1]), 1);
                        assert!(objects.iter().all(|object| Arc::strong_count(object) == 1));
                        true
                    },
                    &shutdown,
                    Duration::ZERO,
                );
                assert_eq!(registered(&objects[0]), 1);
                assert_eq!(registered(&objects[1]), 0);
                true
            },
            &shutdown,
            Duration::ZERO,
        );
        assert_eq!(registered(&objects[0]), 0);
    }

    /// A blocked object wait sleeps on the object's own condition, not the
    /// scheduler's process-wide park: thread A blocks on a mutex owned by
    /// thread B, B releases it and notifies under the object lock, and A
    /// proceeds - with no scheduler, thread table or turn loop involved.
    /// The 5 s backstop makes the proof: returning in well under a second
    /// means the object's signal, not the timeout, released A.
    #[test]
    fn object_wait_blocks_on_the_object_condition_without_scheduler_turns() {
        const A: u64 = TEST_TEB + 0x1000;
        let object = Arc::new(Mutex::new(Waitable::Mutex {
            owner: Some(TEST_TEB),
            recursion: 1,
            abandoned: false,
            name: None,
        }));
        let shutdown = std::sync::atomic::AtomicBool::new(false);
        let park_object = Arc::clone(&object);
        let ready_object = Arc::clone(&object);
        let started = std::time::Instant::now();
        let waiter = std::thread::spawn(move || {
            park_on_condition(
                &[park_object],
                || ready_object.lock().unwrap().is_ready(A),
                &shutdown,
                Duration::from_secs(5),
            )
        });
        std::thread::sleep(Duration::from_millis(20));
        {
            // Thread B releases the mutex under its lock and notifies the
            // object's waiters, exactly as `release_mutex_typed` does.
            let mut guard = object.lock().unwrap();
            let Waitable::Mutex {
                owner, recursion, ..
            } = &mut *guard
            else {
                unreachable!("the test object is a mutex")
            };
            *owner = None;
            *recursion = 0;
            notify_object_wake(&object);
        }
        assert!(waiter.join().unwrap(), "the object wait did not proceed");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "the wait woke on the 5 s backstop, not the object condition: {elapsed:?}"
        );
    }
}

pub(super) fn open_mutex_batch198(
    state: &Arc<ServicesState>,
    m: &GuestMemory,
    teb: u64,
    access: u64,
    inherit: u64,
    name: u64,
) -> Result<u64, ExitReason> {
    let access = access as u32;
    if inherit != 0 || access & !MUTEX_ALL_ACCESS != 0 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if name == 0 {
        return state.fail(teb, ERROR_INVALID_NAME, 0);
    }
    let text = match read_waitable_name(m, name, true, true) {
        Ok(v) => v,
        Err(e) => return state.fail(teb, e, 0),
    };
    let mut o = state.objects.lock().expect("guest object state");
    let Some(obj) = find_named_mutex(&o, state, &text) else {
        return state.fail(teb, ERROR_FILE_NOT_FOUND, 0);
    };
    insert_waitable_handle(&mut o, state, teb, obj, access)
}

// PHOENIX 200: named events use the same waitable object and access checks.
fn find_named_event200(
    o: &ObjectState,
    s: &ServicesState,
    name: &str,
) -> Option<Arc<Mutex<Waitable>>> {
    let object = o
        .named_events200
        .get(&(s.process_id, name.to_owned()))?
        .upgrade()?;
    o.handles
        .values()
        .any(|v| matches!(v,GuestObject::Waitable{state,..} if Arc::ptr_eq(state,&object)))
        .then_some(object)
}
pub(super) fn create_named_event200(
    s: &ServicesState,
    m: &GuestMemory,
    teb: u64,
    attrs: u64,
    name: u64,
    flags: u32,
    access: u32,
) -> Result<u64, ExitReason> {
    create_named_event_inner(s, m, teb, attrs, name, flags, access, true)
}

/// Shared named-event creation for the wide (Ex200) and legacy narrow
/// (`CreateEventA`/`CreateEventExA`) entries: one namespace map, one
/// collision/duplicate policy, only the name encoding differs.
#[allow(clippy::too_many_arguments)]
fn create_named_event_inner(
    s: &ServicesState,
    m: &GuestMemory,
    teb: u64,
    attrs: u64,
    name: u64,
    flags: u32,
    access: u32,
    wide: bool,
) -> Result<u64, ExitReason> {
    if name == 0 {
        return create_event_ex_inner(s, Some(m), teb, attrs, name, flags as u64, access as u64);
    }
    validate_security_attributes(m, attrs)?;
    if access & !EVENT_ALL_ACCESS != 0 {
        return s.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    if flags & !3 != 0 {
        return s.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if !m.can_read(name, if wide { 2 } else { 1 }) {
        return s.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    let name = match read_waitable_name(m, name, wide, true) {
        Ok(v) => v,
        Err(e) => return s.fail(teb, e, 0),
    };
    let mut o = s.objects.lock().expect("guest object state");
    if find_named_mutex(&o, s, &name).is_some()
        || find_semaphore(&o, s, &name).is_some()
        || super::file_mapping::named_mapping203(&o, s, &name).is_some()
    {
        return s.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    if let Some(object) = find_named_event200(&o, s, &name) {
        let h = insert_waitable_handle(&mut o, s, teb, object, access)?;
        if h != 0 {
            s.set_last_error(teb, ERROR_ALREADY_EXISTS);
        }
        return Ok(h);
    }
    // No Xenora-imposed name-count cap: named mutexes and semaphores have
    // none, live names are bounded by the shared handle table above, and
    // a sub-cap here manufactures a NULL handle for a guest still well
    // inside its handle budget.
    o.named_events200.retain(|_, w| w.strong_count() != 0);
    let object = Arc::new(Mutex::new(Waitable::Event {
        manual_reset: flags & 1 != 0,
        signaled: flags & 2 != 0,
        pending: 0,
        pulse_epoch: 0,
    }));
    let h = insert_waitable_handle(&mut o, s, teb, Arc::clone(&object), access)?;
    if h != 0 {
        o.named_events200
            .insert((s.process_id, name), Arc::downgrade(&object));
        s.set_last_error(teb, 0);
    }
    Ok(h)
}
pub(super) fn register_named_event200(
    r: &mut crate::imports::ImportRegistry,
    state: &Arc<ServicesState>,
) {
    let module = "api-ms-win-core-synch-l1-1-0.dll";
    if r.binding(module, "OpenEventW").is_some() {
        return;
    }
    let s = Arc::clone(state);
    r.register_with_status(
        module,
        "OpenEventW",
        crate::imports::ServiceStatus::Partial,
        move |a, c, m| {
            let access = a.rcx as u32;
            if a.rdx != 0 || access & !EVENT_ALL_ACCESS != 0 {
                return s.fail(c.gs_base, ERROR_NOT_SUPPORTED, 0);
            }
            if a.r8 == 0 {
                return s.fail(c.gs_base, ERROR_INVALID_NAME, 0);
            }
            let name = match read_waitable_name(m, a.r8, true, true) {
                Ok(v) => v,
                Err(e) => return s.fail(c.gs_base, e, 0),
            };
            let mut o = s.objects.lock().expect("guest object state");
            let Some(object) = find_named_event200(&o, &s, &name) else {
                return s.fail(c.gs_base, ERROR_FILE_NOT_FOUND, 0);
            };
            insert_waitable_handle(&mut o, &s, c.gs_base, object, access)
        },
    );
}

// Named kernel-object namespace collision check for paging-file mappings.
pub(super) fn named_waitable_exists203(o: &ObjectState, s: &ServicesState, name: &str) -> bool {
    find_named_mutex(o, s, name).is_some()
        || find_semaphore(o, s, name).is_some()
        || find_named_event200(o, s, name).is_some()
}
