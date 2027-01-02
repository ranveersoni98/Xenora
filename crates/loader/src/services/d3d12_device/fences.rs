fn new_fence(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // CXIX: bounded process-local fence policy.
    let local_shared = std::env::var_os("XENORA_CXIX_LOCAL_SHARED_FENCE").is_some_and(|v| v == "1");
    let trace = std::env::var_os("XENORA_CXIX_FENCE_TRACE").is_some();
    if trace {
        eprintln!(
            "[phoenix-cxix] CreateFence this={:#x} initial={} flags={:#x} iid={:02x?} out={:?}",
            a.rcx,
            a.rdx,
            a.r8 as u32,
            read_iid(m, a.r9),
            a.get(4, m)
        );
    }
    let result = cxix_new_fence_local(state, objects, vt, a, m, local_shared);
    if trace {
        eprintln!(
            "[phoenix-cxix] CreateFence result={result:?} object={:?} local_shared={local_shared}",
            a.get(4, m)
                .ok()
                .filter(|p| *p != 0)
                .and_then(|p| m.read_u64(p).ok())
        );
    }
    result
}

fn cxix_new_fence_local(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
    local_shared: bool,
) -> Result<u64, ExitReason> {
    let out = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 {
        return Ok(INVALID);
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    let requested = read_iid(m, a.r9)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if requested != Some(FENCE) {
        return Ok(NO_INTERFACE);
    }
    // Only a local synchronization object is implemented; exported/shared
    // handles, cross-adapter fences and non-monitored fences remain unsupported.
    let flags = a.r8 as u32;
    if (flags != 0 && !(local_shared && flags == 1)) || a.rdx == u64::MAX {
        return Ok(UNSUPPORTED);
    }
    let mut o = objects.lock().unwrap();
    let Some(d) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    if d.kind != Kind::Device {
        return Ok(INVALID);
    }
    if d.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let mut g = state.graphics.lock().unwrap();
    let Ok(h) = g.create_fence(d.handle, a.rdx) else {
        return Ok(UNSUPPORTED);
    };
    match allocate(m, &mut o, Kind::Fence, h, Some(a.rcx), vt) {
        Ok(Some(at)) => {
            m.write_u64(out, at).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            g.destroy_fence(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}
fn map_graphics_sync_error(err: GraphicsError) -> u64 {
    match err {
        GraphicsError::FenceLimitExceeded => OUT_OF_MEMORY,
        GraphicsError::Unsupported(_) => UNSUPPORTED,
        _ => INVALID,
    }
}

/// Wakeable registration behind a null-event fence park, keyed like
/// `SCHEDULER_FENCE_CELLS` by the identity of the state's graphics
/// context (a `Weak` upgrade plus pointer equality, pruned on each use,
/// so a later context reusing a dropped allocation cannot match).
/// One synthetic manual-reset event per (fence, target value): any
/// graphics poll site that observes the fence reached signals it
/// through the ordinary guest-event path, releasing every thread
/// parked on that pair. `tebs` are the parked callers identified by
/// `null_event_caller_teb`; `fallback` records that at least one
/// unidentifiable caller may be parked, in which case the synthetic
/// handle is retained until an unidentified caller completes.
struct NullEventFenceWait {
    graphics: std::sync::Weak<Mutex<crate::graphics::GraphicsContext>>,
    fence: GraphicsHandle,
    value: u64,
    event: u64,
    waitable: Arc<Mutex<super::events::Waitable>>,
    tebs: Vec<u64>,
    fallback: bool,
}

static NULL_EVENT_FENCE_WAITS: Mutex<Vec<NullEventFenceWait>> = Mutex::new(Vec::new());

/// The TEB of the guest thread executing this service call, when it can
/// be identified from this layer. The signature carries no TEB/CPU, but
/// the scheduler takes the running thread's `CpuState` out of the table
/// for the slice, so exactly one entry has `cpu == None` while a slice
/// runs (the scheduler's one host thread); a direct invocation with a
/// single attached thread (tests) identifies by elimination. Anything
/// else (parallel slices, several candidates) is unidentified and the
/// caller falls back to registration-only release. `GuestThread.teb`
/// is private to the threads module, so the TEB is paired with the
/// thread id by zipping `threads.keys()` with `thread_tebs()`, which
/// iterate the same `BTreeMap` in the same order under one lock.
fn null_event_caller_teb(state: &ServicesState) -> Option<u64> {
    let table = state.threads.lock().unwrap();
    let teb_of = |id: u32, tebs: &[u64]| {
        table
            .threads
            .keys()
            .position(|key| *key == id)
            .and_then(|index| tebs.get(index).copied())
    };
    let running: Vec<u32> = table
        .threads
        .iter()
        .filter(|(_, thread)| thread.cpu.is_none())
        .map(|(id, _)| *id)
        .collect();
    if running.len() == 1 {
        return teb_of(running[0], &table.thread_tebs());
    }
    if table.threads.len() == 1 {
        let id = *table.threads.keys().next()?;
        return teb_of(id, &table.thread_tebs());
    }
    None
}

/// Drop synthetic registrations for graphics contexts that are gone and
/// for this context whose identified waiters have all ended (a thread
/// terminated while parked), removing their guest handles. Lock order:
/// the registry lock first, the object-table lock only after it is
/// dropped; callers hold no other lock. The graphics-side registration
/// for a pruned entry drains harmlessly on the next poll (the handle
/// lookup then simply fails).
fn sweep_null_event_waits(state: &ServicesState) {
    let live = state.threads.lock().unwrap().thread_tebs();
    let graphics = Arc::downgrade(&state.graphics);
    let mut pruned = Vec::new();
    {
        let mut waits = NULL_EVENT_FENCE_WAITS.lock().unwrap();
        let mut kept = Vec::with_capacity(waits.len());
        for mut entry in std::mem::take(&mut *waits) {
            if !std::sync::Weak::ptr_eq(&entry.graphics, &graphics) {
                if entry.graphics.upgrade().is_some() {
                    kept.push(entry);
                }
                continue;
            }
            entry.tebs.retain(|teb| live.contains(teb));
            if entry.tebs.is_empty() && !entry.fallback {
                pruned.push(entry.event);
            } else {
                kept.push(entry);
            }
        }
        *waits = kept;
    }
    if !pruned.is_empty() {
        let mut objects = state.objects.lock().unwrap();
        for handle in pruned {
            objects.handles.remove(&handle);
        }
    }
}

/// Get or create the synthetic event for `(fence, value)` in this
/// state's graphics context, returning its guest handle and waitable.
/// `None` only when the guest handle table is full.
fn null_event_wait_registration(
    state: &ServicesState,
    fence: GraphicsHandle,
    value: u64,
) -> Option<(u64, Arc<Mutex<super::events::Waitable>>)> {
    let graphics = Arc::downgrade(&state.graphics);
    let mut waits = NULL_EVENT_FENCE_WAITS.lock().unwrap();
    waits.retain(|entry| entry.graphics.upgrade().is_some());
    if let Some(entry) = waits.iter().find(|entry| {
        std::sync::Weak::ptr_eq(&entry.graphics, &graphics)
            && entry.fence == fence
            && entry.value == value
    }) {
        return Some((entry.event, Arc::clone(&entry.waitable)));
    }
    let waitable = Arc::new(Mutex::new(super::events::Waitable::Event {
        manual_reset: true,
        signaled: false,
        pending: 0,
        pulse_epoch: 0,
    }));
    let event = {
        let mut objects = state.objects.lock().unwrap();
        let handle = objects.next_handle()?;
        objects.insert_handle(
            handle,
            super::GuestObject::Waitable {
                state: Arc::clone(&waitable),
                access: super::events::EVENT_ALL_ACCESS,
            },
        );
        handle
    };
    if std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
        eprintln!(
            "[event-trace] fence_null_event_registered handle={event:#x} ptr={waitable:p} fence={fence:?} value={value}"
        );
    }
    waits.push(NullEventFenceWait {
        graphics,
        fence,
        value,
        event,
        waitable: Arc::clone(&waitable),
        tebs: Vec::new(),
        fallback: false,
    });
    Some((event, waitable))
}

/// Record `caller` as a waiter on the `(fence, value)` registration.
fn note_null_event_waiter(
    state: &ServicesState,
    fence: GraphicsHandle,
    value: u64,
    caller: Option<u64>,
) {
    let graphics = Arc::downgrade(&state.graphics);
    let mut waits = NULL_EVENT_FENCE_WAITS.lock().unwrap();
    let Some(entry) = waits.iter_mut().find(|entry| {
        std::sync::Weak::ptr_eq(&entry.graphics, &graphics)
            && entry.fence == fence
            && entry.value == value
    }) else {
        return;
    };
    match caller {
        Some(teb) => {
            if !entry.tebs.contains(&teb) {
                entry.tebs.push(teb);
            }
        }
        None => entry.fallback = true,
    }
}

/// The synthetic waitable for `(fence, value)` in this context, if any.
fn null_event_waitable(
    state: &ServicesState,
    fence: GraphicsHandle,
    value: u64,
) -> Option<Arc<Mutex<super::events::Waitable>>> {
    let graphics = Arc::downgrade(&state.graphics);
    let waits = NULL_EVENT_FENCE_WAITS.lock().unwrap();
    waits
        .iter()
        .find(|entry| {
            std::sync::Weak::ptr_eq(&entry.graphics, &graphics)
                && entry.fence == fence
                && entry.value == value
        })
        .map(|entry| Arc::clone(&entry.waitable))
}

/// End this caller's park on `(fence, value)`: remove its scheduler
/// pending entry when that entry is the one recorded for this wait
/// (never a different wait the thread may have moved on to), and prune
/// the synthetic registration once no waiter remains. No-op when no
/// registration exists (the wait completed on first entry). Locks are
/// taken one at a time, never nested.
fn finish_null_event_wait(state: &ServicesState, fence: GraphicsHandle, value: u64) {
    let Some(waitable) = null_event_waitable(state, fence, value) else {
        return;
    };
    let caller = null_event_caller_teb(state);
    if let Some(teb) = caller {
        let mut table = state.threads.lock().unwrap();
        let ours = matches!(
            table.waits.get(&teb),
            Some(super::threads::Pending::Objects(wait))
                if wait.objects.len() == 1 && Arc::ptr_eq(&wait.objects[0], &waitable)
        );
        if ours {
            table.waits.remove(&teb);
        }
    }
    let graphics = Arc::downgrade(&state.graphics);
    let mut pruned = None;
    {
        let mut waits = NULL_EVENT_FENCE_WAITS.lock().unwrap();
        if let Some(position) = waits.iter().position(|entry| {
            std::sync::Weak::ptr_eq(&entry.graphics, &graphics)
                && entry.fence == fence
                && entry.value == value
        }) {
            let entry = &mut waits[position];
            match caller {
                Some(teb) => entry.tebs.retain(|waiter| *waiter != teb),
                None => entry.fallback = false,
            }
            if entry.tebs.is_empty() && !entry.fallback {
                pruned = Some(waits.swap_remove(position).event);
            }
        }
    }
    if let Some(handle) = pruned {
        state.objects.lock().unwrap().handles.remove(&handle);
    }
}

/// Park the calling guest thread on `(fence, value)` cooperatively:
/// sweep stale registrations, register the synthetic event with the
/// graphics fence, record a scheduler `Pending::Objects` on it for the
/// caller when identifiable, then recheck completion — the recheck
/// after recording is what makes a signal arriving between the first
/// check and the park unlosable (the larp `wait_while` predicate).
/// Returns `Ok(0)` when the recheck finds the fence reached, else
/// `GuestBlocked` with RIP left on the trampoline for re-dispatch.
fn park_null_event_fence_wait(
    state: &ServicesState,
    fence: GraphicsHandle,
    value: u64,
) -> Result<u64, ExitReason> {
    sweep_null_event_waits(state);
    let caller = null_event_caller_teb(state);
    if std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
        eprintln!(
            "[event-trace] fence_null_event_park fence={fence:?} value={value} caller={caller:x?}"
        );
    }
    let Some((event, waitable)) = null_event_wait_registration(state, fence, value) else {
        // Handle table full: no wakeable entry can be recorded, so
        // keep the previous plain park (release then rides the
        // scheduler's forced pass, as before this change).
        return Err(ExitReason::GuestBlocked);
    };
    {
        let mut graphics = state.graphics.lock().unwrap();
        // Best effort: a limit failure leaves the pending entry in
        // place for the forced/generation retries, exactly as a
        // plain park behaved.
        let _ = graphics.set_fence_event_on_completion(fence, value, event);
    }
    if let Some(teb) = caller {
        let pending = super::threads::Pending::Objects(super::threads::PendingWait {
            objects: vec![Arc::clone(&waitable)],
            pulse_epochs: vec![waitable.lock().unwrap().pulse_epoch()],
            all: false,
            deadline: None,
        });
        state.threads.lock().unwrap().waits.insert(teb, pending);
    }
    note_null_event_waiter(state, fence, value, caller);
    let completed = state.graphics.lock().unwrap().fence_completed_value(fence);
    match completed {
        Ok(done) if done >= value => {
            finish_null_event_wait(state, fence, value);
            Ok(0)
        }
        _ => Err(ExitReason::GuestBlocked),
    }
}

fn fence_event_trace_sample() -> bool {
    static ENABLED: std::sync::OnceLock<Option<std::sync::atomic::AtomicU64>> =
        std::sync::OnceLock::new();
    let counter = ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_FENCE_EVENT_TRACE")
            .map(|_| std::sync::atomic::AtomicU64::new(0))
    });
    let Some(counter) = counter else {
        return false;
    };
    let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    n <= 200 || n % 1000 == 0
}

