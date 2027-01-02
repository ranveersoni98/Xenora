/// Frame tokens a successful present flipped, oldest first, bounded.
/// Host-side bookkeeping only, with no guest-memory write: larp's
/// `present` reads the plane records through a `*const Plane` and never
/// writes a token back (queue.rs `present`, `Plane`), the token-list
/// submission takes its token by value and ignores it (`execute_x`,
/// queue.rs), and the title's `frame_post_frame_token`
/// (title+0x24844d0) carries the token by value to its submit thread
/// (larp-game `hooks.rs`). The one guest-visible channel for flip state
/// would be `FrameStatisticsX` records, which larp answers with none
/// (frame.rs `statistics`: count 0, `S_FALSE`) and Xenora likewise
/// answers count 0 today; this registry is the host record a future
/// statistics implementation would consume. Token 0 is the "no token"
/// sentinel (frame numbers start at 1, larp frame.rs `wait`), and a
/// token minted by a time-out origin wait is an ordinary frame number,
/// so both are handled by the same nonzero, deduplicated rule here.
static PRESENT_FLIPPED_TOKENS: Mutex<std::collections::VecDeque<u64>> =
    Mutex::new(std::collections::VecDeque::new());
const PRESENT_FLIPPED_TOKENS_CAP: usize = 1024;

/// Record `tokens` as flipped in `flipped`, oldest first: zero tokens
/// are skipped, a token already recorded (in an earlier present or
/// earlier in this one) is not recorded twice, and the list is trimmed
/// to [`PRESENT_FLIPPED_TOKENS_CAP`] from the front.
fn push_flipped_tokens(flipped: &mut std::collections::VecDeque<u64>, tokens: &[u64]) {
    for &token in tokens {
        if token != 0 && !flipped.contains(&token) {
            flipped.push_back(token);
        }
    }
    while flipped.len() > PRESENT_FLIPPED_TOKENS_CAP {
        flipped.pop_front();
    }
}

fn mark_present_tokens_flipped(planes: &[crate::graphics::PresentPlane]) {
    if planes.iter().all(|plane| plane.token == 0) {
        return;
    }
    // Stack tokens only (the captured plane set is bounded by
    // `MAX_PRESENT_PLANES`): no allocation to record the flips.
    let mut tokens = [0u64; crate::graphics::MAX_PRESENT_PLANES];
    let mut token_len = 0usize;
    for plane in planes {
        if token_len < tokens.len() {
            tokens[token_len] = plane.token;
            token_len += 1;
        }
    }
    let mut flipped = PRESENT_FLIPPED_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    push_flipped_tokens(&mut flipped, &tokens[..token_len]);
}

/// Resolve a process-wide flag through `cell` at most once. Split out so
/// the caching is testable without touching the real environment.
fn cached_flag(cell: &std::sync::OnceLock<bool>, read: impl FnOnce() -> bool) -> bool {
    *cell.get_or_init(read)
}

/// Whether the opt-in PresentX plane diagnostic is enabled. Present runs
/// once per frame and `std::env::var_os` walks the process environment on
/// every call, so the answer is resolved once and cached, as
/// `exceptions_parts::raise_resume` does for its trace flag. The variable
/// is a launch-time setting; changing it later in the process has no
/// effect.
fn plane_log_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cached_flag(&ENABLED, || {
        std::env::var_os("XENORA_PHOENIX_V36_9_PLANE_LOG").is_some_and(|v| v == "1")
    })
}

