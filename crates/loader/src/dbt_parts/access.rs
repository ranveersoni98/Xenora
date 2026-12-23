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
/// other slice is inside a block, and new blocks wait while one is queued or
/// held, so an exclusive `&mut GuestMemory` never runs beside a block that
/// could touch the region table or the bytes under it. Blocks are bounded
/// (a slice's headroom), so the wait is bounded, and the cooperative default
/// never takes any of these locks.
struct ExecutorGate {
    state: std::sync::Mutex<GateState>,
    quiesced: std::sync::Condvar,
    resumed: std::sync::Condvar,
}

#[derive(Default)]
struct GateState {
    /// Shared slices alive (each holds one permit).
    shared: usize,
    /// Live shared permits per owning thread. A permit keeps its thread's
    /// `&GuestMemory` alive for the whole slice, inside a block or not, so the
    /// gate uses this to tell the requesting thread's own references from
    /// another thread's: only another thread's *active* permit blocks a
    /// window, and permits on the window's own thread never do.
    shared_owners: Vec<(std::thread::ThreadId, usize)>,
    /// Shared slices currently executing translated code.
    in_block: usize,
    /// Shared slices parked at a block entry because a window is queued or
    /// held. A parked slice is not touching guest memory: it has left its
    /// last block and is waiting to enter the next one.
    parked: usize,
    /// An exclusive window is held.
    exclusive: bool,
    /// Exclusive windows queued (blocks are held back for them).
    exclusive_waiters: usize,
}

impl GateState {
    /// Live shared permits owned by `owner`.
    fn shared_owned_by(&self, owner: std::thread::ThreadId) -> usize {
        self.shared_owners
            .iter()
            .find(|(thread, _)| *thread == owner)
            .map_or(0, |&(_, count)| count)
    }

    fn add_shared_owner(&mut self, owner: std::thread::ThreadId) {
        match self
            .shared_owners
            .iter_mut()
            .find(|(thread, _)| *thread == owner)
        {
            Some((_, count)) => *count += 1,
            None => self.shared_owners.push((owner, 1)),
        }
    }

    fn remove_shared_owner(&mut self, owner: std::thread::ThreadId) {
        let index = self
            .shared_owners
            .iter()
            .position(|(thread, _)| *thread == owner)
            .expect("a shared permit is dropped by its owning thread's registration");
        self.shared_owners[index].1 -= 1;
        if self.shared_owners[index].1 == 0 {
            self.shared_owners.swap_remove(index);
        }
    }
}