fn fence_set_event(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
) -> Result<u64, ExitReason> {
    if a.rdx == u64::MAX {
        return Ok(UNSUPPORTED);
    }
    if a.r8 == 0 {
        let handle = {
            let o = objects.lock().unwrap();
            let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Fence) else {
                return Err(FAULT);
            };
            obj.handle
        };
        // Publish the scheduler fence-cell snapshot at this service
        // boundary so the scheduler pump writes current completed
        // values into slot-12 cells even when the last publish (a
        // slot-12 allocation) predates the latest signal.
        {
            let o = objects.lock().unwrap();
            publish_scheduler_fence_cells(state, &o);
        }
        // Settle first (the larp `wait_null_event_with` shape: check,
        // settle once without holding the waiter lock, then wait under a
        // rechecked predicate so no signal is lost between check and
        // park): poll ready fence events and signal them, then read the
        // completed value. The queued-job pumps that advance fences from
        // guest memory need the caller's `GuestMemory`, which this
        // signature does not carry (the `FenceSetEvent` trampoline drops
        // it in `command_method`); the scheduler pump runs those between
        // slices and polls fence events at the end of each pass, which
        // releases the entry recorded below.
        let (completed, ready) = {
            let mut g = state.graphics.lock().unwrap();
            let completed = g.fence_completed_value(handle);
            let ready = g.poll_ready_fence_events().unwrap_or_default();
            (completed, ready)
        };
        for ev in ready {
            super::events::signal_event_handle(state, ev);
        }
        match completed {
            Err(err) => {
                finish_null_event_wait(state, handle, a.rdx);
                return Ok(map_graphics_sync_error(err));
            }
            Ok(done) if done >= a.rdx => {
                finish_null_event_wait(state, handle, a.rdx);
                return Ok(0);
            }
            Ok(_) => {}
        }
        if state.hooks.is_attached() {
            // Cooperative park, native and non-native alike.
            // `park_null_event_fence_wait` records a wakeable entry
            // (a synthetic event registered with the graphics fence
            // plus, when the caller can be identified, a scheduler
            // `Pending::Objects` on it) so any fence signal that
            // reaches a poll site releases this thread: the poll
            // signals the synthetic event, which both satisfies the
            // scheduler's readiness probe and bumps the wake
            // generation through the hooks switch flag. Before this,
            // the park recorded nothing, so release depended on a
            // slot-12 cell change bumping the generation — a plain
            // cross-thread signal on a cell-less fence could leave
            // the thread parked forever while other threads kept
            // running (no forced pass ever fires). A native fence
            // parks the same way instead of host-waiting one second
            // and returning INVALID: its GPU completion is observed
            // by the scheduler pump's fence poll, which signals the
            // synthetic event. Re-entry re-checks the fence, so
            // parking is idempotent; an unreachable fence surfaces
            // as scheduler deadlock instead of a silent timeout.
            // Detached callers (tests, direct registry invocation)
            // fall through to the bounded wait below.
            return park_null_event_fence_wait(state, handle, a.rdx);
        }
        // Detached: no scheduler exists to park on, and no other
        // thread can advance this fence during the wait, so the
        // graphics layer reports the timeout promptly for a
        // non-native fence (previously it host-slept the full second
        // to the same outcome); a native fence still gets its
        // bounded host wait on the GPU event inside `wait_for_fence`.
        let wait_result = state.graphics.lock().unwrap().wait_for_fence(
            handle,
            a.rdx,
            std::time::Duration::from_secs(1),
        );
        let ready = state
            .graphics
            .lock()
            .unwrap()
            .poll_ready_fence_events()
            .unwrap_or_default();
        for ev in ready {
            super::events::signal_event_handle(state, ev);
        }
        return Ok(match wait_result {
            Ok(()) => 0,
            Err(err) => map_graphics_sync_error(err),
        });
    }
    if !super::events::validate_event_handle(state, a.r8) {
        return Ok(INVALID);
    }
    let mut ready_events = Vec::new();
    let result = {
        let o = objects.lock().unwrap();
        let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Fence) else {
            return Err(FAULT);
        };
        let mut g = state.graphics.lock().unwrap();
        match g.set_fence_event_on_completion(obj.handle, a.rdx, a.r8) {
            Ok(immediate) => {
                if fence_event_trace_sample() {
                    let completed = g.fence_completed_value(obj.handle).ok();
                    let next = g.poll_ready_fence_events().map(|v| v.len()).unwrap_or(0);
                    eprintln!(
                        "[fence-event-trace] register fence_guest={:#x} fence={:?} value={} event={:#x} immediate={immediate} completed={completed:?} poll_ready={next}",
                        a.rcx, obj.handle, a.rdx, a.r8
                    );
                }
                if immediate {
                    ready_events.push(a.r8);
                }
                if let Ok(mut polled) = g.poll_ready_fence_events() {
                    ready_events.append(&mut polled);
                }
                0
            }
            Err(err) => {
                if fence_event_trace_sample() {
                    eprintln!(
                        "[fence-event-trace] register-error fence_guest={:#x} fence={:?} value={} event={:#x} err={err:?}",
                        a.rcx, obj.handle, a.rdx, a.r8
                    );
                }
                map_graphics_sync_error(err)
            }
        }
    };
    for ev in ready_events {
        if fence_event_trace_sample() {
            eprintln!("[fence-event-trace] signal-ready event={ev:#x}");
        }
        super::events::signal_event_handle(state, ev);
    }
    // Publish the scheduler fence-cell snapshot at this boundary too:
    // registration may have found the fence already reached (events
    // signalled above), and the scheduler pump must be able to write
    // the current completed value into slot-12 cells without waiting
    // for the next slot-12 call.
    {
        let o = objects.lock().unwrap();
        publish_scheduler_fence_cells(state, &o);
    }
    Ok(result)
}