// Optional diagnostics for bounded 72-byte PresentX records.
fn phoenix_v36_9_log_planes(m: &GuestMemory, planes: u64, desc: u64) {
    if !plane_log_enabled() {
        return;
    }
    if planes == 0 || planes > crate::graphics::MAX_PRESENT_PLANES as u64 || desc == 0 {
        return;
    }
    let Some(bytes64) = planes.checked_mul(72) else {
        return;
    };
    let Ok(bytes) = usize::try_from(bytes64) else {
        return;
    };
    let Ok(count) = usize::try_from(planes) else {
        return;
    };
    if bytes == 0 || !m.can_read(desc, bytes) {
        return;
    }
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut colour_spaces: Vec<u32> = Vec::new();
    let mut all_words: Vec<[u64; 9]> = Vec::new();
    for i in 0..count {
        let Some(off) = (i as u64).checked_mul(72) else {
            return;
        };
        let Some(base) = desc.checked_add(off) else {
            return;
        };
        let mut words = [0u64; 9];
        for (j, w) in words.iter_mut().enumerate() {
            let Some(addr) = base.checked_add((j as u64) * 8) else {
                return;
            };
            match m.read_u64(addr) {
                Ok(v) => *w = v,
                Err(_) => return,
            }
        }
        let Some(cs_addr) = base.checked_add(0x28) else {
            return;
        };
        let cs = match m.read_u32(cs_addr) {
            Ok(v) => v,
            Err(_) => return,
        };
        colour_spaces.push(cs);
        all_words.push(words);
    }
    let plane0 = all_words.first().copied().unwrap_or([0u64; 9]);
    let key = format!("planes={planes}|cs={colour_spaces:?}|p0={plane0:?}");
    {
        let mut seen = match SEEN.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if seen.contains(&key) || seen.len() >= 64 {
            return;
        }
        seen.push(key);
    }
    let detail: Vec<String> = all_words
        .iter()
        .enumerate()
        .map(|(i, words)| {
            let hex: Vec<String> = words.iter().map(|w| format!("{w:#x}")).collect();
            format!(
                "p{i}:cs={} w0={:#x} w1={:#x} words=[{}]",
                colour_spaces[i],
                words[0],
                words[1],
                hex.join(",")
            )
        })
        .collect();
    eprintln!(
        "[PresentX] planes={planes} desc={desc:#x} {}",
        detail.join(" ")
    );
}

// Options and frame tokens are opaque. Never dereference the options pointer.
fn phoenix_v36_5_present_prefix(
    memory: &GuestMemory,
    planes: u64,
    desc: u64,
    _options: u64,
) -> Vec<crate::graphics::GuestPresentPlane> {
    phoenix_v36_9_log_planes(memory, planes, desc);
    crate::graphics::parse_guest_present_planes(memory, planes, desc).unwrap_or_default()
}

/// Plane/queue state captured under the objects lock and carried across
/// the graphics-lock drop into the display present: `Copy` handles and
/// integers in stack arrays only (bounded by `MAX_PRESENT_PLANES`, which
/// the guest-record parse already enforces), so the capture allocates
/// nothing and copies no plane bytes. The dropped-index stack and the
/// unresolved-queue flag exist so the plane-0/queue diagnostics can be
/// formatted after every lock has dropped, not under the objects lock.
#[derive(Clone, Copy)]
struct CapturedPresent {
    queue: Option<crate::graphics::GraphicsHandle>,
    planes: [crate::graphics::PresentPlane; crate::graphics::MAX_PRESENT_PLANES],
    plane_len: usize,
    dropped: [usize; crate::graphics::MAX_PRESENT_PLANES],
    dropped_len: usize,
    plane0_dropped: bool,
    queue_unresolved: bool,
}

impl CapturedPresent {
    const EMPTY_PLANE: crate::graphics::PresentPlane = crate::graphics::PresentPlane {
        guest_index: 0,
        token: 0,
        resource: crate::graphics::GraphicsHandle::NULL,
        count: 0,
        resources_null: false,
        colour_space: 0,
    };
    const EMPTY: Self = Self {
        queue: None,
        planes: [Self::EMPTY_PLANE; crate::graphics::MAX_PRESENT_PLANES],
        plane_len: 0,
        dropped: [0; crate::graphics::MAX_PRESENT_PLANES],
        dropped_len: 0,
        plane0_dropped: false,
        queue_unresolved: false,
    };

    fn planes(&self) -> &[crate::graphics::PresentPlane] {
        &self.planes[..self.plane_len]
    }
}

