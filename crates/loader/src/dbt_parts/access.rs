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
    /// Shared slices currently executing translated code.
    in_block: usize,
    /// An exclusive window is held.
    exclusive: bool,
    /// Exclusive windows queued (blocks are held back for them).
    exclusive_waiters: usize,
}

impl ExecutorGate {
    const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(GateState {
                shared: 0,
                in_block: 0,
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
    _private: (),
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
        Self { _private: () }
    }

    /// Mark the start of one native block call. Waits while an exclusive
    /// window is queued or held by another thread (writer priority keeps the
    /// exclusive requester from starving), then joins the in-block count.
    pub(crate) fn enter_block(&self) -> BlockPermit {
        let mut state = EXECUTOR_GATE.lock();
        if EXCLUSIVE_DEPTH.with(std::cell::Cell::get) == 0 {
            while state.exclusive || state.exclusive_waiters > 0 {
                state = EXECUTOR_GATE
                    .resumed
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
        state.in_block += 1;
        BlockPermit { _private: () }
    }
}

impl Drop for SharedPermit {
    fn drop(&mut self) {
        let mut state = EXECUTOR_GATE.lock();
        state.shared -= 1;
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
    fn enter() -> Option<Self> {
        let depth = EXCLUSIVE_DEPTH.with(std::cell::Cell::get);
        if depth > 0 {
            EXCLUSIVE_DEPTH.with(|d| d.set(depth + 1));
            return Some(Self { reentrant: true });
        }
        let mut state = EXECUTOR_GATE.lock();
        state.exclusive_waiters += 1;
        let deadline = std::time::Instant::now() + EXCLUSIVE_WINDOW_TIMEOUT;
        while state.exclusive || state.in_block > 0 {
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
    /// shared slice is held at a block boundary for the window, so the
    /// `&mut GuestMemory` it lends never runs beside translated code. The
    /// gate is reentrant for the thread that holds it (a service that
    /// re-enters guest code), and windows are serialized among themselves.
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
                // SAFETY: the gate holds every other shared slice at a block
                // boundary for the window's duration, and windows are
                // serialized, so no translated code and no other exclusive
                // user touches the memory while `run` does. The `&GuestMemory`
                // references other slices still hold are idle for that
                // duration. `UnsafeCell::raw_get` is the interior-mutability
                // escape the aliasing lint names: the memory is not declared
                // in an `UnsafeCell` today, so turning a live `&` into `&mut`
                // stays the concurrent executor's documented remaining
                // aliasing caveat (`docs/executor-design.md`) - the gate
                // makes it exclusive in fact, not yet in the type system.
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
    use std::sync::mpsc;
    use std::time::Duration;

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
}