/// Write the current completed value into a fence's slot-12 cell, if one
/// has been allocated. No-op before the first slot-12 call. Returns
/// whether the cell changed, so callers wake address waiters only on an
/// actual publication (the reference model's store-then-WakeByAddressAll).
/// `u64::MAX` is the reserved sentinel and is never written; a cell still
/// holding it counts as unpublished, so the next real value overwrites it.
///
/// Publication is monotonic: a cell that already holds a value at or
/// above `value` is left alone. `value` is always a completed value
/// sampled earlier, and a concurrent signal (parallel wave workers) can
/// publish a newer one before the write lands; rewinding the cell would
/// then contradict the monotonic completed value (Apple: a shared event's
/// value "increases monotonically" and is only updated to a larger value)
/// and could re-park a woken `WaitOnAddress` waiter whose comparand is the
/// rewound value, losing its wake.
///
/// This is the synchronous refresh the CPU `FenceSignal` and `QueueSignal`
/// paths in `command_method` call after applying their signal and before
/// returning, so a guest thread rescheduling on another service call
/// always observes the signalled cell. No background follower thread is
/// needed (and none is added): Xenora runs guest threads cooperatively
/// on the scheduler's one host thread, so every event that can advance a
/// fence — a CPU/queue signal, a pump exit, the scheduler's turn-boundary
/// pump, or a fence service boundary — runs to completion on that same
/// thread before any guest thread can poll the cell again. Refreshing on
/// the applying thread is therefore fresher than a periodic follower
/// (zero stale window instead of up to one poll interval) with no
/// cross-thread arbitration over guest memory; the boundary syncs in
/// `sync_all_fence_cells` and the scheduler pump remain as backstops for
/// fences advanced by native GPU completion between service calls.
fn sync_fence_completed_cell(
    cell: Option<u64>,
    m: &mut GuestMemory,
    value: u64,
) -> Result<bool, ExitReason> {
    let Some(cell) = cell else {
        return Ok(false);
    };
    if value == u64::MAX {
        return Ok(false);
    }
    // Never rewind a published cell (see the monotonic publication note in
    // the doc comment). The sentinel is not a completed value, so a real
    // value still overwrites it.
    if m.read_u64(cell)
        .is_ok_and(|current| current != u64::MAX && current >= value)
    {
        return Ok(false);
    }
    m.write_u64(cell, value).map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

/// Snapshot `(graphics fence handle, slot-12 cell)` for every live fence
/// object that has allocated a cell. The caller must already hold the
/// objects lock; taking it inside would deadlock callers that do (the
/// command-method paths hold it across pump calls). No allocation when
/// no fence has a cell yet (an empty `Vec` from `collect` does not
/// allocate).
fn fence_cell_snapshot(objects: &Objects) -> Vec<(GraphicsHandle, u64)> {
    live_fence_cells(objects).to_vec()
}

// Pump calls far outnumber cell membership changes. Keep the table's
// iteration order and never cache the mutable completed values themselves.
fn live_fence_cells(objects: &Objects) -> &[(GraphicsHandle, u64)] {
    objects.4.get_or_init(|| {
        objects
            .0
            .values()
            .filter(|o| o.kind == Kind::Fence)
            .filter_map(|o| o.fence_completed_cell.map(|cell| (o.handle, cell)))
            .collect()
    })
}

// Scheduler bridge for slot-12 cells. The `Arc<Mutex<Objects>>` is captured
// only by the d3d12 service closures (`register_objects`); it is not stored
// in `ServicesState`, so the scheduler — which holds just the state — cannot
// snapshot the object table itself. Every slot-12 allocation and sync in
// this file therefore republishes the snapshot here, keyed by the identity
// of the state's graphics context. Identity is the `Weak` upgrade plus
// pointer equality, so an entry can never match a later context that
// reuses a dropped allocation's address, and dead entries are pruned on
// each publish/read. The cache lock is a leaf: publish takes it last,
// under the objects (and, in `sync_all_fence_cells`, graphics) locks, and
// the scheduler accessor drops it before the scheduler takes any other
// lock. The scheduler revalidates each published cell under the graphics
// lock before use (fence still exists, cell still mapped), so a release
// between publish and pump — which destroys the fence handle, never
// reused within a context — cannot make the pump write a freed cell.
struct SchedulerFenceCells {
    graphics: std::sync::Weak<Mutex<crate::graphics::GraphicsContext>>,
    cells: Vec<(GraphicsHandle, u64)>,
}

static SCHEDULER_FENCE_CELLS: Mutex<Vec<SchedulerFenceCells>> = Mutex::new(Vec::new());

fn publish_scheduler_fence_cells(state: &ServicesState, objects: &Objects) {
    let cells = fence_cell_snapshot(objects);
    let graphics = Arc::downgrade(&state.graphics);
    let mut cache = SCHEDULER_FENCE_CELLS.lock().unwrap();
    cache.retain(|entry| entry.graphics.upgrade().is_some());
    if let Some(entry) = cache
        .iter_mut()
        .find(|entry| std::sync::Weak::ptr_eq(&entry.graphics, &graphics))
    {
        entry.cells = cells;
    } else {
        cache.push(SchedulerFenceCells { graphics, cells });
    }
}

impl ServicesState {
    /// The slot-12 fence cells last published for this state's graphics
    /// context, or empty if no fence service call has published yet.
    /// Cheap per turn: one leaf lock, a clone of the live fence cells,
    /// no allocation while no fence has a cell.
    pub(crate) fn scheduler_fence_cell_snapshot(&self) -> Vec<(GraphicsHandle, u64)> {
        let graphics = Arc::downgrade(&self.graphics);
        let mut cache = SCHEDULER_FENCE_CELLS.lock().unwrap();
        cache.retain(|entry| entry.graphics.upgrade().is_some());
        cache
            .iter()
            .find(|entry| std::sync::Weak::ptr_eq(&entry.graphics, &graphics))
            .map(|entry| entry.cells.clone())
            .unwrap_or_default()
    }

    /// Fill `out` with the same cells `scheduler_fence_cell_snapshot`
    /// returns (`out` is cleared first; its capacity survives, so a
    /// caller reusing one buffer across turns allocates nothing in
    /// steady state and no intermediate `Vec` is cloned per turn).
    /// Same leaf cache lock and retain pruning as the snapshot above.
    pub(crate) fn fill_scheduler_fence_cell_snapshot(&self, out: &mut Vec<(GraphicsHandle, u64)>) {
        let graphics = Arc::downgrade(&self.graphics);
        let mut cache = SCHEDULER_FENCE_CELLS.lock().unwrap();
        cache.retain(|entry| entry.graphics.upgrade().is_some());
        out.clear();
        if let Some(entry) = cache
            .iter()
            .find(|entry| std::sync::Weak::ptr_eq(&entry.graphics, &graphics))
        {
            out.extend_from_slice(&entry.cells);
        }
    }
}

/// Write every live fence's current completed value into its slot-12
/// cell, if one has been allocated, waking address waiters only on cells
/// whose value actually changed (unchanged cells and the `u64::MAX`
/// sentinel are left alone). Idempotent; values are exactly what
/// FenceCompleted would return, only published sooner. No allocation.
/// This is the boundary backstop behind the synchronous per-signal
/// refresh in `sync_fence_completed_cell`.
///
/// Locking: takes the objects lock, then the graphics lock inside it —
/// the same objects-before-graphics order as `command_method` and
/// `release`, never the reverse. Callers must therefore hold neither
/// lock (callers already inside both, e.g. the command-method pump
/// sites, should instead snapshot with `fence_cell_snapshot` while
/// holding the objects lock and pass the slice to the pumps'
/// `*_pump_with_cells` variants). Holding the objects lock across the
/// writes also prevents a concurrent release from freeing a cell
/// between snapshot and write; a fence whose completed value can no
/// longer be read is skipped rather than failing the whole sync.
pub(super) fn sync_all_fence_cells(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    m: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let o = objects.lock().unwrap();
    let g = state.graphics.lock().unwrap();
    publish_scheduler_fence_cells(state, &o);
    let mut written = Vec::new();
    for &(handle, cell) in live_fence_cells(&o) {
        if let Ok(value) = g.fence_completed_value(handle)
            && sync_fence_completed_cell(Some(cell), m, value)?
        {
            written.push(cell);
        }
    }
    drop(g);
    drop(o);
    for cell in written {
        state.wake_address(cell, true);
    }
    Ok(())
}

/// Console fence slot 12: return the address of the per-fence 64-bit cell
/// holding the completed value, which the guest polls in memory. The cell
/// is allocated lazily on the first slot-12 call for a fence.
fn fence_completed_cell(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let (handle, existing, cells) = {
        let o = objects.lock().unwrap();
        let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Fence) else {
            return Err(FAULT);
        };
        (
            obj.handle,
            obj.fence_completed_cell,
            fence_cell_snapshot(&o),
        )
    };
    let (value, ready_events) = {
        let mut g = state.graphics.lock().unwrap();
        g.phoenix_v33_pump_with_cells(m, &cells).map_err(|e| {
            eprintln!("[PHOENIX-V33-PUMP] {e:?}");
            FAULT
        })?;
        g.phoenix_v36_pump_with_cells(m, &cells).map_err(|e| {
            eprintln!("[PHOENIX-V36-PUMP] {e:?}");
            FAULT
        })?;
        let value = g.fence_completed_value(handle).map_err(|_| FAULT)?;
        let ready_events = g.poll_ready_fence_events().unwrap_or_default();
        (value, ready_events)
    };
    for ev in ready_events {
        super::events::signal_event_handle(state, ev);
    }
    if let Some(cell) = existing {
        // Publish every fence's cell at this service boundary, not only
        // this one (superset of the single-cell sync; same values, and
        // the pump passes above already synced the entry snapshot).
        sync_all_fence_cells(state, objects, m)?;
        return Ok(cell);
    }
    let cell = m.map_com_object_allocation(8).map_err(|_| FAULT)?;
    // Arm the new cell with the fence's current (max already-signalled)
    // completed value, read after the pumps above on this same thread;
    // the `u64::MAX` sentinel is never written into a cell.
    if value != u64::MAX {
        if let Err(error) = m.write_u64(cell, value) {
            m.release_heap_allocation(PROCESS_HEAP, cell);
            return Err(ExitReason::MemoryFault(error));
        }
    }
    let mut o = objects.lock().unwrap();
    let Some(obj) = o.0.get_mut(&a.rcx).filter(|x| x.kind == Kind::Fence) else {
        m.release_heap_allocation(PROCESS_HEAP, cell);
        return Err(FAULT);
    };
    if let Some(existing) = obj.fence_completed_cell {
        m.release_heap_allocation(PROCESS_HEAP, cell);
        sync_fence_completed_cell(Some(existing), m, value)?;
        publish_scheduler_fence_cells(state, &o);
        return Ok(existing);
    }
    obj.fence_completed_cell = Some(cell);
    o.4.take();
    publish_scheduler_fence_cells(state, &o);
    Ok(cell)
}