fn present_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) {
    let records =
        phoenix_v36_5_present_prefix(memory, u64::from(args.rdx as u32), args.r8, args.r9);
    // Resolve the queue and its planes, and snapshot the fence cells,
    // under the objects lock (objects-before-graphics order, as in
    // `sync_all_fence_cells`). An unresolved queue or an unavailable
    // object table skips only the display half: larp runs held work at
    // present regardless of plane validity, so the pump below still runs
    // with the snapshot (or the scheduler-published cells when the table
    // is unavailable) and wakes waiters on changed cells. Pump and
    // present failures are logged and continued, never faults.
    let objects_guard = objects.lock().ok();
    // The capture is stack/`Copy` field writes only (see
    // `CapturedPresent`); the fence cells borrow the table's cached
    // snapshot while the guard lives (held through the phase-A pump),
    // so no cell list is cloned here either. The unavailable-table arm
    // owns its cells from the scheduler bridge and holds no guard.
    let (captured, cells) = match objects_guard.as_ref() {
        Some(objects) => {
            publish_scheduler_fence_cells(state, objects);
            let queue = objects.0.get(&args.rcx).filter(|o| o.kind == Kind::Queue);
            let mut captured = CapturedPresent::EMPTY;
            match queue {
                Some(queue) => {
                    captured.queue = Some(queue.handle);
                    // Preserve each surviving plane's index in the
                    // guest's original array: dropping an unregistered
                    // plane here must not re-index the survivors, or
                    // presentation would mistake guest plane 1 for
                    // plane 0 (and a promoted overlay would be
                    // indistinguishable from the scene base in logs).
                    // Identity-only admission: registered resource on
                    // the queue's device (parent). Format/backing are
                    // left to the structural gate in
                    // `present_display_planes`; hard-coding flags/format
                    // here silently dropped planes and promoted later
                    // (e.g. UI) planes to base.
                    for record in &records {
                        let admitted = objects.0.get(&record.first_resource).filter(|obj| {
                            obj.kind == Kind::Resource
                                && obj.parent == queue.parent
                                && obj.resource.is_some()
                        });
                        match admitted {
                            Some(obj) if captured.plane_len < captured.planes.len() => {
                                captured.planes[captured.plane_len] =
                                    crate::graphics::PresentPlane {
                                        guest_index: record.guest_index,
                                        token: record.token,
                                        resource: obj.handle,
                                        colour_space: record.colour_space,
                                        count: record.count,
                                        resources_null: record.resources_null,
                                    };
                                captured.plane_len += 1;
                            }
                            _ => {
                                if record.guest_index == 0 {
                                    captured.plane0_dropped = true;
                                }
                                if captured.dropped_len < captured.dropped.len() {
                                    captured.dropped[captured.dropped_len] =
                                        record.guest_index;
                                    captured.dropped_len += 1;
                                }
                            }
                        }
                    }
                }
                None => {
                    captured.queue_unresolved = true;
                }
            }
            (
                captured,
                std::borrow::Cow::Borrowed(live_fence_cells(objects)),
            )
        }
        None => {
            eprintln!("[PresentX] unavailable object table; pumping published fence cells");
            (
                CapturedPresent::EMPTY,
                std::borrow::Cow::Owned(state.scheduler_fence_cell_snapshot()),
            )
        }
    };
    // Lock phases: the graphics lock is no longer held continuously
    // from the fence pump through the display present. Phase A (below)
    // drains Bink writebacks and pumps the held fence jobs, publishing
    // the cells; the guard then drops, giving other guest threads that
    // need the graphics lock an interleaving window before phase B
    // re-acquires it only for the display present. Ordering is
    // preserved: drain -> pump -> present -> token record -> wakes,
    // and a draw interleaved in the gap is serialized either before the
    // phase-B snapshot (presented with its fresh epoch, monotonic
    // presented-epoch update) or as pending queue work (the present
    // defers without advancing epochs, exactly as a present issued
    // behind that work does today).
    //
    // Remainder (needs `graphics/presentation.rs`, outside this file):
    // `present_display_planes_with_memory` still runs wholly under the
    // phase-B lock — shadow/live-guest snapshot copies and pixel
    // conversions, the opt-in present-resolve readback callback, the
    // multi-plane compose, the native-presenter call (the CLI closure's
    // mailbox/observer handoff and, on the headless route, its
    // synchronous GPU wait/readback), sampled content hashing, the
    // per-plane epoch/draw-count reset, and the `last_presentation`
    // store. Splitting those out requires capture/commit phase APIs on
    // `GraphicsContext` (the presenter is a private `Box<dyn Fn>`, and
    // the resource epochs and present sequence have no accessors here),
    // so the presenter enqueue cannot be moved out of the lock from
    // this service layer alone. The objects lock likewise stays held
    // through the phase-A cell writes, as before, so a concurrent
    // release cannot free a cell mid-pump.
    //
    // Under-lock inventory for this file: the objects capture is hash
    // lookups plus `Copy` writes into `CapturedPresent` over borrowed
    // fence cells (the scheduler-cache publish in `fences.rs` still
    // clones its snapshot inside that helper), phase A runs only the
    // Bink drain and fence pump (context mutations that allocate inside
    // their own modules when they have work), and phase B runs only the
    // display present. No formatting, hashing, or allocation of this
    // file's own runs under either lock; diagnostics, token recording,
    // and wakes all happen after the guards drop.
    let (changed, graphics_unavailable) = match state.graphics.lock() {
        Ok(mut graphics) => {
            // Drain queued Bink writeback spans into the held graphics context
            // before fence pump/present resolution, closing the intra-slice
            // stale-first-frame case (scheduler.rs documents pre/post-slice-only
            // drains). No-op when no spans are queued.
            let _ = crate::cpu::drain_bink_writeback_spans_locked(&mut graphics, memory);
            // Hold the objects lock (when taken) through the cell writes so a
            // concurrent release cannot free a cell mid-pump; release both locks
            // before waking waiters.
            let changed = graphics.pump_present_fences(memory, &*cells);
            drop(objects_guard);
            (changed, false)
            // `graphics` guard drops here, at the end of phase A.
        }
        Err(_) => {
            drop(objects_guard);
            (Vec::new(), true)
        }
    };
    // Diagnostics captured under the objects lock are formatted only now,
    // with no lock held (identical once-only lines as before; emitted
    // before the unavailable-context return below, as when they ran
    // during resolution).
    if captured.plane0_dropped {
        let mut kept_indices = [0usize; crate::graphics::MAX_PRESENT_PLANES];
        for (index, plane) in captured.planes().iter().enumerate() {
            kept_indices[index] = plane.guest_index;
        }
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| {
            eprintln!(
                "[PresentX] guest plane 0 unregistered at service layer; dropped guest indices {:?}, kept {:?} (indices preserved, no re-index)",
                &captured.dropped[..captured.dropped_len],
                &kept_indices[..captured.plane_len]
            )
        });
    }
    if captured.queue_unresolved {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| {
            eprintln!(
                "[PresentX] queue {:#x} not registered; pumping fences without presenting",
                args.rcx
            )
        });
    }
    if graphics_unavailable {
        eprintln!("[PresentX] unavailable graphics context");
        return;
    }
    // Phase B: re-acquire only for the display present itself. When it
    // resolves nothing (no queue or no planes) no lock is taken at all.
    let mut present_error: Option<crate::graphics::GraphicsError> = None;
    let mut present_unavailable = false;
    let presented = if let Some(handle) = captured.queue
        && captured.plane_len > 0
    {
        match state.graphics.lock() {
            Ok(mut graphics) => {
                match graphics.present_display_planes_with_memory(
                    handle,
                    captured.planes(),
                    Some(&*memory),
                ) {
                    Ok(()) => true,
                    Err(error) => {
                        present_error = Some(error);
                        false
                    }
                }
            }
            Err(_) => {
                // The pump already published its cells in phase A, so
                // the wakes below still run; only the display half is
                // skipped, and no token is recorded as flipped.
                present_unavailable = true;
                false
            }
        }
    } else {
        false
    };
    // Error formatting stays outside the graphics lock: the guard above
    // has dropped, and only the moved error value/flags are formatted here.
    if let Some(error) = present_error {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| eprintln!("[PresentX] skipped frame: {error:?}"));
    }
    if present_unavailable {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| eprintln!("[PresentX] unavailable graphics context at present"));
    }
    // Token recording is host bookkeeping behind its own static lock
    // (it needs only the captured planes and the presented flag), so it
    // runs after the graphics guard has dropped instead of extending
    // phase B.
    if presented {
        mark_present_tokens_flipped(captured.planes());
    }
    for cell in changed {
        state.wake_address(cell, true);
    }
}

