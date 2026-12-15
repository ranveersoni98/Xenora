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
    let tokens: Vec<u64> = planes.iter().map(|plane| plane.token).collect();
    if tokens.iter().all(|&token| token == 0) {
        return;
    }
    let mut flipped = PRESENT_FLIPPED_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    push_flipped_tokens(&mut flipped, &tokens);
}

// Optional diagnostics for bounded 72-byte PresentX records.
fn phoenix_v36_9_log_planes(m: &GuestMemory, planes: u64, desc: u64) {
    if !std::env::var_os("XENORA_PHOENIX_V36_9_PLANE_LOG").is_some_and(|v| v == "1") {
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
    let (queue_handle, planes, cells) = match objects_guard.as_ref() {
        Some(objects) => {
            publish_scheduler_fence_cells(state, objects);
            let queue = objects.0.get(&args.rcx).filter(|o| o.kind == Kind::Queue);
            let planes: Vec<_> = match queue {
                Some(queue) => {
                    // Preserve each surviving plane's index in the
                    // guest's original array: dropping an unregistered
                    // plane here must not re-index the survivors, or
                    // presentation would mistake guest plane 1 for
                    // plane 0 (and a promoted overlay would be
                    // indistinguishable from the scene base in logs).
                    let mut dropped: Vec<usize> = Vec::new();
                    let kept: Vec<_> = records
                        .iter()
                        .filter_map(|record| {
                            let obj = objects.0.get(&record.first_resource)?;
                            // Identity-only admission: registered resource on
                            // the queue's device (parent). Format/backing are
                            // left to the structural gate in
                            // `present_display_planes`; hard-coding flags/format
                            // here silently dropped planes and promoted later
                            // (e.g. UI) planes to base.
                            (obj.kind == Kind::Resource
                                && obj.parent == queue.parent
                                && obj.resource.is_some())
                                .then_some(crate::graphics::PresentPlane {
                                    guest_index: record.guest_index,
                                    token: record.token,
                                    resource: obj.handle,
                                    colour_space: record.colour_space,
                                    count: record.count,
                                    resources_null: record.resources_null,
                                })
                        })
                        .collect();
                    let kept_indices: Vec<usize> =
                        kept.iter().map(|plane| plane.guest_index).collect();
                    dropped.extend(
                        records.iter().map(|record| record.guest_index).filter(|index| !kept_indices.contains(index)),
                    );
                    if dropped.contains(&0) {
                        static WARN: std::sync::Once = std::sync::Once::new();
                        WARN.call_once(|| {
                            eprintln!(
                                "[PresentX] guest plane 0 unregistered at service layer; dropped guest indices {dropped:?}, kept {kept_indices:?} (indices preserved, no re-index)"
                            );
                        });
                    }
                    kept
                }
                None => Vec::new(),
            };
            let handle = queue.map(|q| q.handle);
            if handle.is_none() {
                static WARN: std::sync::Once = std::sync::Once::new();
                WARN.call_once(|| {
                    eprintln!(
                        "[PresentX] queue {:#x} not registered; pumping fences without presenting",
                        args.rcx
                    )
                });
            }
            (handle, planes, fence_cell_snapshot(objects))
        }
        None => {
            eprintln!("[PresentX] unavailable object table; pumping published fence cells");
            (None, Vec::new(), state.scheduler_fence_cell_snapshot())
        }
    };
    let Ok(mut graphics) = state.graphics.lock() else {
        eprintln!("[PresentX] unavailable graphics context");
        return;
    };
    // Drain queued Bink writeback spans into the held graphics context
    // before fence pump/present resolution, closing the intra-slice
    // stale-first-frame case (scheduler.rs documents pre/post-slice-only
    // drains). No-op when no spans are queued.
    let _ = crate::cpu::drain_bink_writeback_spans_locked(&mut graphics, memory);
    // Hold the objects lock (when taken) through the cell writes so a
    // concurrent release cannot free a cell mid-pump; release both locks
    // before waking waiters.
    let changed = graphics.pump_present_fences(memory, &cells);
    drop(objects_guard);
    let presented = if let Some(handle) = queue_handle
        && !planes.is_empty()
    {
        match graphics.present_display_planes_with_memory(handle, &planes, Some(&*memory)) {
            Ok(()) => true,
            Err(error) => {
                static WARN: std::sync::Once = std::sync::Once::new();
                WARN.call_once(|| eprintln!("[PresentX] skipped frame: {error:?}"));
                false
            }
        }
    } else {
        false
    };
    if presented {
        mark_present_tokens_flipped(&planes);
    }
    drop(graphics);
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