#[cfg(test)]
mod fence_wait_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn fence_object(state: &ServicesState) -> (Mutex<Objects>, u64, GraphicsHandle) {
        let fence = {
            let mut g = state.graphics.lock().unwrap();
            let device = g.create_device().unwrap();
            g.create_fence(device, 0).unwrap()
        };
        let mut table = Objects::default();
        table.0.insert(
            0x50000,
            Object {
                kind: Kind::Fence,
                references: 1,
                handle: fence,
                parent: None,
                resource: None,
                rtv: None,
                descriptor_backing: None,
                fence_completed_cell: None,
                dxil_pipeline: None,
                dxil_mode: false,
                dxil_suppressed: false,
                multi_target: false,
                cxviii_queue_desc: None,
                cxx_list_desc: None,
                cxxviii_placed_desc: None,
                generic_resource_budgeted: false,
                clxxi_query_heap: None,
                clxxix_signature: None,
                clxxxvi_page_pools: ClxxxviPagePools::default(),
                clxvi_backing: None,
                phoenix_v28_callback: None,
                dxgi: None,
            },
        );
        (Mutex::new(table), 0x50000, fence)
    }

    fn null_event_args(fence_object: u64, value: u64) -> Win64Args {
        Win64Args {
            rcx: fence_object,
            rdx: value,
            r8: 0,
            r9: 0,
            rsp: 0,
        }
    }

    /// Attached to a scheduler, an unreached non-native fence must park
    /// cooperatively (GuestBlocked, promptly) instead of host-sleeping,
    /// and the retry after the signal lands must succeed. This is the
    /// shape the scheduler exercises: park, pump/signal elsewhere,
    /// re-dispatch the same call.
    #[test]
    fn null_event_wait_parks_cooperatively_when_attached() {
        let state = Arc::new(ServicesState::new(Arc::new(crate::MockClock::new(0))));
        let (objects, fence_object, fence) = fence_object(&state);
        let mut memory = GuestMemory::new();
        let cpu = crate::cpu::CpuState::new(0, 0);
        state.attach_scheduler(&cpu, &memory).unwrap();

        let started = Instant::now();
        let parked = fence_set_event(&state, &objects, &null_event_args(fence_object, 5));
        assert!(
            matches!(parked, Err(ExitReason::GuestBlocked)),
            "unreached fence must park cooperatively, got {parked:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "parked wait host-slept instead of returning promptly: {:?}",
            started.elapsed()
        );

        state
            .graphics
            .lock()
            .unwrap()
            .fence_signal(fence, 5)
            .unwrap();
        assert_eq!(
            fence_set_event(&state, &objects, &null_event_args(fence_object, 5)),
            Ok(0),
            "retry after the signal lands must complete the wait"
        );
        state.detach_scheduler(&mut memory, None);
    }

    /// Detached (no scheduler to park on), an unreached non-native fence
    /// keeps the previous guest-visible outcome — a mapped timeout
    /// HRESULT — but returns promptly instead of after a one-second
    /// host sleep that could change nothing.
    #[test]
    fn null_event_wait_detached_times_out_promptly() {
        let state = Arc::new(ServicesState::new(Arc::new(crate::MockClock::new(0))));
        let (objects, fence_object, _fence) = fence_object(&state);

        let started = Instant::now();
        let result = fence_set_event(&state, &objects, &null_event_args(fence_object, 5));
        assert_eq!(result, Ok(INVALID));
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "detached wait host-slept instead of returning promptly: {:?}",
            started.elapsed()
        );
    }

    /// The park must record a wakeable pending entry: a synthetic event
    /// registered with the graphics fence (one extra guest handle) and
    /// a scheduler `Pending::Objects` for the caller, so a fence signal
    /// releases the thread through the scheduler's readiness probe —
    /// without any slot-12 cell or wake-generation bump. Completion
    /// removes both the pending entry and the synthetic handle.
    #[test]
    fn null_event_park_records_wakeable_pending_entry() {
        use crate::services::threads::{Pending, WaitProbe};

        let state = Arc::new(ServicesState::new(Arc::new(crate::MockClock::new(0))));
        let (objects, fence_object, fence) = fence_object(&state);
        let mut memory = GuestMemory::new();
        let cpu = crate::cpu::CpuState::new(0, 0);
        let id = state.attach_scheduler(&cpu, &memory).unwrap();
        let handles_before = state.open_handle_count();

        let parked = fence_set_event(&state, &objects, &null_event_args(fence_object, 5));
        assert!(
            matches!(parked, Err(ExitReason::GuestBlocked)),
            "unreached fence must park, got {parked:?}"
        );
        // Re-parking (the scheduler re-dispatch) is idempotent: still
        // exactly one synthetic handle for this (fence, value).
        assert!(matches!(
            fence_set_event(&state, &objects, &null_event_args(fence_object, 5)),
            Err(ExitReason::GuestBlocked)
        ));
        assert_eq!(
            state.open_handle_count(),
            handles_before + 1,
            "park must record exactly one synthetic event registration"
        );

        let teb = state.threads.lock().unwrap().thread_tebs()[0];
        {
            let table = state.threads.lock().unwrap();
            assert!(
                matches!(table.waits.get(&teb), Some(Pending::Objects(wait)) if wait.objects.len() == 1),
                "park must record a Pending::Objects entry for the caller"
            );
            assert!(
                matches!(table.wait_probe_snapshot(id, 0), WaitProbe::NotReady),
                "unreached fence must not probe ready"
            );
        }

        // A plain cross-thread signal (no cell, no generation bump from
        // a cell sync): the graphics poll signals the synthetic event,
        // and the scheduler probe alone now sees the wait as ready.
        state
            .graphics
            .lock()
            .unwrap()
            .fence_signal(fence, 5)
            .unwrap();
        state.poll_ready_fence_events();
        {
            let table = state.threads.lock().unwrap();
            assert!(
                matches!(table.wait_probe_snapshot(id, 0), WaitProbe::Ready),
                "signalled synthetic event must probe ready without a generation bump"
            );
        }

        assert_eq!(
            fence_set_event(&state, &objects, &null_event_args(fence_object, 5)),
            Ok(0),
            "retry after the signal must complete the wait"
        );
        assert!(
            state.threads.lock().unwrap().waits.get(&teb).is_none(),
            "completion must remove the pending entry"
        );
        assert_eq!(
            state.open_handle_count(),
            handles_before,
            "completion must prune the synthetic event handle"
        );
        state.detach_scheduler(&mut memory, None);
    }

    /// The shared cell sync reports a change only when the published
    /// value differs, never writes the `u64::MAX` sentinel, and
    /// overwrites a sentinel left in the cell by the next real value.
    #[test]
    fn cell_sync_publishes_only_on_change_and_excludes_max_sentinel() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 8192, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let cell = 0x10000;
        assert_eq!(sync_fence_completed_cell(None, &mut memory, 5), Ok(false));
        assert_eq!(
            sync_fence_completed_cell(Some(cell), &mut memory, 5),
            Ok(true)
        );
        assert_eq!(memory.read_u64(cell).unwrap(), 5);
        assert_eq!(
            sync_fence_completed_cell(Some(cell), &mut memory, 5),
            Ok(false),
            "republishing the same value must not report a change"
        );
        assert_eq!(
            sync_fence_completed_cell(Some(cell), &mut memory, u64::MAX),
            Ok(false),
            "the MAX sentinel must never be published"
        );
        assert_eq!(memory.read_u64(cell).unwrap(), 5);
        memory.write_u64(cell, u64::MAX).unwrap();
        assert_eq!(
            sync_fence_completed_cell(Some(cell), &mut memory, 7),
            Ok(true),
            "a real value must overwrite a sentinel left in the cell"
        );
        assert_eq!(memory.read_u64(cell).unwrap(), 7);
    }

    /// A published cell mirrors a monotonic completed value, so a stale
    /// sample must never move it backwards: another wave worker can
    /// publish a newer value between this caller's read and its write
    /// (`fence_completed_cell` drops the graphics lock before syncing an
    /// existing cell). A rewind to a woken `WaitOnAddress` waiter's
    /// comparand would re-park that waiter and lose its wake. The
    /// `u64::MAX` sentinel is not a completed value, so it is still
    /// overwritten.
    #[test]
    fn cell_sync_never_rewinds_a_published_value() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 8192, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let cell = 0x10000;
        memory.write_u64(cell, 9).unwrap();
        assert_eq!(
            sync_fence_completed_cell(Some(cell), &mut memory, 5),
            Ok(false),
            "a value the cell already passed must not be republished"
        );
        assert_eq!(memory.read_u64(cell).unwrap(), 9);
        memory.write_u64(cell, u64::MAX).unwrap();
        assert_eq!(
            sync_fence_completed_cell(Some(cell), &mut memory, 5),
            Ok(true),
            "the unpublished sentinel is still overwritten by a real value"
        );
        assert_eq!(memory.read_u64(cell).unwrap(), 5);
    }

    #[test]
    fn fence_cell_snapshot_tracks_allocation_and_final_release() {
        let state = ServicesState::new(Arc::new(crate::MockClock::new(0)));
        let (objects, old, handle) = fence_object(&state);
        let mut memory = GuestMemory::new();
        let address = memory.map_com_object_allocation(8).unwrap();
        {
            let mut table = objects.lock().unwrap();
            let mut object = table.0.remove(&old).unwrap();
            object.references = 2;
            table.0.insert(address, object);
            assert!(fence_cell_snapshot(&table).is_empty());
        }
        let args = null_event_args(address, 0);
        let cell = fence_completed_cell(&state, &objects, &args, &mut memory).unwrap();
        assert_eq!(release(&objects, &state, &mut memory, address), Ok(1));
        assert_eq!(
            fence_cell_snapshot(&objects.lock().unwrap()),
            vec![(handle, cell)]
        );
        assert_eq!(release(&objects, &state, &mut memory, address), Ok(0));
        assert!(fence_cell_snapshot(&objects.lock().unwrap()).is_empty());
    }

    /// Boundary sync wakes `WaitOnAddress` waiters on a fence cell only
    /// when the sync actually changes the cell: a re-sync at the same
    /// completed value leaves the waiter parked, the next signal wakes it.
    #[test]
    fn sync_all_fence_cells_wakes_only_on_change() {
        use crate::services::threads::{AddressWait, Pending};

        let state = Arc::new(ServicesState::new(Arc::new(crate::MockClock::new(0))));
        let (objects, fence_object, fence) = fence_object(&state);
        let cell = 0x10000u64;
        {
            let mut table = objects.lock().unwrap();
            table.0.get_mut(&fence_object).unwrap().fence_completed_cell = Some(cell);
        }
        let mut memory = GuestMemory::new();
        memory
            .map_region(cell, 8192, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let cpu = crate::cpu::CpuState::new(0, 0);
        state.attach_scheduler(&cpu, &memory).unwrap();
        let teb = state.threads.lock().unwrap().thread_tebs()[0];
        let plant_waiter = |woken: bool| {
            state.threads.lock().unwrap().waits.insert(
                teb,
                Pending::Address(AddressWait {
                    address: cell,
                    deadline: None,
                    ticket: 0,
                    woken,
                    compare: [0; 8],
                    size: 8,
                }),
            );
        };
        let waiter_woken = || {
            matches!(
                state.threads.lock().unwrap().waits.get(&teb),
                Some(Pending::Address(wait)) if wait.woken
            )
        };

        state
            .graphics
            .lock()
            .unwrap()
            .fence_signal(fence, 5)
            .unwrap();
        plant_waiter(false);
        sync_all_fence_cells(&state, &objects, &mut memory).unwrap();
        assert_eq!(memory.read_u64(cell).unwrap(), 5);
        assert!(waiter_woken(), "changed cell publication must wake");

        plant_waiter(false);
        sync_all_fence_cells(&state, &objects, &mut memory).unwrap();
        assert_eq!(memory.read_u64(cell).unwrap(), 5);
        assert!(!waiter_woken(), "re-sync at the same value must not wake");

        state
            .graphics
            .lock()
            .unwrap()
            .fence_signal(fence, 9)
            .unwrap();
        sync_all_fence_cells(&state, &objects, &mut memory).unwrap();
        assert_eq!(memory.read_u64(cell).unwrap(), 9);
        assert!(waiter_woken(), "next signalled value must wake again");
        state.detach_scheduler(&mut memory, None);
    }
}