#[cfg(test)]
#[test]
fn phoenix_v36_5_present_prefix_validation() {
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.write_u32(0x10008, 2).unwrap();
    m.write_u64(0x10010, 0x10100).unwrap();
    m.write_u64(0x10100, 0x20000).unwrap();
    // Zero token, an unreadable options pointer, and an empty second plane.
    let parsed = phoenix_v36_5_present_prefix(&m, 2, 0x10000, u64::MAX);
    assert_eq!(parsed.len(), 1);
    assert_eq!(
        (parsed[0].token, parsed[0].count, parsed[0].first_resource),
        (0, 2, 0x20000)
    );
    m.write_u32(0x10050, 1).unwrap();
    m.write_u64(0x10058, 0x10108).unwrap();
    m.write_u64(0x10108, 0x21000).unwrap();
    assert_eq!(phoenix_v36_5_present_prefix(&m, 2, 0x10000, 1).len(), 2);
    for ptr in [0, 1, 0x30000, u64::MAX] {
        m.write_u64(0x10010, ptr).unwrap();
        let parsed = phoenix_v36_5_present_prefix(&m, 2, 0x10000, 0);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].first_resource, 0x21000);
    }
    assert!(phoenix_v36_5_present_prefix(&m, 1, u64::MAX, 0).is_empty());
}

