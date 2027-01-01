// SPDX-License-Identifier: GPL-3.0-or-later

/// Memory handle for one guest thread's slice: exclusive (the default
/// single-executor path) or shared (the concurrent executor, per-region
/// locks). It exposes the byte accessors the DBT needs, so a slice can take
/// one type in both modes.
///
/// The exclusive arm is the unchanged single-threaded path: plain `&mut`
/// access, no lock. The shared arm holds a read-only view of the same
/// [`GuestMemory`] and serves reads and dense writes through the regions'
/// own locks ([`SharedMemory`]); nothing in this handle mutates the region
/// table while another slice can observe it.
pub(crate) enum GuestAccess<'a> {
    Exclusive(&'a mut GuestMemory),
    Shared {
        memory: &'a GuestMemory,
        shared: SharedMemory<'a>,
        /// Quiescence permit for this shared slice; dropped with the handle.
        _permit: SharedPermit,
    },
}

/// The concurrent executor's quiescence gate for exclusive windows.
///
/// A shared slice enters blocks through [`SharedPermit::enter_block`] and
/// leaves them at every block boundary. An exclusive window waits until no
/// other slice is inside a block and every other live permit is blocked in
/// the gate (parked at a block entry or waiting for a window), and new blocks
/// wait while one is queued or held, so an exclusive `&mut GuestMemory` never
/// runs beside a block that could touch the region table or the bytes under
/// it. Bodies run continuously now (one host thread per guest thread), so a
/// block need not be short and a permit lives for the body, not one slice;
/// the window's wait is bounded by its timeout, not by a slice's headroom.
/// The cooperative default never takes any of these locks.
const IN_BLOCK_STRIPES: usize = 64;

static NEXT_STRIPE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    static THREAD_STRIPE: usize =
        NEXT_STRIPE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % IN_BLOCK_STRIPES;
}

fn current_stripe() -> usize {
    THREAD_STRIPE.with(|s| *s)
}

// Keep adjacent writers separate even on hosts with 128-byte cache lines.
#[repr(align(128))]
struct PaddedCounter(std::sync::atomic::AtomicUsize);

impl PaddedCounter {
    const fn new() -> Self {
        Self(std::sync::atomic::AtomicUsize::new(0))
    }
}

// Both closed states exclude new entries. Only a writer that has reached
// the stripe check can need a wakeup from a block exit.
const WAITING_FOR_BLOCKS: u32 = 2;

struct ExecutorGate {
    state: std::sync::Mutex<GateState>,
    quiesced: std::sync::Condvar,
    resumed: std::sync::Condvar,
    // Withdrawn writers must wait only for the current holder, even when
    // new readers are still excluded by queued writers.
    holder_released: std::sync::Condvar,
    /// Fast-path mirror of `exclusive || !window_waiters.is_empty()`:
    /// nonzero while an exclusive window is held or queued. Kept in sync
    /// under `state`; block entry and exit read it without taking the
    /// mutex, so concurrent translated code does not serialize on one
    /// global lock at every block boundary.
    closed: std::sync::atomic::AtomicU32,
    /// Shared slices currently executing translated code, striped across
    /// cache-line-aligned counters by owning thread so concurrent threads do
    /// not bounce a single global cache line at every block boundary.
    in_block: [PaddedCounter; IN_BLOCK_STRIPES],
}

#[derive(Default)]
struct GateState {
    /// Live shared permits per owning thread, with that thread's parked and
    /// window-waiting counts. A permit keeps its thread's `&GuestMemory`
    /// alive for the whole body, inside a block or not, so the gate uses this
    /// to tell the requesting thread's own references from another thread's:
    /// only another thread's permits matter, and permits on the window's own
    /// thread never do.
    owners: Vec<OwnerState>,
    /// Owners with unparked permits who are not waiting for a window.
    /// Maintained under the gate mutex by `update_owner`.
    active_owners: usize,
    /// An exclusive window is held.
    exclusive: bool,
    /// Exclusive windows queued, oldest first. A non-empty queue is the
    /// gate's explicit fairness rule: block entries and new shared slices
    /// give way until every queued window is granted or has given up.
    window_waiters: std::collections::VecDeque<std::thread::ThreadId>,
}

/// One thread's live presence in the gate, so accounting is per thread rather
/// than a global count that cannot tell a blocked permit from a running one.
struct OwnerState {
    thread: std::thread::ThreadId,
    /// Live shared permits owned by the thread.
    permits: usize,
    /// Permits parked at a block entry: the thread left translated code and
    /// waits for its next block, so those permits cannot touch memory.
    parked: usize,
    /// Window requests the thread has queued. A thread waiting for a window
    /// cannot run code either, so all its permits count as blocked.
    waiting: usize,
}

impl GateState {
    /// One lookup per transition, including removal. A writer blocks all
    /// its permits at once, whereas parking blocks only one.
    fn update_owner(&mut self, owner: std::thread::ThreadId, update: impl FnOnce(&mut OwnerState)) {
        let index = self
            .owners
            .iter()
            .position(|o| o.thread == owner)
            .unwrap_or_else(|| {
                self.owners.push(OwnerState {
                    thread: owner,
                    permits: 0,
                    parked: 0,
                    waiting: 0,
                });
                self.owners.len() - 1
            });
        let entry = &mut self.owners[index];
        let active = |o: &OwnerState| usize::from(o.waiting == 0 && o.parked != o.permits);
        let before = active(entry);
        update(entry);
        self.active_owners = self.active_owners - before + active(entry);
        if entry.permits == 0 && entry.parked == 0 && entry.waiting == 0 {
            self.owners.swap_remove(index);
        }
    }

    /// Live shared permits owned by `owner`.
    fn permits_owned_by(&self, owner: std::thread::ThreadId) -> usize {
        self.owners
            .iter()
            .find(|o| o.thread == owner)
            .map_or(0, |o| o.permits)
    }

    /// The requester has already incremented `waiting`, so its own permits
    /// and those of every other queued writer are blocked. Other owners
    /// must have parked every live permit, even between native blocks.
    fn all_permits_blocked(&self) -> bool {
        debug_assert_eq!(
            self.active_owners == 0,
            self.owners
                .iter()
                .all(|owner| owner.waiting > 0 || owner.parked == owner.permits)
        );
        self.active_owners == 0
    }

    /// Total live shared permits (the `in_block` invariant).
    fn total_permits(&self) -> usize {
        self.owners.iter().map(|o| o.permits).sum()
    }