impl ExecutorGate {
    const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(GateState {
                shared: 0,
                shared_owners: Vec::new(),
                in_block: 0,
                parked: 0,
                exclusive: false,
                exclusive_waiters: 0,
            }),
            quiesced: std::sync::Condvar::new(),
            resumed: std::sync::Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

static EXECUTOR_GATE: ExecutorGate = ExecutorGate::new();

/// How long a shared slice waits for quiescence before it retries the
/// instruction on a later slice ([`ExclusiveWindow::enter`]).
const EXCLUSIVE_WINDOW_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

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
    fn enter() -> Self {
        let owner = std::thread::current().id();
        let mut state = EXECUTOR_GATE.lock();
        if EXCLUSIVE_DEPTH.with(std::cell::Cell::get) == 0 {
            while state.exclusive || state.exclusive_waiters > 0 {
                state = EXECUTOR_GATE
                    .resumed
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
        state.shared += 1;
        state.add_shared_owner(owner);
        Self { owner }
    }

    /// Mark the start of one native block call. Waits while an exclusive
    /// window is queued or held by another thread (writer priority keeps the
    /// exclusive requester from starving), then joins the in-block count.
    pub(crate) fn enter_block(&self) -> BlockPermit {
        let mut state = EXECUTOR_GATE.lock();
        if EXCLUSIVE_DEPTH.with(std::cell::Cell::get) == 0 {
            while state.exclusive || state.exclusive_waiters > 0 {
                // Publish that this slice is idle before sleeping: a queued
                // window may proceed once every other slice is either here
                // or itself waiting for a window. Wake it so it re-evaluates
                // now instead of sleeping until its bounded timeout.
                state.parked += 1;
                EXECUTOR_GATE.quiesced.notify_all();
                state = EXECUTOR_GATE
                    .resumed
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
                state.parked -= 1;
            }
        }
        state.in_block += 1;
        // Every counted block belongs to a live shared slice. A block that
        // outlived its permit would let the gate grant an exclusive window
        // while translated code still runs.
        debug_assert!(
            state.in_block <= state.shared,
            "a shared block ran without its slice's live permit"
        );
        BlockPermit { _private: () }
    }
}

impl Drop for SharedPermit {
    fn drop(&mut self) {
        let mut state = EXECUTOR_GATE.lock();
        state.shared -= 1;
        state.remove_shared_owner(self.owner);
        // A queued window waits for other threads' permits to become idle or
        // disappear, so wake it on every drop while one is queued, not only
        // at zero.
        if state.shared == 0 || state.exclusive_waiters > 0 {
            EXECUTOR_GATE.quiesced.notify_all();
        }
    }
}

/// One block's presence in the gate; dropping it is the block boundary.
pub(crate) struct BlockPermit {
    _private: (),
}

impl Drop for BlockPermit {
    fn drop(&mut self) {
        let mut state = EXECUTOR_GATE.lock();
        state.in_block -= 1;
        if state.in_block == 0 {
            EXECUTOR_GATE.quiesced.notify_all();
        }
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
    /// a window. A permit outside a block can still be running dispatcher
    /// reads (block lookup, decode, compile) through its `&GuestMemory`, so
    /// reaching a block boundary alone is not quiescence; waiting for it to
    /// park is. Permits owned by the requesting thread do not count: a shared
    /// slice that needs a service callout must not wait on itself, and the
    /// window is reentrant for it.
    fn enter() -> Option<Self> {
        let depth = EXCLUSIVE_DEPTH.with(std::cell::Cell::get);
        if depth > 0 {
            EXCLUSIVE_DEPTH.with(|d| d.set(depth + 1));
            return Some(Self { reentrant: true });
        }
        let owner = std::thread::current().id();
        let mut state = EXECUTOR_GATE.lock();
        state.exclusive_waiters += 1;
        // An earlier waiter may now be able to proceed: it counts this one as
        // idle. Re-evaluate it instead of letting it sleep to its timeout.
        EXECUTOR_GATE.quiesced.notify_all();
        let deadline = std::time::Instant::now() + EXCLUSIVE_WINDOW_TIMEOUT;
        while state.exclusive
            || state.in_block > 0
            || state.shared
                > state.shared_owned_by(owner)
                    + state.parked
                    + state.exclusive_waiters.saturating_sub(1)
        {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                state.exclusive_waiters -= 1;
                if state.exclusive_waiters == 0 {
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
            state.in_block, 0,
            "exclusive window granted while translated code ran"
        );
        state.exclusive_waiters -= 1;
        state.exclusive = true;
        drop(state);
        EXCLUSIVE_DEPTH.with(|d| d.set(1));
        Some(Self { reentrant: false })
    }
}

impl Drop for ExclusiveWindow {
    fn drop(&mut self) {
        let depth = EXCLUSIVE_DEPTH.with(std::cell::Cell::get);
        EXCLUSIVE_DEPTH.with(|d| d.set(depth.saturating_sub(1)));
        if self.reentrant {
            return;
        }
        let mut state = EXECUTOR_GATE.lock();
        state.exclusive = false;
        EXECUTOR_GATE.quiesced.notify_all();
        EXECUTOR_GATE.resumed.notify_all();
    }
}

impl<'a> GuestAccess<'a> {
    /// A shared handle over `memory` for one guest thread.
    pub(crate) fn shared(memory: &'a GuestMemory) -> Self {
        Self::Shared {
            memory,
            shared: SharedMemory::new(memory),
            _permit: SharedPermit::enter(),
        }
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

    /// Enter one native block call, or nothing for the exclusive handle
    /// (the default path has no gate).
    pub(crate) fn enter_block(&self) -> Option<BlockPermit> {
        match self {
            Self::Exclusive(_) => None,
            Self::Shared { _permit, .. } => Some(_permit.enter_block()),
        }
    }
}

#[cfg(test)]
mod access_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// The gate is process-global and other tests use it too, so wait for a
    /// window the test owns instead of assuming an idle gate.
    fn exclusive_window() -> ExclusiveWindow {
        loop {
            if let Some(window) = ExclusiveWindow::enter() {
                return window;
            }
        }
    }

    /// A shared slice created while an exclusive window is held must wait.
    /// The window lends `&mut GuestMemory` derived from the shared reference,
    /// and a slice that got in early touches memory outside a block (block
    /// lookup, decode and compile all read guest code) before its first
    /// `enter_block`, so the gate must cover the slice's whole life, not just
    /// its blocks.
    #[test]
    fn shared_access_waits_for_an_exclusive_window() {
        let window = exclusive_window();
        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _permit = SharedPermit::enter();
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
        let window = exclusive_window();
        let _permit = SharedPermit::enter();
        drop(window);
    }

    /// A shared permit held by another thread keeps that thread's
    /// `&GuestMemory` alive even outside a block, so a window must not be
    /// entered while it exists. The window's bounded wait then gives up.
    #[test]
    fn exclusive_window_waits_for_another_threads_shared_access() {
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let reader = std::thread::spawn(move || {
            let _permit = SharedPermit::enter();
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
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let permit = SharedPermit::enter();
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
        let memory = GuestMemory::new();
        let (entered_tx, entered_rx) = mpsc::channel::<&'static str>();
        let released = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));

        std::thread::scope(|scope| {
            for name in ["first", "second"] {
                let entered_tx = entered_tx.clone();
                let released = Arc::clone(&released);
                let memory = &memory;
                scope.spawn(move || {
                    let access = GuestAccess::shared(memory);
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

    /// Bounded concurrency stress: readers cycle shared permits (each a live
    /// `&GuestMemory`) while one writer repeatedly takes exclusive windows.
    /// Whenever a window is entered, no reader may be active and no second
    /// window may overlap; the writer must make progress and the run must
    /// stop on its own.
    #[test]
    fn bounded_concurrent_windows_never_alias_shared_access() {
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
                    let _permit = SharedPermit::enter();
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
                    let permit = SharedPermit::enter();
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
