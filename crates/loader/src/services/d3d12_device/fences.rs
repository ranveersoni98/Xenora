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
                if immediate {
                    ready_events.push(a.r8);
                }
                if let Ok(mut polled) = g.poll_ready_fence_events() {
                    ready_events.append(&mut polled);
                }
                0
            }
            Err(err) => map_graphics_sync_error(err),
        }
    };
    for ev in ready_events {
        super::events::signal_event_handle(state, ev);
    }
    Ok(result)
}

/// Write the current completed value into a fence's slot-12 cell, if one
/// has been allocated. No-op before the first slot-12 call.
fn sync_fence_completed_cell(
    cell: Option<u64>,
    m: &mut GuestMemory,
    value: u64,
) -> Result<(), ExitReason> {
    if let Some(cell) = cell {
        m.write_u64(cell, value).map_err(ExitReason::MemoryFault)?;
    }
    Ok(())
}

/// Snapshot `(graphics fence handle, slot-12 cell)` for every live fence
/// object that has allocated a cell. The caller must already hold the
/// objects lock; taking it inside would deadlock callers that do (the
/// command-method paths hold it across pump calls). No allocation when
/// no fence has a cell yet (an empty `Vec` from `collect` does not
/// allocate).
fn fence_cell_snapshot(objects: &Objects) -> Vec<(GraphicsHandle, u64)> {
    objects
        .0
        .values()
        .filter(|o| o.kind == Kind::Fence)
        .filter_map(|o| o.fence_completed_cell.map(|cell| (o.handle, cell)))
        .collect()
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
}

/// Write every live fence's current completed value into its slot-12
/// cell, if one has been allocated. Idempotent; values are exactly what
/// FenceCompleted would return, only published sooner. No allocation.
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
    let mut g = state.graphics.lock().unwrap();
    publish_scheduler_fence_cells(state, &o);
    let mut written = Vec::new();
    for obj in o.0.values() {
        if obj.kind != Kind::Fence {
            continue;
        }
        if let Some(cell) = obj.fence_completed_cell {
            if let Ok(value) = g.fence_completed_value(obj.handle) {
                sync_fence_completed_cell(Some(cell), m, value)?;
                written.push(cell);
            }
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
    if let Err(error) = m.write_u64(cell, value) {
        m.release_heap_allocation(PROCESS_HEAP, cell);
        return Err(ExitReason::MemoryFault(error));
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
    publish_scheduler_fence_cells(state, &o);
    Ok(cell)
}