    /// Fairness rule: while any window is queued, a block boundary must hand
    /// the gate to it rather than start another block. This is the queue
    /// itself, not a side effect of some other counter.
    fn window_has_priority(&self) -> bool {
        !self.window_waiters.is_empty()
    }

    fn writer_can_check_blocks(&self) -> bool {
        !self.exclusive && self.window_has_priority() && self.all_permits_blocked()
    }
}

impl ExecutorGate {
    const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(GateState {
                owners: Vec::new(),
                active_owners: 0,
                exclusive: false,
                window_waiters: std::collections::VecDeque::new(),
            }),
            quiesced: std::sync::Condvar::new(),
            resumed: std::sync::Condvar::new(),
            holder_released: std::sync::Condvar::new(),
            closed: std::sync::atomic::AtomicU32::new(0),
            in_block: [const { PaddedCounter::new() }; IN_BLOCK_STRIPES],
        }
    }

    fn in_block_sum(&self) -> usize {
        self.in_block
            .iter()
            .map(|c| c.0.load(AtomicOrdering::SeqCst))
            .sum()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Publish `closed` from the mutex-protected state. Callers hold the gate
    /// mutex; `SeqCst` pairs with the fast path's increment-then-recheck so a
    /// block never runs beside a granted window.
    fn publish_closed(&self, state: &GateState) {
        let closed = state.exclusive || state.window_has_priority();
        // Preserve an armed wakeup across queue changes until readers resume.
        let value = if closed {
            self.closed.load(AtomicOrdering::Relaxed).max(1)
        } else {
            0
        };
        self.closed.store(value, AtomicOrdering::SeqCst);
    }

    fn writer_must_wait(&self, state: &GateState) -> bool {
        if state.exclusive || !state.all_permits_blocked() {
            // Holder release, parking and permit drop already wake writers.
            return true;
        }
        // Arm before scanning: either the scan sees the decrement or the
        // last exit sees the arm and takes the mutex before notifying.
        self.closed.store(WAITING_FOR_BLOCKS, AtomicOrdering::SeqCst);
        self.in_block_sum() > 0
    }

    /// All queued writers already count as blocked, so they share the same
    /// admission predicate. Wake one only once every other slice has parked
    /// or exited. The winner still checks the block counters under the lock.
    fn unlock_and_wake_writer(&self, state: std::sync::MutexGuard<'_, GateState>) {
        let ready = state.writer_can_check_blocks();
        // The waiter releases this same mutex when it sleeps. A racing
        // admission can make the wake redundant; every waiter rechecks.
        drop(state);
        if ready {
            self.quiesced.notify_one();
        }
    }

    #[inline]
    fn leave_block(&self, stripe: usize) {
        let previous = self.in_block[stripe].0.fetch_sub(1, AtomicOrdering::SeqCst);
        if previous == 1 && self.closed.load(AtomicOrdering::SeqCst) == WAITING_FOR_BLOCKS {
            self.notify_block_exit();
        }
    }

    /// Wake a queued window after the last in-flight block left. Taking the
    /// mutex closes the check-then-sleep window on the waiter side.
    fn notify_block_exit(&self) {
        let state = self.lock();
        self.unlock_and_wake_writer(state);
    }
}

use std::sync::atomic::Ordering as AtomicOrdering;

static EXECUTOR_GATE: ExecutorGate = ExecutorGate::new();

/// Shared service dispatches running outside translated blocks on a
/// [`SharedPermit`]. The scheduler pump checks this before queuing an
/// exclusive window so a long GPU or file service does not close the gate and
/// park every direct worker until it returns.
static SHARED_SERVICE_ACTIVE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub(crate) struct SharedServiceGuard;

impl SharedServiceGuard {
    pub(crate) fn enter() -> Self {
        SHARED_SERVICE_ACTIVE.fetch_add(1, AtomicOrdering::AcqRel);
        Self
    }
}

impl Drop for SharedServiceGuard {
    fn drop(&mut self) {
        SHARED_SERVICE_ACTIVE.fetch_sub(1, AtomicOrdering::Release);
    }
}

pub(crate) fn shared_service_active() -> bool {
    SHARED_SERVICE_ACTIVE.load(AtomicOrdering::Acquire) != 0
}

/// How long a shared slice waits for quiescence before it retries the
/// instruction on a later slice ([`ExclusiveWindow::enter`]).
const EXCLUSIVE_WINDOW_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// How long the scheduler pump waits for quiescence before skipping its
/// periodic turn. Short enough that a racing config/mapping operation never
/// freezes direct workers for long.
const PUMP_WINDOW_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2);

/// How long any body waits on the gate before giving up. Every wait related
/// to an exclusive window (admission, block entry, and resuming after a window
/// gave up) is bounded by this, so a stuck window holder cannot stall a body
/// forever: it gets [`GateWait::Retry`] and leaves the slice to be retried.
const GATE_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// The named give-up outcome of a bounded gate wait: a window held the gate
/// past [`GATE_WAIT_TIMEOUT`]. The caller must leave without running
/// translated code or touching guest memory, and let the slice be retried.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GateWait {
    Retry,
}