#[test]
fn present_x_pumps_fence_cells_when_queue_unresolved() {
    // An unregistered queue pointer skips the display half only: the
    // handler still pumps both queue models with the fence-cell snapshot,
    // so a guest polling the cell is not stranded by a bad `this`.
    let state = crate::ServicesState::new(std::sync::Arc::new(crate::MockClock::new(0)));
    let fence = {
        let mut g = state.graphics.lock().unwrap();
        let device = g.create_device().unwrap();
        let fence = g.create_fence(device, 0).unwrap();
        g.fence_signal(fence, 7).unwrap();
        fence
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
            fence_completed_cell: Some(0x10000),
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
    let objects = Mutex::new(table);
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 8192, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    // One well-formed plane record; the options word is garbage on purpose.
    m.write_u32(0x11008, 1).unwrap();
    m.write_u64(0x11010, 0x11800).unwrap();
    m.write_u64(0x11800, 0x12340).unwrap();
    let args = Win64Args {
        rcx: 0x9999000,
        rdx: 1,
        r8: 0x11000,
        r9: u64::MAX,
        rsp: 0,
    };
    present_x(&state, &objects, &args, &mut m);
    assert_eq!(
        m.read_u64(0x10000).unwrap(),
        7,
        "present pumps and syncs fence cells even with an unregistered queue"
    );
}

#[test]
fn plane_log_flag_is_resolved_once_not_per_present() {
    // The plane diagnostic is consulted on every Present. Its source (the
    // process environment) must be read once, not once per frame.
    let cell = std::sync::OnceLock::new();
    let reads = std::cell::Cell::new(0);
    for _ in 0..4 {
        assert!(cached_flag(&cell, || {
            reads.set(reads.get() + 1);
            true
        }));
    }
    assert_eq!(reads.get(), 1, "an enabled flag is read once across presents");
    // A disabled flag is cached too: no re-read on later presents.
    let cell = std::sync::OnceLock::new();
    let reads = std::cell::Cell::new(0);
    for _ in 0..4 {
        assert!(!cached_flag(&cell, || {
            reads.set(reads.get() + 1);
            false
        }));
    }
    assert_eq!(reads.get(), 1, "a disabled flag is read once across presents");
    // The production accessor is backed by the same cache: after the first
    // call its cell is resolved and later calls cannot consult the source.
    assert_eq!(plane_log_enabled(), plane_log_enabled());
}

#[test]
fn flipped_tokens_dedup_skip_zero_and_stay_bounded() {
    let mut flipped = std::collections::VecDeque::new();
    // Zero is the no-token sentinel; a repeat within one present and a
    // repeat in a later present are each recorded once, in order.
    push_flipped_tokens(&mut flipped, &[0, 7, 7, 9]);
    push_flipped_tokens(&mut flipped, &[9, 11, 0]);
    assert_eq!(flipped.iter().copied().collect::<Vec<_>>(), vec![7, 9, 11]);
    // A token evicted by the bound may be recorded again when presented
    // anew; the list never exceeds the cap.
    let burst: Vec<u64> = (100..100 + PRESENT_FLIPPED_TOKENS_CAP as u64 + 5).collect();
    push_flipped_tokens(&mut flipped, &burst);
    assert_eq!(flipped.len(), PRESENT_FLIPPED_TOKENS_CAP);
    // 3 pre-burst tokens + 1029 burst tokens, trimmed to the cap: the
    // eight oldest (7, 9, 11, 100..=104) are evicted.
    assert_eq!(flipped.front(), Some(&105));
    assert_eq!(flipped.back(), Some(&(100 + PRESENT_FLIPPED_TOKENS_CAP as u64 + 4)));
    push_flipped_tokens(&mut flipped, &[7]);
    assert_eq!(flipped.back(), Some(&7));
    assert_eq!(flipped.iter().filter(|&&t| t == 7).count(), 1);
}