thread_local! {
    /// Depth of exclusive windows held by this thread (a service may re-enter
    /// guest code, whose nested shared slice must not wait on its own gate).
    static EXCLUSIVE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A shared slice's presence in the gate, held for the whole slice.
pub(crate) struct SharedPermit {
    /// Thread that owns the slice, recorded so the gate can tell this
    /// thread's references from another thread's when a window is requested.
    owner: std::thread::ThreadId,
    // Stripe collisions are supported. Keep the same counter for the whole
    // slice, but always consult the executing thread for reentrancy.
    stripe: usize,
}

impl SharedPermit {
    /// Join the gate as a shared slice. A new slice waits while an exclusive
    /// window is queued or held, exactly like a block: the window lends
    /// `&mut GuestMemory` derived from this shared reference, and a slice
    /// that got in early could touch memory outside a block (block lookup,
    /// decode and compile all read guest code) before its first
    /// [`Self::enter_block`]. A nested slice on the window's own thread
    /// bypasses the wait, as in `enter_block`, so re-entered guest code
    /// cannot deadlock on its own window.
    ///
    /// The wait is bounded by [`GATE_WAIT_TIMEOUT`]: a window that never
    /// releases yields [`GateWait::Retry`] instead of hanging the body.
    fn enter() -> Result<Self, GateWait> {
        let owner = std::thread::current().id();
        let stripe = current_stripe();
        let mut state = EXECUTOR_GATE.lock();
        if (state.exclusive || state.window_has_priority())
            && EXCLUSIVE_DEPTH.with(std::cell::Cell::get) == 0
        {
            let deadline = std::time::Instant::now() + GATE_WAIT_TIMEOUT;
            while state.exclusive || state.window_has_priority() {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(GateWait::Retry);
                }
                state = EXECUTOR_GATE
                    .resumed
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        state.update_owner(owner, |o| o.permits += 1);
        Ok(Self { owner, stripe })
    }

    /// Mark the start of one native block call. Waits while an exclusive
    /// window is queued or held by another thread (writer priority keeps the
    /// exclusive requester from starving), then joins the in-block count.
    ///
    /// The wait is bounded by [`GATE_WAIT_TIMEOUT`]: if a window is still held
    /// when it expires, this returns [`GateWait::Retry`] with the parked
    /// credit withdrawn, and the caller must not run the block.
    pub(crate) fn enter_block(&self) -> Result<BlockPermit, GateWait> {
        let stripe = self.stripe;
        // Fast path: no window held or queued. The increment-then-recheck
        // sequence is the Dekker pair with `ExclusiveWindow::enter`: a window
        // either sees this block in `in_block` or this block sees `closed`.
        if EXECUTOR_GATE.closed.load(AtomicOrdering::Acquire) != 0
            && EXCLUSIVE_DEPTH.with(std::cell::Cell::get) == 0
        {
            return self.enter_block_slow();
        }
        EXECUTOR_GATE.in_block[stripe]
            .0
            .fetch_add(1, AtomicOrdering::SeqCst);
        if EXECUTOR_GATE.closed.load(AtomicOrdering::SeqCst) != 0
            && EXCLUSIVE_DEPTH.with(std::cell::Cell::get) == 0
        {
            EXECUTOR_GATE.leave_block(stripe);
            return self.enter_block_slow();
        }
        Ok(BlockPermit {
            stripe: Some(stripe),
        })
    }

    /// Slow block entry when a window is held or queued, or after the fast
    /// path backed out on a closed gate. Publishes this slice as parked so a
    /// queued window can be granted, and bounds the wait like every other
    /// gate wait.
    fn enter_block_slow(&self) -> Result<BlockPermit, GateWait> {
        let mut state = EXECUTOR_GATE.lock();
        if (state.exclusive || state.window_has_priority())
            && EXCLUSIVE_DEPTH.with(std::cell::Cell::get) == 0
        {
            let deadline = std::time::Instant::now() + GATE_WAIT_TIMEOUT;
            // A spurious wake or another writer overtaking the broadcast
            // doesn't end this park. Keep one credit until admission or retry.
            state.update_owner(self.owner, |o| o.parked += 1);
            if state.writer_can_check_blocks() {
                // Stay locked until wait_timeout atomically releases the
                // mutex so we cannot miss the writer's resume broadcast.
                EXECUTOR_GATE.quiesced.notify_one();
            }
            while state.exclusive || state.window_has_priority() {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    state.update_owner(self.owner, |o| o.parked -= 1);
                    return Err(GateWait::Retry);
                }
                state = EXECUTOR_GATE
                    .resumed
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            state.update_owner(self.owner, |o| o.parked -= 1);
        }
        let stripe = self.stripe;
        // Increment while holding the mutex: a window waiter checking
        // `in_block_sum() == 0` under the same mutex cannot observe the parked
        // decrement above before this block is counted.
        EXECUTOR_GATE.in_block[stripe]
            .0
            .fetch_add(1, AtomicOrdering::SeqCst);
        // Every counted block belongs to a live shared slice. A block that
        // outlived its permit would let the gate grant an exclusive window
        // while translated code still runs.
        debug_assert!(
            EXECUTOR_GATE.in_block_sum() <= state.total_permits(),
            "a shared block ran without its slice's live permit"
        );
        Ok(BlockPermit {
            stripe: Some(stripe),
        })
    }
}

impl Drop for SharedPermit {
    fn drop(&mut self) {
        let mut state = EXECUTOR_GATE.lock();
        state.update_owner(self.owner, |o| o.permits -= 1);
        EXECUTOR_GATE.unlock_and_wake_writer(state);
    }
}

/// One block's presence in the gate; dropping it is the block boundary.
pub(crate) struct BlockPermit {
    /// Stripe index if this permit joined the in-block count. The exclusive
    /// handle has no gate, so it hands out an uncounted permit (`None`) to
    /// keep the block entry outcome uniform.
    stripe: Option<usize>,
}

impl Drop for BlockPermit {
    fn drop(&mut self) {
        let Some(stripe) = self.stripe else {
            return;
        };
        EXECUTOR_GATE.leave_block(stripe);
    }
}

/// One exclusive window; dropping it lets blocks resume.
pub(crate) struct ExclusiveWindow {
    reentrant: bool,
}

impl ExclusiveWindow {
    /// Bounded wait for quiescence: a slice that cannot get the window
    /// within [`EXCLUSIVE_WINDOW_TIMEOUT`] gives up (returns `None`) and the
    /// guest instruction is retried on a later, usually serial, slice. That
    /// turns a possible deadlock (a service needing another guest thread's
    /// progress while the gate holds that thread at a block boundary) into
    /// a retry instead of a hang.
    ///
    /// Quiescence means no block is running *and* every shared permit on
    /// another thread is idle: its slice is parked at a block entry (it left
    /// translated code and waits for its next block) or is itself waiting for
    /// a window. A body runs continuously now - it holds its permit from
    /// creation until it exits and only parks when the gate makes it - so a
    /// permit that is neither parked nor a waiter is still live and blocks
    /// the window: the window waits for it to park or exit, or times out. A
    /// permit outside a block can also be running dispatcher reads (block
    /// lookup, decode, compile) through its `&GuestMemory`, so reaching a
    /// block boundary alone is not quiescence; being parked is. Permits
    /// owned by the requesting thread do not count: a shared slice that needs
    /// a service callout must not wait on itself, and the window is reentrant
    /// for it.
    pub(crate) fn enter() -> Option<Self> {
        Self::enter_bounded(EXCLUSIVE_WINDOW_TIMEOUT, false)
    }

    /// Optimistic window for the scheduler pump. It skips when another
    /// window is already queued or a shared service dispatch is active, and
    /// withdraws after at most [`PUMP_WINDOW_TIMEOUT`] instead of parking
    /// every direct worker behind a long service call.
    pub(crate) fn enter_pump() -> Option<Self> {
        if shared_service_active() {
            return None;
        }
        Self::enter_bounded(PUMP_WINDOW_TIMEOUT, true)
    }

    /// Allow a rare diagnostic read to queue behind shared dispatches.
    /// Require normal quiescence, but spend only the short pump budget.
    pub(crate) fn enter_diagnostic() -> Option<Self> {
        Self::enter_bounded(PUMP_WINDOW_TIMEOUT, false)
    }

    fn enter_bounded(
        timeout: std::time::Duration,
        pump: bool,
    ) -> Option<Self> {
        let depth = EXCLUSIVE_DEPTH.with(std::cell::Cell::get);
        if depth > 0 {
            EXCLUSIVE_DEPTH.with(|d| d.set(depth + 1));
            return Some(Self { reentrant: true });
        }
        let owner = std::thread::current().id();
        let mut state = EXECUTOR_GATE.lock();
        if pump
            && (state.exclusive
                || state.window_has_priority()
                || shared_service_active())
        {
            return None;
        }
        state.update_owner(owner, |o| o.waiting += 1);
        state.window_waiters.push_back(owner);
        // Close the fast path before checking `in_block`, so a block that has
        // not yet started sees the window and parks.
        EXECUTOR_GATE.publish_closed(&state);
        // If this request blocked the last live slice, it can acquire the
        // window itself below. Release or withdrawal wakes the next writer.
        let deadline = std::time::Instant::now() + timeout;
        // Avoid reading every stripe while another slice is still active.
        // Once parked, retain the SeqCst check paired with fast block entry.
        while EXECUTOR_GATE.writer_must_wait(&state) {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() || (pump && shared_service_active()) {
                // Give up: withdraw this request from both accounts.
                state.update_owner(owner, |o| o.waiting -= 1);
                state.window_waiters.retain(|waiter| *waiter != owner);
                EXECUTOR_GATE.publish_closed(&state);
                // Another queued window may have been granted while this one
                // waited. Its holder was allowed to proceed because this
                // thread counted as blocked, so this thread must stay blocked
                // until that window is released instead of resuming code
                // beside it. That wait is bounded too: on a second expiry the
                // named `None` outcome is returned and every caller leaves the
                // slice without touching guest memory.
                let resume_deadline = std::time::Instant::now() + GATE_WAIT_TIMEOUT;
                while state.exclusive {
                    let remaining =
                        resume_deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return None;
                    }
                    state = EXECUTOR_GATE
                        .holder_released
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                if state.window_has_priority() {
                    EXECUTOR_GATE.unlock_and_wake_writer(state);
                } else {
                    drop(state);
                    EXECUTOR_GATE.resumed.notify_all();
                }
                return None;
            }
            state = EXECUTOR_GATE
                .quiesced
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        // Postcondition of the wait above: the window is granted only once
        // no translated block runs. A block still running would make the
        // exclusive `&mut GuestMemory` alias it with no quiescence.
        debug_assert_eq!(
            EXECUTOR_GATE.in_block_sum(),
            0,
            "exclusive window granted while translated code ran"
        );
        state.update_owner(owner, |o| o.waiting -= 1);
        state.window_waiters.retain(|waiter| *waiter != owner);
        state.exclusive = true;
        EXECUTOR_GATE.publish_closed(&state);
        drop(state);
        EXCLUSIVE_DEPTH.with(|d| d.set(1));
        Some(Self { reentrant: false })
    }
}

// A completed window may have replaced a region, changed protection or
// reclaimed sparse pages. Nested windows also invalidate the caller's hints.
static MAPPING_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn refresh_block_mappings(generation: &mut u64, hint: &mut crate::memory::SharedPageHint) {
    let current = MAPPING_GENERATION.load(AtomicOrdering::Acquire);
    if current != *generation || current == u64::MAX {
        *hint = Default::default();
        *generation = current;
    }
}

impl Drop for ExclusiveWindow {
    fn drop(&mut self) {
        // Exclusive windows are serialized. Saturation disables reuse.
        let old = MAPPING_GENERATION.load(AtomicOrdering::Relaxed);
        MAPPING_GENERATION.store(old.saturating_add(1), AtomicOrdering::Release);
        let depth = EXCLUSIVE_DEPTH.with(std::cell::Cell::get);
        EXCLUSIVE_DEPTH.with(|d| d.set(depth.saturating_sub(1)));
        if self.reentrant {
            return;
        }
        let mut state = EXECUTOR_GATE.lock();
        state.exclusive = false;
        EXECUTOR_GATE.publish_closed(&state);
        let resume_readers = !state.window_has_priority();
        // Release the mutex before broadcasting so the first awakened
        // reader can enter while the remaining readers are being woken.
        // Both wait loops recheck their predicates under this mutex if
        // another window queues or acquires it before the broadcast.
        EXECUTOR_GATE.unlock_and_wake_writer(state);
        EXECUTOR_GATE.holder_released.notify_all();
        if resume_readers {
            EXECUTOR_GATE.resumed.notify_all();
        }
    }
}

impl<'a> GuestAccess<'a> {
    /// A shared handle over `memory` for one guest thread. Returns
    /// [`GateWait::Retry`] when a window keeps the gate past the bound.
    pub(crate) fn shared(memory: &'a GuestMemory) -> Result<Self, GateWait> {
        let permit = SharedPermit::enter()?;
        Ok(Self::Shared {
            memory,
            shared: SharedMemory::new(memory),
            _permit: permit,
        })
    }

    /// The read-only view in both modes (the exclusive arm reborrows).
    pub(crate) fn read(&self) -> &GuestMemory {
        match self {
            Self::Exclusive(memory) => memory,
            Self::Shared { memory, .. } => memory,
        }
    }

    /// The region-locked byte view in both modes. A shared slice returns the
    /// handle its permit already covers; the exclusive arm wraps its own
    /// memory, where no other slice runs and the per-region locks are
    /// uncontended. Callers that only read and write guest pointers through
    /// this view do not need an [`ExclusiveWindow`].
    pub(crate) fn shared_memory(&self) -> SharedMemory<'_> {
        match self {
            Self::Exclusive(memory) => SharedMemory::new(memory),
            Self::Shared { shared, .. } => *shared,
        }
    }

    /// Read bytes; works in both modes (`GuestMemory` reads take `&self`).
    pub(crate) fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        match self {
            Self::Exclusive(memory) => memory.read_bytes(address, dst),
            Self::Shared { shared, .. } => shared.read_bytes(address, dst),
        }
    }

    /// Write bytes; the exclusive path is unchanged, the shared path takes
    /// each touched region's write lock.
    pub(crate) fn write_bytes(&mut self, address: u64, src: &[u8]) -> Result<(), MemoryError> {
        match self {
            Self::Exclusive(memory) => memory.write_bytes(address, src),
            Self::Shared { shared, .. } => shared.write_bytes(address, src),
        }
    }

    pub(crate) fn read_u64(&self, address: u64) -> Result<u64, MemoryError> {
        let mut buf = [0u8; 8];
        self.read_bytes(address, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    pub(crate) fn read_u32(&self, address: u64) -> Result<u32, MemoryError> {
        let mut buf = [0u8; 4];
        self.read_bytes(address, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    pub(crate) fn write_u64(&mut self, address: u64, value: u64) -> Result<(), MemoryError> {
        self.write_bytes(address, &value.to_le_bytes())
    }

    /// Run `run` for an exclusive window over the memory.
    ///
    /// The default single-executor path always succeeds and runs with no
    /// lock. A shared slice joins the quiescence gate first: every other
    /// shared slice is held out of translated code and parked at a block
    /// entry (or is itself waiting for a window), so the `&mut GuestMemory`
    /// it lends never runs beside translated code or beside another thread's
    /// dispatcher reads. The gate is reentrant for the thread that holds it
    /// (a service that re-enters guest code), and windows are serialized
    /// among themselves.
    ///
    /// The callers are the operations that genuinely need the exclusive view:
    /// service callouts (import trampolines and registered host services),
    /// exception dispatch, and loader-style diagnostics. Translated code never
    /// takes a window mid-block: a helper that needs one records a pending
    /// exclusive retry and the dispatcher runs the instruction at the next
    /// block boundary (see `BlockContext::pending_exclusive`).
    #[allow(invalid_reference_casting)] // the quiescence gate above makes the window exclusive
    pub(crate) fn with_exclusive<R>(
        &mut self,
        run: impl FnOnce(&mut GuestMemory) -> R,
    ) -> Option<R> {
        match self {
            Self::Exclusive(memory) => Some(run(memory)),
            Self::Shared { memory, .. } => {
                let window = ExclusiveWindow::enter()?;
                // SAFETY: for the window's duration the gate keeps every
                // other shared slice out of translated code and parked at a
                // block entry (or waiting for a window), and windows are
                // serialized, so no translated code, no other exclusive user
                // and no dispatcher read from another thread touches the
                // memory while `run` does. `UnsafeCell::raw_get` is the
                // interior-mutability escape the aliasing lint names: the
                // memory is not declared in an `UnsafeCell` today, so turning
                // this thread's own live `&` (and the idle `&` a parked slice
                // keeps) into `&mut` stays the concurrent executor's
                // documented remaining aliasing caveat
                // (`docs/executor-design.md`) - the gate makes it exclusive
                // across threads in fact, not yet in the type system.
                let cell = std::ptr::from_ref(*memory).cast::<std::cell::UnsafeCell<GuestMemory>>();
                let memory: &mut GuestMemory =
                    unsafe { &mut *std::cell::UnsafeCell::raw_get(cell) };
                let result = run(memory);
                drop(window);
                Some(result)
            }
        }
    }

    /// Enter one native block call. The exclusive handle has no gate and gets
    /// an uncounted permit; a shared handle returns [`GateWait::Retry`] when a
    /// window keeps the gate past the bound.
    pub(crate) fn enter_block(&self) -> Result<BlockPermit, GateWait> {
        match self {
            Self::Exclusive(_) => Ok(BlockPermit { stripe: None }),
            Self::Shared { _permit, .. } => _permit.enter_block(),
        }
    }
}

#[cfg(test)]
mod access_tests {
    #[test]
    fn writer_handoff_requires_a_queue_no_holder_and_full_parking() {
        let mut state = GateState::default();
        let owner = std::thread::current().id();
        assert!(!state.writer_can_check_blocks());
        state.window_waiters.push_back(owner);
        state.exclusive = true;
        assert!(!state.writer_can_check_blocks());
        state.exclusive = false;
        state.update_owner(owner, |o| o.permits = 2);
        state.update_owner(owner, |o| o.parked = 1);
        assert!(!state.writer_can_check_blocks());
        state.update_owner(owner, |o| o.waiting = 1);
        assert!(state.writer_can_check_blocks());
        state.update_owner(owner, |o| o.waiting = 0);
        assert!(!state.writer_can_check_blocks());
    }

    #[test]
    fn last_permit_drop_wakes_sleeping_writer_after_unlock() {
        let gate = ExecutorGate::new();
        let mut state = gate.lock();
        state.window_waiters.push_back(std::thread::current().id());
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut state = gate.lock();
                state.update_owner(std::thread::current().id(), |o| o.permits -= 1);
                gate.unlock_and_wake_writer(state);
            });
            // The reader cannot drop its permit until the wait releases the lock.
            state.update_owner(reader.thread().id(), |o| o.permits = 1);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !state.owners.is_empty() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let (next, timeout) = gate.quiesced.wait_timeout(state, remaining).unwrap();
                assert!(!timeout.timed_out());
                state = next;
            }
        });
    }

    #[test]
    fn gate_tracks_partial_parking_writer_withdrawal_and_owner_removal() {
        let mut state = GateState::default();
        let a = std::thread::current().id();
        let b = std::thread::spawn(|| std::thread::current().id())
            .join()
            .unwrap();
        state.update_owner(a, |o| o.permits += 2);
        state.update_owner(b, |o| o.permits += 1);
        state.update_owner(a, |o| o.parked += 1);
        assert_eq!(state.active_owners, 2);
        state.update_owner(a, |o| o.waiting += 1);
        assert!(!state.all_permits_blocked());
        state.update_owner(b, |o| o.parked += 1);
        assert!(state.all_permits_blocked());
        state.update_owner(a, |o| o.waiting -= 1);
        assert!(!state.all_permits_blocked());
        state.update_owner(a, |o| o.permits -= 1);
        assert!(state.all_permits_blocked());
        state.update_owner(a, |o| o.parked -= 1);
        state.update_owner(a, |o| o.permits -= 1);
        assert!(state.all_permits_blocked());
        state.update_owner(b, |o| o.parked -= 1);
        assert!(!state.all_permits_blocked());
        state.update_owner(b, |o| o.permits -= 1);
        assert!(state.owners.is_empty());
        assert!(state.all_permits_blocked());
    }

    #[test]
    fn writer_arms_block_wakeup_only_after_permits_quiesce() {
        let gate = ExecutorGate::new();
        let owner = std::thread::current().id();
        let mut state = gate.lock();
        state.update_owner(owner, |o| o.permits = 1);
        state.window_waiters.push_back(owner);
        gate.publish_closed(&state);
        gate.in_block[0].0.fetch_add(1, AtomicOrdering::SeqCst);
        assert!(gate.writer_must_wait(&state));
        assert_eq!(gate.closed.load(Ordering::SeqCst), 1);
        state.update_owner(owner, |o| o.parked = 1);
        assert!(gate.writer_must_wait(&state));
        gate.publish_closed(&state);
        assert_eq!(gate.closed.load(Ordering::SeqCst), WAITING_FOR_BLOCKS);
        std::thread::scope(|scope| {
            scope.spawn(|| gate.leave_block(0));
            let (state, timeout) = gate
                .quiesced
                .wait_timeout_while(state, Duration::from_secs(5), |s| gate.writer_must_wait(s))
                .unwrap();
            assert!(!timeout.timed_out());
            assert_eq!(gate.in_block_sum(), 0);
            drop(state);
        });
        let mut state = gate.lock();
        state.window_waiters.clear();
        gate.publish_closed(&state);
        assert_eq!(gate.closed.load(Ordering::SeqCst), 0);
    }

    #[test]
    #[ignore = "manual release timing of exits racing writer admission"]
    fn closed_gate_exit_timing() {
        let gate = ExecutorGate::new();
        let owner = std::thread::current().id();
        {
            let mut state = gate.lock();
            state.update_owner(owner, |o| o.permits = 1);
            state.window_waiters.push_back(owner);
            gate.publish_closed(&state);
        }
        let mut samples = Vec::new();
        for _ in 0..11 {
            let start = Instant::now();
            for _ in 0..100_000 {
                gate.in_block[0].0.fetch_add(1, AtomicOrdering::SeqCst);
                gate.leave_block(0);
            }
            samples.push(start.elapsed().as_nanos() as f64 / 100_000.0);
            assert_eq!(gate.in_block_sum(), 0);
        }
        samples.sort_by(f64::total_cmp);
        println!("closed exit median {} ns", samples[5]);
    }
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// The gate is process-global, so these tests take turns: a bounded wait
    /// in one test must not expire because a peer test holds a window.
    static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The gate is process-global and other tests use it too, so wait for a
    /// window the test owns instead of assuming an idle gate.
    fn exclusive_window() -> ExclusiveWindow {
        loop {
            if let Some(window) = ExclusiveWindow::enter() {
                return window;
            }
        }
    }

    #[test]
    fn shared_mappings_expire_on_nested_exclusive_window() {
        let _serial = serial();
        let _outer = exclusive_window();
        let mut generation = MAPPING_GENERATION.load(Ordering::Acquire);
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 64, crate::memory::MemoryPermissions::READ_WRITE).unwrap();
        let mut hint = crate::memory::SharedPageHint::default();
        // SAFETY: the test holds the outer window and uses one live mapping.
        unsafe {
            SharedMemory::new(&memory).write_scalar_with_hint(&mut hint, 0x1000, &[42]).unwrap();
            refresh_block_mappings(&mut generation, &mut hint);
            assert!(hint.read(0x1000, &mut [0]));
        }
        drop(exclusive_window());
        refresh_block_mappings(&mut generation, &mut hint);
        // SAFETY: memory is still alive; any stale hit is a test failure.
        assert!(!unsafe { hint.read(0x1000, &mut [0]) });
    }

    #[test]
    fn nested_blocks_share_a_stripe_but_leave_independently() {
        let _serial = serial();
        let _window = exclusive_window();
        let outer = SharedPermit::enter().unwrap();
        let inner = SharedPermit::enter().unwrap();
        let stripe = current_stripe();
        let count = || EXECUTOR_GATE.in_block[stripe].0.load(Ordering::SeqCst);
        let first = outer.enter_block().unwrap();
        let second = inner.enter_block().unwrap();
        assert_eq!(count(), 2);
        drop(first);
        assert_eq!(count(), 1);
        drop(second);
        assert_eq!(count(), 0);
    }

    #[test]
    fn existing_permit_can_reenter_under_a_new_window() {
        let _serial = serial();
        let permit = SharedPermit::enter().unwrap();
        let _window = exclusive_window();
        let block = permit.enter_block().unwrap();
        assert_eq!(block.stripe, Some(current_stripe()));
    }

    /// A shared slice created while an exclusive window is held must wait.
    /// The window lends `&mut GuestMemory` derived from the shared reference,
    /// and a slice that got in early touches memory outside a block (block
    /// lookup, decode and compile all read guest code) before its first
    /// `enter_block`, so the gate must cover the slice's whole life, not just
    /// its blocks.
    #[test]
    fn shared_access_waits_for_an_exclusive_window() {
        let _serial = serial();
        let window = exclusive_window();
        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _permit = SharedPermit::enter().expect("shared access");
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a shared access started while an exclusive window was held"
        );
        drop(window);
        rx.recv_timeout(Duration::from_secs(20))
            .expect("shared access never started after the window was released");
        waiter.join().unwrap();
    }

    /// The window's own thread re-enters guest code from a service, so a
    /// nested shared slice must not wait on the window it is running under
    /// (that would deadlock: the window cannot be released until the nested
    /// slice returns).
    #[test]
    fn shared_access_on_the_window_thread_does_not_wait_for_itself() {
        let _serial = serial();
        let window = exclusive_window();
        let _permit = SharedPermit::enter().expect("shared access");
        drop(window);
    }

    /// A shared permit held by another thread keeps that thread's
    /// `&GuestMemory` alive even outside a block, so a window must not be
    /// entered while it exists. The window's bounded wait then gives up.
    #[test]
    fn exclusive_window_waits_for_another_threads_shared_access() {
        let _serial = serial();
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let reader = std::thread::spawn(move || {
            let _permit = SharedPermit::enter().expect("shared access");
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(20));
        });
        held_rx.recv_timeout(Duration::from_secs(20)).unwrap();

        assert!(
            ExclusiveWindow::enter().is_none(),
            "an exclusive window ran while another thread held a shared access"
        );

        release_tx.send(()).unwrap();
        reader.join().unwrap();
        // Once the foreign permit is gone a window can be taken again.
        drop(exclusive_window());
    }

    /// The requesting thread's own permit must not count as foreign
    /// ownership, or a shared slice that needs a service callout would wait
    /// on itself. Other tests share the gate, so retry rather than assume a
    /// single attempt is uncontended.
    #[test]
    fn exclusive_window_ignores_its_own_threads_shared_access() {
        let _serial = serial();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let permit = SharedPermit::enter().expect("shared access");
            if let Some(window) = ExclusiveWindow::enter() {
                drop(window);
                drop(permit);
                return;
            }
            drop(permit);
            assert!(
                Instant::now() < deadline,
                "a thread's own shared permit blocked its exclusive window"
            );
            std::thread::yield_now();
        }
    }

    /// Two free bodies (shared slices executing translated code) run at the
    /// same time, and neither holds an exclusive window while it runs.
    ///
    /// Each body takes a shared permit and a block permit, then keeps its
    /// block until both bodies have entered one and the test releases them.
    /// If blocks were serialized by a global rendezvous, or an exclusive
    /// window were in the way, the second body would park at `enter_block`
    /// and the first would never see it enter, so the bounded receive fails.
    /// While both blocks are held an exclusive window must be refused:
    /// granting one would hand out `&mut GuestMemory` beside running
    /// translated code.
    #[test]
    fn two_free_bodies_run_concurrently_without_an_exclusive_window() {
        let _serial = serial();
        let memory = GuestMemory::new();
        let (entered_tx, entered_rx) = mpsc::channel::<&'static str>();
        let released = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));

        std::thread::scope(|scope| {
            for name in ["first", "second"] {
                let entered_tx = entered_tx.clone();
                let released = Arc::clone(&released);
                let memory = &memory;
                scope.spawn(move || {
                    let access = GuestAccess::shared(memory).expect("shared access");
                    let _block = access
                        .enter_block()
                        .expect("a shared handle has a block permit");
                    // Independent observation: the exclusive depth is
                    // thread-local and only a thread that took a window sets
                    // it, so zero here means this body holds no window.
                    debug_assert_eq!(
                        EXCLUSIVE_DEPTH.with(std::cell::Cell::get),
                        0,
                        "{name} free body held an exclusive window"
                    );
                    entered_tx.send(name).unwrap();
                    let (lock, condvar) = &*released;
                    let mut done = lock.lock().unwrap();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !*done {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        assert!(!remaining.is_zero(), "{name} free body was never released");
                        done = condvar.wait_timeout(done, remaining).unwrap().0;
                    }
                });
            }
            // Both bodies must be inside a block at once: each keeps its
            // block until released, so two entries prove overlap.
            for _ in 0..2 {
                entered_rx
                    .recv_timeout(Duration::from_secs(20))
                    .expect("a free body never ran beside its peer");
            }
            assert!(
                ExclusiveWindow::enter().is_none(),
                "an exclusive window was granted while two free bodies ran"
            );
            let (lock, condvar) = &*released;
            *lock.lock().unwrap() = true;
            condvar.notify_all();
        });
    }

    /// One body runs continuously: it takes a shared permit and stays inside
    /// a block until the test releases it, never returning to a scheduler. A
    /// window request must be refused (its bounded wait gives up) for as long
    /// as the body runs, because granting it would hand out `&mut
    /// GuestMemory` beside translated code. Once the body ends a window can
    /// be taken.
    #[test]
    fn exclusive_window_is_refused_until_a_long_running_body_ends() {
        let _serial = serial();
        let (started_tx, started_rx) = mpsc::channel();
        let (end_tx, end_rx) = mpsc::channel::<()>();
        let body = std::thread::spawn(move || {
            let permit = SharedPermit::enter().expect("shared access");
            let block = permit.enter_block().expect("block permit");
            started_tx.send(()).unwrap();
            let _ = end_rx.recv_timeout(Duration::from_secs(20));
            drop(block);
        });
        started_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the body never entered its block");
        assert!(
            ExclusiveWindow::enter().is_none(),
            "an exclusive window was granted while a continuously running body held a block"
        );
        end_tx.send(()).unwrap();
        body.join().unwrap();
        // Once the body has exited, a window can be taken.
        drop(exclusive_window());
    }

    /// Fairness under a looping body: once a window is queued, the next block
    /// boundary hands the gate to it. The body loops through blocks and is
    /// released one block at a time; after the request is queued at most the
    /// block already in flight may complete before the body parks and the
    /// window is granted. Repeated rounds show the queued window always wins
    /// over a body that keeps re-entering blocks.
    #[test]
    fn queued_window_is_granted_at_the_next_block_boundary_while_a_body_loops() {
        let _serial = serial();
        const ROUNDS: usize = 3;

        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let stop = Arc::new(AtomicBool::new(false));
        let completed = Arc::new(AtomicUsize::new(0));

        let body = {
            let stop = Arc::clone(&stop);
            let completed = Arc::clone(&completed);
            std::thread::spawn(move || {
                let permit = SharedPermit::enter().expect("shared access");
                while !stop.load(Ordering::Acquire) {
                    let block = permit.enter_block().expect("block permit");
                    if entered_tx.send(()).is_err() {
                        break;
                    }
                    let _ = release_rx.recv_timeout(Duration::from_secs(20));
                    drop(block);
                    completed.fetch_add(1, Ordering::SeqCst);
                    if done_tx.send(()).is_err() {
                        break;
                    }
                }
            })
        };

        let deadline = Instant::now() + Duration::from_secs(20);
        for round in 0..ROUNDS {
            let mut before;
            let window = loop {
                entered_rx
                    .recv_timeout(Duration::from_secs(20))
                    .expect("the looping body never entered a block");
                // The body holds this block until released, so the completion
                // count is stable while the window request is queued.
                before = completed.load(Ordering::Acquire);
                let (window_tx, window_rx) = mpsc::channel();
                let requester = std::thread::spawn(move || {
                    window_tx.send(ExclusiveWindow::enter()).unwrap();
                });
                let requester_id = requester.thread().id();
                // Synchronize on this request entering the queue (not on the
                // gate's own answer); the assertion below uses the body's
                // completion counter.
                loop {
                    let queued = EXECUTOR_GATE
                        .lock()
                        .window_waiters
                        .iter()
                        .any(|waiter| *waiter == requester_id);
                    if queued {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "round {round}: the window request was never queued"
                    );
                    std::thread::yield_now();
                }
                release_tx.send(()).unwrap();
                done_rx
                    .recv_timeout(Duration::from_secs(20))
                    .expect("the looping body never left its block");
                let result = window_rx
                    .recv_timeout(Duration::from_secs(20))
                    .expect("round {round}: the window request never finished");
                requester.join().unwrap();
                match result {
                    Some(window) => break window,
                    None => {
                        // Another test's long-running body may have held the
                        // gate past this request's timeout; retry once the
                        // looping body is back inside a block.
                        assert!(
                            Instant::now() < deadline,
                            "round {round}: no queued window was ever granted"
                        );
                    }
                }
            };
            let after = completed.load(Ordering::Acquire);
            assert!(
                after - before <= 1,
                "round {round}: the queued window waited for {} block entries, expected at most the one in flight",
                after - before
            );
            drop(window);
        }

        stop.store(true, Ordering::Release);
        release_tx.send(()).ok();
        body.join().unwrap();
    }

    /// A window holder that does not release must not hang a body at
    /// admission: `SharedPermit::enter` gives up with `GateWait::Retry`
    /// within the bound instead of waiting forever.
    #[test]
    fn a_held_window_bounds_shared_admission() {
        let _serial = serial();
        let window = exclusive_window();
        let (outcome_tx, outcome_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let started = Instant::now();
            let outcome = SharedPermit::enter();
            outcome_tx
                .send((outcome.is_err(), started.elapsed()))
                .unwrap();
        });
        let (retried, elapsed) = outcome_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("admission never returned while a window was held");
        drop(window);
        waiter.join().unwrap();
        assert!(
            retried,
            "shared admission waited unbounded while a window was held"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "shared admission waited {elapsed:?} for the gate"
        );
    }

    /// A window holder that does not release must not hang a body at a block
    /// boundary either: a body that is already parked gives up with
    /// `GateWait::Retry` within the bound instead of waiting forever.
    #[test]
    fn a_held_window_bounds_block_entry() {
        let _serial = serial();
        let (in_block_tx, in_block_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (outcome_tx, outcome_rx) = mpsc::channel();

        let body = std::thread::spawn(move || {
            let permit = SharedPermit::enter().expect("shared access before the window");
            let block = permit.enter_block().expect("first block");
            in_block_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(20));
            drop(block);
            let started = Instant::now();
            let outcome = permit.enter_block();
            outcome_tx
                .send((outcome.is_err(), started.elapsed()))
                .unwrap();
            // Keep the permit alive until the window is released.
            let _ = release_rx.recv_timeout(Duration::from_secs(20));
        });

        in_block_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the body never entered its first block");
        let (window_tx, window_rx) = mpsc::channel();
        let (release_window_tx, release_window_rx) = mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let window = ExclusiveWindow::enter();
            window_tx.send(window.is_some()).unwrap();
            let _ = release_window_rx.recv_timeout(Duration::from_secs(20));
            drop(window);
        });

        // A spawned holder may not have run yet. Re-entering before it
        // queues would leave the body holding a second block during recv.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !EXECUTOR_GATE
            .lock()
            .window_waiters
            .contains(&holder.thread().id())
        {
            assert!(Instant::now() < deadline, "the holder never queued");
            std::thread::yield_now();
        }
        release_tx.send(()).unwrap();
        assert!(
            window_rx
                .recv_timeout(Duration::from_secs(20))
                .expect("the window request never returned"),
            "the queued window was not granted"
        );

        let (retried, elapsed) = outcome_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("block entry never returned while a window was held");
        release_window_tx.send(()).unwrap();
        holder.join().unwrap();
        release_tx.send(()).unwrap();
        body.join().unwrap();

        assert!(
            retried,
            "block entry waited unbounded while a window was held"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "block entry waited {elapsed:?} for the gate"
        );
    }

    /// Bounded concurrency stress: readers cycle shared permits (each a live
    /// `&GuestMemory`) while one writer repeatedly takes exclusive windows.
    /// Whenever a window is entered, no reader may be active and no second
    /// window may overlap; the writer must make progress and the run must
    /// stop on its own.
    #[test]
    fn bounded_concurrent_windows_never_alias_shared_access() {
        let _serial = serial();
        const READERS: usize = 3;
        const WINDOWS: usize = 3;

        let readers_active = Arc::new(AtomicUsize::new(0));
        let window_active = Arc::new(AtomicBool::new(false));
        let windows_taken = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let mut readers = Vec::new();
        for _ in 0..READERS {
            let readers_active = Arc::clone(&readers_active);
            let stop = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let _permit = SharedPermit::enter().expect("shared access");
                    readers_active.fetch_add(1, Ordering::SeqCst);
                    std::thread::yield_now();
                    readers_active.fetch_sub(1, Ordering::SeqCst);
                }
            }));
        }

        let writer = {
            let readers_active = Arc::clone(&readers_active);
            let window_active = Arc::clone(&window_active);
            let windows_taken = Arc::clone(&windows_taken);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(20);
                let mut failure = None;
                while windows_taken.load(Ordering::Acquire) < WINDOWS {
                    let permit = SharedPermit::enter().expect("shared access");
                    let Some(window) = ExclusiveWindow::enter() else {
                        drop(permit);
                        if Instant::now() >= deadline {
                            failure = Some("no exclusive window made progress");
                            break;
                        }
                        std::thread::yield_now();
                        continue;
                    };
                    // Independent observation, not the gate's own answer:
                    // readers only publish while their permit is held.
                    let aliased = readers_active.load(Ordering::SeqCst) != 0;
                    let overlapped = window_active.swap(true, Ordering::SeqCst);
                    window_active.store(false, Ordering::SeqCst);
                    windows_taken.fetch_add(1, Ordering::AcqRel);
                    drop(window);
                    drop(permit);
                    if aliased {
                        failure = Some("exclusive window overlapped a shared reader");
                        break;
                    }
                    if overlapped {
                        failure = Some("two exclusive windows overlapped");
                        break;
                    }
                }
                stop.store(true, Ordering::Release);
                failure
            })
        };

        let failure = writer.join().unwrap();
        stop.store(true, Ordering::Release);
        for reader in readers {
            reader.join().unwrap();
        }
        if let Some(message) = failure {
            panic!("{message}");
        }
        assert_eq!(windows_taken.load(Ordering::Acquire), WINDOWS);
    }
}
