fn query(
    f: &Factory,
    lane: &Lane,
    memory: &mut GuestMemory,
    output: u64,
    extended: bool,
) -> Result<u64, ExitReason> {
    let mut info = [0u8; 40];
    info[0] = u8::from(lane.memory_source);
    info[8..10].copy_from_slice(&(lane.capacity as u16).to_le_bytes());
    info[10] = lane.priority as u8;
    info[16..24].copy_from_slice(&lane.name.to_le_bytes());
    let counts = if extended {
        info[24..32].copy_from_slice(&lane.options.to_le_bytes());
        32
    } else {
        24
    };
    let depth = lane.commands.len();
    let empty = (lane.capacity - 1).saturating_sub(depth) as u16;
    let until_auto = lane.auto_threshold().unwrap_or(0).saturating_sub(depth) as u16;
    info[counts..counts + 2].copy_from_slice(&empty.to_le_bytes());
    info[counts + 2..counts + 4].copy_from_slice(&until_auto.to_le_bytes());
    let info = &info[..counts + 8];
    if !range_free(f, output, info.len() as u64) {
        return Err(LIMIT);
    }
    memory
        .validate_access(output, info.len(), "write")
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_bytes(output, info)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

// Turn every descriptor error into an ordered queue item. No guest bytes
// are copied until submission, and an invalid request never pins a destination.
/// Parse `XENORA_DS_POLL_RELEASE_MS`: a millisecond count, default
/// 2000 when unset or unparsable (an explicit `0` is honored: the
/// next poll is already due). Factored out of
/// `held_page_poll_release` so the parse is testable without
/// touching the process env or the once-cache.
fn parse_ds_poll_release_ms(value: Option<&str>) -> Duration {
    value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(Duration::from_secs(2), Duration::from_millis)
}

/// How long a status entry may be polled continuously pending before
/// the poll releases the held page reads standing in front of its
/// marker (oracle `POLLING`): `XENORA_DS_POLL_RELEASE_MS`, default
/// 2 s, read once per process. This is the poll breaker only; the
/// separate timed hold is `held_page_hold_delay`
/// (`VICTORY_DSTORAGE_HOLD_MS`, storage_batch_create.rs) — either
/// path can release, and both default to 2 s independently.
fn held_page_poll_release() -> Duration {
    static DELAY: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *DELAY.get_or_init(|| {
        parse_ds_poll_release_ms(
            std::env::var("XENORA_DS_POLL_RELEASE_MS").ok().as_deref(),
        )
    })
}

/// Boundary-trace gate for the DS wait-target discriminator
/// (`XENORA_DS_REQUEST_TRACE`, the same gate as `[DS-REQUEST]` /
/// `[DS-DRAIN]`): enqueue-kind, Submit-composition, fence-signal and
/// pending-poll lines naming the exact signal a guest waits on.
/// Cached: the status-poll path can run per guest spin iteration.
/// Total emitted lines are capped by `ds_trace_budget` so a traced
/// run cannot flood the log through a hot poll/enqueue loop.
fn ds_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some())
}

static DS_TRACE_LINES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const DS_TRACE_LINE_CAP: u64 = 16_384;

fn ds_trace_budget() -> bool {
    DS_TRACE_LINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < DS_TRACE_LINE_CAP
}

fn request(
    f: &mut Factory,
    memory: &GuestMemory,
    service: &ServicesState,
    queue: u64,
    b: &[u8; 72],
) -> Result<(Transfer, bool), u64> {
    let lane = &f.storage_batch.queues[&queue];
    let options = q(b, 0);
    let destination = q(b, 8);
    let output = w(b, 24) as usize;
    let source_ptr = q(b, 32);
    let offset = q(b, 40);
    let input = w(b, 48) as usize;
    let mem = options & (1 << 22) != 0;
    // PAGE_DESTINATION (bit 21): reads into physical pages are held
    // for the guest's Submit (see `HeldPages` in storage_batch_create);
    // they enqueue normally and execute, to the destination mapped by
    // then, only on Submit, on the timed hold expiry, or on the
    // >2 s continuous-poll release in the status handlers below.
    let page_destination = options & (1 << 21) != 0;
    // PAGE_DESTINATION requests carry a page offset in the low 16
    // bits of the offset field: the rest is the (page-aligned)
    // source offset. Strip and carry it instead of rejecting the
    // request as E_INVALIDARG; the scatter landing enters the
    // first listed page at this offset.
    let page_offset = if page_destination {
        (offset & 0xffff) as usize
    } else {
        0
    };
    let effective_offset = if page_destination {
        offset & !0xffffu64
    } else {
        offset
    };
    let zlib = options & 1 != 0;
    // BCPack format number in bits 1-4 (0: none).
    let bcpack = ((options >> 1) & 0xf) as u8;
    // The buffer between a zlib stage and a BCPack stage (offset 52);
    // it has no meaning for a single-stage request.
    let intermediate = if zlib && bcpack != 0 {
        w(b, 52) as usize
    } else {
        0
    };
    // Any option bit outside the PAGE_DESTINATION / memory-source /
    // zlib / BCPack set is unsupported here: it falls into this gate
    // and the caller queues it as Command::Failed, completed in order
    // through the next status marker at drain. BCPack formats with no
    // decoder (2 and 8-15) take the same path.
    if options & !((1u64 << 22) | (1u64 << 21) | 1 | (0xfu64 << 1)) != 0
        || !matches!(bcpack, 0 | 1 | 3 | 4 | 5 | 6 | 7)
    {
        return Err(NOT_IMPL);
    }
    // The destination is deliberately not validated here: the guest
    // maps it only in its own Submit path, after enqueueing. Mapping
    // and range checks happen at execute time (`write_output`, and the
    // drain's range check), so a request whose destination is mapped
    // by Submit time succeeds instead of failing at enqueue.
    if mem != lane.memory_source
        || q(b, 16) != 0
        || !(1..=MAX_COPY).contains(&input)
        || !(1..=MAX_COPY).contains(&output)
        || intermediate > MAX_COPY
        // A plain copy must fit its destination; a shorter source is a
        // successful short copy (the tail stays unwritten). Compressed
        // requests relate input to output through their stages instead.
        || (!zlib && bcpack == 0 && input > output)
        || (mem && effective_offset != 0)
        || effective_offset.checked_add(input as u64).is_none()
        || lane.bytes > MAX_BYTES - PENDING_REQUEST_BYTES
    {
        return Err(CIV_INVALIDARG);
    }
    let source = if mem {
        let base = source_ptr
            .checked_add(effective_offset)
            .ok_or(CIV_INVALIDARG)?;
        memory
            .validate_access(base, input, "read")
            .map_err(|_| CIV_INVALIDARG)?;
        Source::Memory(base)
    } else {
        let file = f.files.get_mut(&source_ptr).ok_or(CIV_INVALIDARG)?;
        let handle = file.handle.ok_or(CIV_INVALIDARG)?;
        if file.pinned.is_none() {
            let backing = super::super::files::phoenix_pin_read_source(service, handle)
                .map_err(|_| CIV_INVALIDARG)?;
            file.pinned = Some(Arc::new(backing));
        }
        Source::File(
            Arc::clone(file.pinned.as_ref().ok_or(CIV_INVALIDARG)?),
            effective_offset,
        )
    };
    if std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some() {
        eprintln!(
            "[DS-REQUEST] queue={queue:#x} page={page_destination} memory={mem} zlib={zlib} bcpack={bcpack} intermediate={intermediate} offset={offset:#x} input={input} output={output}"
        );
    }
    Ok((
        Transfer {
            source,
            destination,
            input,
            output,
            zlib,
            bcpack,
            intermediate,
            tag: q(b, 56),
            page_destination,
            page_offset,
        },
        page_destination,
    ))
}

/// Number of held page reads on `queue`'s commands strictly before
/// the `(status, index)` marker, counted structurally from the
/// queued transfers (`Transfer::page_destination`).
fn held_prefix_count(f: &Factory, queue: u64, status: u64, index: usize) -> usize {
    let Some(lane) = f.storage_batch.queues.get(&queue) else {
        return 0;
    };
    let mut count = 0;
    for command in &lane.commands {
        match command {
            Command::Marker(array, entry) if *array == status && *entry == index => break,
            Command::Copy(transfer) if transfer.is_held_page() => count += 1,
            _ => {}
        }
    }
    count
}

/// Queues holding the `(status, index)` marker, in queue order: the
/// lanes a poll/timed release through that marker may run. The poll
/// breaker intentionally does not require a held-prefix key match
/// (see the status handlers): held keys are a side multiset keyed by
/// a transfer tuple, so a key mismatch must not disarm the breaker
/// for the plain (or held) batch standing in front of the marker.
fn queues_holding_marker(f: &Factory, status: u64, index: usize) -> Vec<u64> {
    f.storage_batch
        .queues
        .iter()
        .filter(|(_, lane)| {
            lane.commands.iter().any(|command| {
                matches!(command, Command::Marker(array, entry)
                    if *array == status && *entry == index)
            })
        })
        .map(|(queue, _)| *queue)
        .collect()
}

/// Whether `(status, index)` has left `PENDING`: its value was
/// published, or the status array itself was dropped by the marker's
/// final reference release. A deferred drain (staging/publish
/// deferral) requeues the marker with the entry still `PENDING`, so
/// this stays false then — exactly the signal the held-key
/// bookkeeping must respect before forgetting anything.
fn status_left_pending(f: &Factory, status: u64, index: usize) -> bool {
    match f.storage_batch.statuses.get(&status) {
        Some(st) => st.values.get(index).is_some_and(|value| *value != PENDING),
        None => true,
    }
}

/// Whether the `(status, index)` marker on `queue` actually left
/// `PENDING` on that lane: the entry was published and this lane no
/// longer holds the marker (a deferred drain puts it back). Only
/// then may prefix held keys be forgotten for this lane.
fn marker_published_on_lane(f: &Factory, queue: u64, status: u64, index: usize) -> bool {
    if !status_left_pending(f, status, index) {
        return false;
    }
    let Some(lane) = f.storage_batch.queues.get(&queue) else {
        return true;
    };
    !lane.commands.iter().any(|command| {
        matches!(command, Command::Marker(array, entry)
            if *array == status && *entry == index)
    })
}

fn lane_is_empty(f: &Factory, queue: u64) -> bool {
    f.storage_batch
        .queues
        .get(&queue)
        .is_some_and(|lane| lane.commands.is_empty())
}

fn query_identity(
    f: &mut Factory,
    a: &Win64Args,
    m: &mut GuestMemory,
    identity: [u8; 16],
    status: bool,
) -> Result<u64, ExitReason> {
    if a.r8 == 0 {
        return Ok(E_POINTER);
    }
    let requested = if a.rdx == 0 {
        None
    } else {
        Some(iid(m, a.rdx)?)
    };
    output(m, a.r8, f)?;
    m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
    let Some(id) = requested else {
        return Ok(E_POINTER);
    };
    if id != UNKNOWN && id != identity {
        return Ok(E_NOINTERFACE);
    }
    let refs = if status {
        &mut f.storage_batch.statuses.get_mut(&a.rcx).ok_or(LIMIT)?.refs
    } else {
        &mut f.storage_batch.queues.get_mut(&a.rcx).ok_or(LIMIT)?.refs
    };
    *refs = refs.checked_add(1).ok_or(LIMIT)?;
    m.write_u64(a.r8, a.rcx).map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
pub(super) fn register(
    reg: &mut ImportRegistry,
    shared: &Arc<Mutex<Factory>>,
    state: &Arc<super::super::ServicesState>,
) -> ([u64; 5], [u64; 14]) {
    spawn_held_watchdog(shared, state);
    let sn = [
        "StatusQI",
        "StatusAddRef",
        "StatusRelease",
        "StatusIsComplete",
        "StatusGetHResult",
    ];
    for (slot, name) in sn.into_iter().enumerate() {
        let shared = Arc::clone(shared);
        let service = Arc::clone(state);
        reg.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            let mut f = shared.lock().expect("storage factory");
            let st = f.storage_batch.statuses.get_mut(&a.rcx).ok_or(LIMIT)?;
            match slot {
                0 => {
                    let id = st.identity;
                    query_identity(&mut f, a, m, id, true)
                }
                1 => {
                    st.refs = st.refs.checked_add(1).ok_or(LIMIT)?;
                    Ok(st.refs as u64)
                }
                2 => {
                    let entries = st.values.len();
                    let result = drop_status(&mut f, m, a.rcx);
                    // If that was the last reference, the array is gone:
                    // forget its poll episodes so a reused heap address
                    // does not inherit a stale continuous-pending clock.
                    if result.is_ok()
                        && !f.storage_batch.statuses.contains_key(&a.rcx)
                    {
                        for index in 0..entries {
                            f.storage_batch.clear_status_poll(a.rcx, index);
                        }
                    }
                    result
                }
                3 | 4 => {
                    // Status read, as in the reference model's
                    // status_result/is_complete pair, with one late
                    // release: requests normally start only at the
                    // guest's Submit (or the full/half-queue
                    // auto-drains in the queue handlers below) —
                    // never at a young poll, which would execute
                    // against destinations/pages the guest has not
                    // mapped yet in its own submit path. The
                    // exception is the poll breaker: once the entry
                    // has been polled continuously pending for
                    // held_page_poll_release() (XENORA_DS_POLL_RELEASE_MS,
                    // default 2 s), or a held batch
                    // in front of its marker has passed its timed
                    // hold (VICTORY_DSTORAGE_HOLD_MS, default 2 s),
                    // the poll releases everything through the
                    // marker, in queue order, logs the lane state
                    // once per poll episode, and only then reads
                    // the entry. The breaker deliberately does not
                    // consult held-prefix key bookkeeping: those
                    // keys are a side multiset keyed by a transfer
                    // tuple (the page flag is not carried on
                    // `Transfer`), so a key mismatch must not
                    // disarm it. Plain reads in the prefix execute
                    // at the breaker; PAGE_DESTINATION reads
                    // execute as-is too (after hold expiry on the
                    // timed path, at the breaker on the poll path)
                    // — a stale page list then completes the read
                    // with an error through the marker instead of
                    // hanging the polling guest forever, and the
                    // oracle's late-list retry handles reissue. A
                    // poll with no marker queued for the entry
                    // never executes anything.
                    //
                    // The index is a u32 parameter (as in EnqueueStatus
                    // above and in the reference model): the upper bits
                    // of rdx are not part of it.
                    let index = a.rdx as u32 as usize;
                    let Some(mut hr) = st.values.get(index).copied() else {
                        // Out-of-range index: the reference model reads
                        // E_INVALIDARG there, which IsComplete reports as
                        // done (!= E_PENDING). Match that completion shape
                        // instead of faulting the polling guest.
                        return Ok(if slot == 3 { 1 } else { CIV_INVALIDARG });
                    };
                    drop(st);
                    if hr == PENDING {
                        let now = Instant::now();
                        let (pending_for, polls, reported) =
                            f.storage_batch.note_status_poll(a.rcx, index, now);
                        let poll_release = held_page_poll_release();
                        let poll_due = pending_for >= poll_release;
                        let hold = held_page_hold_delay();
                        // Candidate lanes are exactly those holding
                        // this entry's marker. A lane is due when
                        // the poll breaker fires (poll_release of
                        // continuous pending polls, held keys or not) or when
                        // its held batch's timed hold expired
                        // (tracked per lane, not per transfer key).
                        // Prefix keys are still collected, but only
                        // to forget them after a published release.
                        // The marker scan below is O(total queued
                        // commands across every lane) and runs under
                        // the Factory mutex on every pending poll —
                        // a guest spin-polling a status behind a
                        // multi-thousand-copy held batch paid that
                        // scan per iteration while neither release
                        // condition could fire. Defer it until a
                        // release is actually due: the poll breaker
                        // (`poll_due`, from the poll episode clock)
                        // or a lane whose held batch clock expired
                        // (clock-first check over the held-clock
                        // keys, no command scans while young). The
                        // due set is unchanged: marker queues
                        // filtered by `poll_due || expired(queue)`.
                        // The scan still runs on the rare traced
                        // polls (first poll, every 100k) so the
                        // `[DS-POLL-PENDING]` marker count stays
                        // exact when it prints.
                        let expired_queues: Vec<u64> = if poll_due {
                            Vec::new()
                        } else {
                            f.storage_batch.expired_held_queues(hold, now)
                        };
                        let release_due = poll_due || !expired_queues.is_empty();
                        let trace_poll = polls == 1 || polls % 100_000 == 0;
                        let marker_queues = if release_due || trace_poll {
                            queues_holding_marker(&f, a.rcx, index)
                        } else {
                            Vec::new()
                        };
                        let due_queues: Vec<u64> = if release_due {
                            marker_queues
                                .iter()
                                .copied()
                                .filter(|&queue| {
                                    poll_due || expired_queues.contains(&queue)
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        // Wait-target discriminator: a guest polling
                        // PENDING forever is otherwise invisible (the
                        // breaker below logs only when a marker queue
                        // is due). One line per poll episode start,
                        // then every 100k polls, naming how many
                        // queues hold this entry's marker (0 = the
                        // guest polls a status nobody enqueued).
                        if ds_trace_enabled() && trace_poll && ds_trace_budget() {
                            eprintln!(
                                "[DS-POLL-PENDING] status={:#x} index={index} polls={polls} pending_ms={} marker_queues={} due_queues={}",
                                a.rcx,
                                pending_for.as_millis(),
                                marker_queues.len(),
                                due_queues.len(),
                            );
                        }
                        if !due_queues.is_empty() {
                            if !reported {
                                log_held_lanes(&f, "a queue holds what the title polls for");
                                let release_reason = if poll_due {
                                    format!("poll>={}ms", poll_release.as_millis())
                                } else {
                                    "timed hold expired".to_string()
                                };
                                eprintln!(
                                    "[DS-HELD-RELEASE] status={:#x} index={index} polls={polls} \
                                     pending_ms={} reason={} queues={}",
                                    a.rcx,
                                    pending_for.as_millis(),
                                    release_reason,
                                    due_queues
                                        .iter()
                                        .map(|queue| format!("{queue:#x}"))
                                        .collect::<Vec<_>>()
                                        .join(",")
                                );
                                f.storage_batch.mark_status_poll_reported(a.rcx, index);
                            }
                            for queue in &due_queues {
                                // Through-marker drain only: the
                                // prefix reads run first, in order,
                                // so the status completes behind
                                // them; later commands stay queued
                                // for their own submit or poll.
                                if let Err(error) = drain_lane(
                                    &mut f,
                                    m,
                                    *queue,
                                    false,
                                    &service,
                                    Some((a.rcx, index)),
                                ) {
                                    eprintln!(
                                        "[DS-HELD-RELEASE] queue={queue:#x} release failed ({error:?}); \
                                         held reads stay queued for the next Submit"
                                    );
                                    continue;
                                }
                                // `drain_lane` returns `Ok` for a
                                // deferred drain too (staging or
                                // publish deferral requeues the
                                // prefix copies and this marker, the
                                // entry still `PENDING`). Forget the
                                // prefix's held keys only when this
                                // lane's marker actually left
                                // `PENDING`; forgetting them on a
                                // deferred `Ok` would empty the held
                                // set while the reads are still
                                // queued, freezing the batch (the
                                // retained poll episode below keeps
                                // the breaker primed for the retry).
                                if marker_published_on_lane(&f, *queue, a.rcx, index) {
                                    f.storage_batch
                                        .forget_held_page_if_none_queued(*queue);
                                }
                            }
                            let st = f.storage_batch.statuses.get(&a.rcx).ok_or(LIMIT)?;
                            hr = *st.values.get(index).ok_or(LIMIT)?;
                            if hr != PENDING {
                                f.storage_batch.clear_status_poll(a.rcx, index);
                            }
                        }
                    } else {
                        f.storage_batch.clear_status_poll(a.rcx, index);
                    }
                    Ok(if slot == 3 {
                        u64::from(hr != PENDING)
                    } else {
                        hr
                    })
                }
                _ => Err(LIMIT),
            }
        });
    }
    let qn = [
        "QueueQI",
        "QueueAddRef",
        "QueueRelease",
        "QueueEnqueueRequest",
        "QueueEnqueueStatus",
        "QueueSignal",
        "QueueSubmit",
        "QueueCancel",
        "QueueClose",
        "QueueErrorEvent",
        "QueueErrorRecord",
        "QueueQuery",
        "QueueSetEvent",
        "QueueQuery1",
    ];
    for (slot, name) in qn.into_iter().enumerate() {
        let shared = Arc::clone(shared);
        let service = Arc::clone(state);
        reg.register_with_status(PRIVATE,name,ServiceStatus::Partial,move|a,_,m|{
                let mut f=shared.lock().expect("storage factory");
                if matches!(slot, 3..=6 | 12) {
                    capture_watchdog_memory(m);
                }
                if matches!(slot, 11 | 13) {
                    // Timed release: held page reads whose hold has
                    // expired start on this call (the next DS call on
                    // the lane after VICTORY_DSTORAGE_HOLD_MS), ahead
                    // of the query counts.
                    let p=a.rcx;
                    if f.storage_batch.queues.get(&p).is_some_and(|lane|!lane.closed)
                        && f.storage_batch.held_page_expired(p, held_page_hold_delay(), Instant::now())
                    {
                        log_held_lanes(&f, "held page reads timed out");
                        eprintln!("[DS-HELD-RELEASE] queue={p:#x} reason=timed hold expired (Query)");
                        match drain(&mut f, m, p, false, &service) {
                            // A deferred drain returns Ok too, with
                            // the copies/markers requeued and still
                            // pending: only a lane the drain actually
                            // emptied may forget its held keys.
                            Ok(()) if lane_is_empty(&f, p)=>f.storage_batch.clear_held_pages(p),
                            Ok(())=>eprintln!("[DS-HELD-RELEASE] queue={p:#x} timed release deferred; held reads stay queued"),
                            Err(error)=>eprintln!("[DS-HELD-RELEASE] queue={p:#x} timed release failed ({error:?}); held reads stay queued"),
                        }
                    }
                    let lane = f.storage_batch.queues.get(&a.rcx).ok_or(LIMIT)?;
                    if lane.closed {
                        return Err(LIMIT);
                    }
                    return query(&f, lane, m, a.rdx, slot == 13);
                }
                let fence_handlers=f.d3d_fence.clone();
                let p=a.rcx;
                // Timed release, evaluated at the next enqueue on this
                // lane: expired held page reads drain (in order, with
                // the status behind them) before the new command is
                // accepted, instead of executing against page lists
                // the guest is still filling in its submit path.
                // Held-count scan gate: a lane's held batch clock
                // is inserted at its first held enqueue and removed
                // only when no held read remains queued (or on
                // clear after a draining release), so no clock
                // means no held reads and the O(commands) count
                // scan is skipped per enqueue while a plain batch
                // is being built. The count still runs (and still
                // decides) whenever a clock is open.
                let mut held_pages_pending=f.storage_batch.held_pages.contains_key(&p)&&f.storage_batch.held_page_count(p)>0;
                if matches!(slot, 3..=5 | 12)
                    && held_pages_pending
                    && f.storage_batch.queues.get(&p).is_some_and(|lane|!lane.closed)
                    && f.storage_batch.held_page_expired(p, held_page_hold_delay(), Instant::now())
                {
                    log_held_lanes(&f, "held page reads timed out");
                    eprintln!("[DS-HELD-RELEASE] queue={p:#x} reason=timed hold expired (Enqueue)");
                    match drain(&mut f, m, p, false, &service) {
                        // As on Query: a deferred Ok (requeued,
                        // still-pending commands) must not forget
                        // the held keys or disarm later releases.
                        Ok(()) if lane_is_empty(&f, p)=>{f.storage_batch.clear_held_pages(p);held_pages_pending=false},
                        Ok(())=>eprintln!("[DS-HELD-RELEASE] queue={p:#x} timed release deferred; held reads stay queued"),
                        Err(error)=>eprintln!("[DS-HELD-RELEASE] queue={p:#x} timed release failed ({error:?}); held reads stay queued"),
                    }
                }
                let lane=f.storage_batch.queues.get_mut(&a.rcx).ok_or(LIMIT)?;
                match slot {
                    0=>{let id=lane.identity;return query_identity(&mut f,a,m,id,false)},
                    1=>{lane.refs=lane.refs.checked_add(1).ok_or(LIMIT)?;return Ok(lane.refs as u64)},
                    2=>{lane.refs=lane.refs.checked_sub(1).ok_or(LIMIT)?;let n=lane.refs;if n==0{drain(&mut f,m,p,true,&service)?;f.storage_batch.clear_held_pages(p);f.storage_batch.queues.remove(&p);if !m.release_heap_allocation(PROCESS_HEAP,p){return Err(LIMIT)}}return Ok(n as u64)},
                    8=>{lane.closed=true;drain(&mut f,m,p,true,&service)?;f.storage_batch.clear_held_pages(p);return Ok(0)},
                    _=>{}
                }
                if matches!(slot, 9 | 10) {return Ok(NOT_IMPL)}
                if lane.closed{return Err(LIMIT)}
                // Automatic drains restore the reference queue
                // model, evaluated before accepting the incoming
                // command (which is always preserved behind whatever
                // this drain ran):
                //
                // - Full queue (one slot always stays free; usable
                //   capacity is capacity-1, matching Query's empty
                //   count): the next enqueue would block, so the
                //   whole FIFO submits as-is — including any
                //   unexpired held PAGE_DESTINATION reads, whose
                //   page lists may not be filled yet (a stale list
                //   completes that read with an error through its
                //   marker rather than freezing the queue; the
                //   oracle's late-list retry handles reissue).
                //   Held reads no longer exempt the lane here.
                // - Half-full queue, on automatic queues only
                //   (`auto_threshold`: explicit-submit queues report
                //   no threshold and keep their Submit-only shape):
                //   the plain prefix submits — leading plain reads
                //   and the markers ahead of the first held page
                //   read run in order, the held read and everything
                //   behind it (including the status behind it) stay
                //   queued. See `drain_plain_prefix`.
                //
                // A failed or deferred auto-drain must not trap this
                // enqueue or lose the incoming command: log it and
                // fall through, deferring the queued commands (still
                // in FIFO order) to the guest's next Submit or a
                // later auto-drain, and queue the new command behind
                // them. The lane may then exceed usable capacity
                // until that drain; completion stays in-order
                // because nothing is reordered or dropped.
                if matches!(slot, 3..=5 | 12) && !lane.commands.is_empty() {
                    let depth = lane.commands.len();
                    let capacity = lane.capacity;
                    let auto_enabled = lane.auto_threshold().is_some();
                    let full_at = capacity.max(2);
                    let half_at = ((full_at + 1) / 2).max(1);
                    if depth + 1 >= full_at {
                        if held_pages_pending {
                            static WARN_FULL_HELD: std::sync::Once = std::sync::Once::new();
                            WARN_FULL_HELD.call_once(|| {
                                eprintln!(
                                    "[DS-HELD-RELEASE] queue={p:#x} reason=full queue submits held page reads as-is"
                                )
                            });
                        }
                        match drain(&mut f, m, p, false, &service) {
                            // Deferred Ok: commands were requeued
                            // still pending, so the held keys must
                            // survive for the retry (as on poll).
                            Ok(()) if lane_is_empty(&f, p) => {
                                f.storage_batch.clear_held_pages(p);
                            }
                            Ok(()) => {}
                            Err(error) => eprintln!(
                                "[DS-AUTODRAIN] queue={p:#x} auto-drain failed ({error:?}); \
                                 deferring held commands to next Submit and preserving this enqueue"
                            ),
                        }
                    } else if auto_enabled && depth + 1 >= half_at {
                        match drain_plain_prefix(&mut f, m, p, &service) {
                            Ok(_) if lane_is_empty(&f, p) => {
                                f.storage_batch.clear_held_pages(p);
                            }
                            Ok(_) => {}
                            Err(error) => eprintln!(
                                "[DS-AUTODRAIN] queue={p:#x} half-full auto-drain failed ({error:?}); \
                                 deferring held commands to next Submit and preserving this enqueue"
                            ),
                        }
                    }
                }
                let mut queued_held_page = false;
                let mut queued_poll_to_clear: Option<(u64, usize)> = None;
                let command = match slot {
                    3 => {
                        let mut b = [0; 72];
                        let transfer = read(m, a.rdx, &mut b)
                            .map_err(|_| CIV_INVALIDARG)
                            .and_then(|()| request(&mut f, m, &service, p, &b));
                        match transfer {
                            Ok((transfer, page_destination)) => {
                                if page_destination {
                                    queued_held_page = true;
                                }
                                Command::Copy(transfer)
                            }
                            Err(hr) => {
                                if ds_trace_enabled() && ds_trace_budget() {
                                    eprintln!("[DS-ENQUEUE-FAILED] queue={p:#x} hr={hr:#x} tag={:#x}", q(&b, 56));
                                }
                                Command::Failed { hr, tag: q(&b, 56) }
                            }
                        }
                    }
                    4 => {
                        let i = a.r8 as u32 as usize;
                        let Some(st) = f.storage_batch.statuses.get_mut(&a.rdx) else {
                            return Ok(CIV_INVALIDARG);
                        };
                        let Some(entry) = st.values.get_mut(i) else {return Ok(CIV_INVALIDARG)};
                        let Some(refs) = st.refs.checked_add(1) else {return Ok(E_OUTOFMEMORY)};
                        st.refs = refs;
                        *entry = PENDING;
                        // A re-enqueued entry starts a fresh continuous
                        // pending-poll episode.
                        queued_poll_to_clear = Some((a.rdx, i));
                        if ds_trace_enabled() && ds_trace_budget() {
                            eprintln!("[DS-ENQUEUE-STATUS] queue={p:#x} status={:#x} index={i}", a.rdx);
                        }
                        Command::Marker(a.rdx, i)
                    }
                    5 => {
                        let (fence, value) = (a.rdx, a.r8);
                        if fence != 0 && value != u64::MAX
                            && fence_handlers.is_some_and(|h| h.retain(fence, m))
                        {
                            if ds_trace_enabled() && ds_trace_budget() {
                                eprintln!("[DS-ENQUEUE-FENCE] queue={p:#x} fence={fence:#x} value={value}");
                            }
                            Command::SignalFence(fence, value)
                        } else {
                            static WARN: std::sync::Once = std::sync::Once::new();
                            WARN.call_once(|| eprintln!("[DS-FENCE] skipped unavailable fence {fence:#x} on queue {p:#x}"));
                            if ds_trace_enabled() && ds_trace_budget() {
                                eprintln!("[DS-ENQUEUE-FENCE] queue={p:#x} fence={fence:#x} value={value} result=skipped");
                            }
                            Command::SkippedFence
                        }
                    }
                    6 => {
                        // First-submit latch for the staging-size gate
                        // (clause (a) of `State::note_guest_submit`):
                        // any QueueSubmit submits this factory, even on
                        // an empty lane, so set it before the drain.
                        f.storage_batch.note_guest_submit();
                        // Explicit Submit releases every held page read
                        // on this lane, in order, with the status
                        // behind them (drain runs the whole FIFO).
                        let markers: Vec<(u64, usize)> = f.storage_batch.queues.get(&p).map_or_else(Vec::new, |lane| {
                            lane.commands.iter().filter_map(|command| match command {
                                Command::Marker(array, entry) => Some((*array, *entry)),
                                _ => None,
                            }).collect()
                        });
                        if ds_trace_enabled() && ds_trace_budget() {
                            let lane = f.storage_batch.queues.get(&p);
                            let queued = lane.map_or(0, |lane| lane.commands.len());
                            let copies = lane.map_or(0, |lane| {
                                lane.commands
                                    .iter()
                                    .filter(|command| matches!(command, Command::Copy(_)))
                                    .count()
                            });
                            let fences_n = lane.map_or(0, |lane| {
                                lane.commands
                                    .iter()
                                    .filter(|command| {
                                        matches!(
                                            command,
                                            Command::SignalFence(..) | Command::SkippedFence
                                        )
                                    })
                                    .count()
                            });
                            let events_n = lane.map_or(0, |lane| {
                                lane.commands
                                    .iter()
                                    .filter(|command| matches!(command, Command::SetEvent(_)))
                                    .count()
                            });
                            eprintln!("[DS-SUBMIT] queue={p:#x} queued={queued} copies={copies} markers={} fences={fences_n} events={events_n}", markers.len());
                        }
                        drain(&mut f, m, p, false, &service)?;
                        // Only a drain that actually emptied the
                        // lane (markers published, nothing requeued
                        // by a staging/publish deferral) forgets the
                        // held keys and the poll episodes; a deferred
                        // Ok leaves both in place for the retry.
                        if lane_is_empty(&f, p) {
                            f.storage_batch.clear_held_pages(p);
                        }
                        let markers_total = markers.len();
                        let mut markers_published = 0usize;
                        for (status, index) in markers {
                            if marker_published_on_lane(&f, p, status, index) {
                                markers_published += 1;
                                f.storage_batch.clear_status_poll(status, index);
                            }
                        }
                        if ds_trace_enabled() && ds_trace_budget() {
                            eprintln!("[DS-SUBMIT-DONE] queue={p:#x} held={} markers_published={markers_published}/{markers_total}", f.storage_batch.queues.get(&p).map_or(0, |lane| lane.commands.len()));
                        }
                        return Ok(0)
                    }
                    7 => {
                        {
                            let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
                            lane.commands.retain(|cmd| match cmd {
                                Command::Copy(r) if super::ds_tag_matches(r.tag, a.rdx, a.r8) => {
                                    lane.bytes -= r.cost();
                                    false
                                }
                                Command::Failed {tag, ..} => !super::ds_tag_matches(*tag, a.rdx, a.r8),
                                _ => true,
                            });
                        }
                        // Cancelled copies are no longer held reads;
                        // drop the batch clock if none remain queued.
                        f.storage_batch.forget_held_page_if_none_queued(p);
                        if lane_is_empty(&f, p) {
                            f.storage_batch.forget_deferred(p);
                        }
                        return Ok(0)
                    }
                    12 => {
                        let Ok(event) = retain_event(&service, a.rdx) else {return Ok(CIV_INVALIDARG)};
                        if std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
                            eprintln!("[event-trace] DS QueueSetEvent queue={p:#x} handle={:#x} event_ptr={:p}", a.rdx, event);
                        }
                        if ds_trace_enabled() && ds_trace_budget() {
                            eprintln!("[DS-ENQUEUE-EVENT] queue={p:#x} handle={:#x} event_ptr={:p}", a.rdx, event);
                        }
                        Command::SetEvent(event)
                    }
                    _ => return Ok(NOT_IMPL),
                };
                let lane_was_empty = {
                    let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
                    if let Command::Copy(request) = &command {
                        lane.bytes += request.cost();
                    }
                    let was_empty = lane.commands.is_empty();
                    lane.commands.push_back(command);
                    was_empty
                };
                if queued_held_page {
                    f.storage_batch.note_held_page(p, Instant::now());
                }
                if let Some((status, index)) = queued_poll_to_clear {
                    f.storage_batch.clear_status_poll(status, index);
                }
                // Register-side `[ds-segments]` peek, only on the
                // empty-to-non-empty transition (a state change, not
                // per-enqueue): held now counts this command, totals
                // and generation are unchanged until a drain records
                // the pass. Young polls never reach this path.
                if lane_was_empty {
                    note_ds_segments_peek(
                        p,
                        ds_segment_counts(&f, p, &DsSegmentInputs::default()),
                    );
                }
                Ok(0)
            });
    }
    let expose = |name: &str| {
        reg.dynamic_trampolines()
            .expose(reg.service_index(PRIVATE, name).expect("storage method"))
    };
    (sn.map(expose), qn.map(expose))
}

/// Latest guest-memory clone captured from a DS queue call, for the
/// held-batch watchdog below. `GuestMemory` clones share the mapped
/// host backing; the wrapper's `Send` assertion covers handing the
/// clone to the watchdog thread, which only ever drains under the
/// Factory lock (the same lock every DS handler holds while it
/// lands bytes through its own clone).
struct WatchdogMemory(Option<GuestMemory>);
// SAFETY: see the field comment above.
unsafe impl Send for WatchdogMemory {}

fn watchdog_memory_slot() -> &'static Mutex<WatchdogMemory> {
    static SLOT: std::sync::OnceLock<Mutex<WatchdogMemory>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(WatchdogMemory(None)))
}

fn capture_watchdog_memory(m: &GuestMemory) {
    if let Ok(mut slot) = watchdog_memory_slot().lock() {
        // Always refresh the captured copy. The watchdog drains held
        // batches against this clone and publishes completions into
        // guest memory through it; a first-capture-only clone goes
        // stale while work is due, so drained completions land in a
        // snapshot the guest never sees (the 4200-vs-4226 lost-batch
        // freeze: held PAGE_DESTINATION batches drained into stale
        // memory, their guest callbacks never fired, and the
        // frontend semaphores they post stayed at zero forever).
        slot.0 = Some(m.clone());
    }
}

/// Spawn the held-batch watchdog once per process (mirroring the
/// oracle's independent release thread): every second, expire held
/// PAGE_DESTINATION batches past the hold delay and drain them,
/// whether or not the guest makes another DS call. The same tick
/// retries lanes whose last drain ended staging/publish-deferred
/// (`[DS-DEFER-RETRY]`): a deferred fence/event/marker publication
/// strands a guest parked INFINITE on that signal, because no
/// further DS call from it will ever retry the drain. This matters
/// when the guest main thread parks INFINITE on an event the DS
/// completion should set: no poll/Query/Enqueue would ever recur
/// to evaluate the timed release, and the event would never fire.
/// The thread sleeps (never spins) and lives for the process, as
/// the oracles' do. One `[DS-HELD-RELEASE] reason=watchdog` line
/// per held batch.
fn spawn_held_watchdog(shared: &Arc<Mutex<Factory>>, state: &Arc<super::super::ServicesState>) {
    static WATCHDOG: std::sync::Once = std::sync::Once::new();
    static REPORTED: std::sync::OnceLock<Mutex<std::collections::BTreeSet<(u64, String)>>> =
        std::sync::OnceLock::new();
    WATCHDOG.call_once(|| {
        let shared = Arc::clone(shared);
        let service = Arc::clone(state);
        let reported = REPORTED.get_or_init(|| Mutex::new(Default::default()));
        std::thread::spawn(move || {
            // UTILITY QoS (as the file workers): the 1 s sleep must
            // not run at DEFAULT priority. The lock+drain section
            // below promotes to DEFAULT via `DsWatchdogDrainGuard`
            // and demotes back before the next sleep.
            apply_host_qos(QOS_CLASS_UTILITY);
            let reported = reported;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                // Promote-on-wait for the lock+drain section only:
                // this thread blocks on file workers and on the
                // Factory mutex while draining, and the guard
                // restores UTILITY before the next 1 s sleep. The
                // marker also classifies worker jobs submitted by
                // this drain as watchdog-triggered (workers stay
                // at UTILITY for them; see `DsQosGuard`).
                let _watchdog_drain = DsWatchdogDrainGuard::enter();
                let mut f = match shared.lock() {
                    Ok(f) => f,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let hold = held_page_hold_delay();
                let now = Instant::now();
                let deferred = f.storage_batch.deferred_queues();
                let due: Vec<u64> = f
                    .storage_batch
                    .queues
                    .iter()
                    .filter(|(queue, lane)| {
                        !lane.closed
                            && (f.storage_batch.held_page_expired(**queue, hold, now)
                                || deferred.contains(queue))
                    })
                    .map(|(queue, _)| *queue)
                    .collect();
                if due.is_empty() {
                    // No held/deferred work: release the captured
                    // guest-memory copy instead of retaining gigabytes
                    // for idle ticks. The next DS call re-captures.
                    if let Ok(mut slot) = watchdog_memory_slot().lock() {
                        slot.0 = None;
                    }
                    continue;
                }
                // Take the captured guest-memory copy only once work is
                // known to be due; idle ticks above never pay for it.
                // Draining in place (restored below) avoids a second
                // full deep copy per due tick.
                let mut taken_slot = false;
                let mut memory = {
                    let Ok(mut slot) = watchdog_memory_slot().lock() else {
                        continue;
                    };
                    match slot.0.take() {
                        Some(m) => {
                            taken_slot = true;
                            m
                        }
                        None => continue,
                    }
                };
                let mut drained_any = false;
                for queue in due {
                    let batch = f
                        .storage_batch
                        .held_pages
                        .get(&queue)
                        .map(|held| format!("{:?}", held.since));
                    if let Some(batch) = &batch
                        && let Ok(mut seen) = reported.lock()
                        && seen.insert((queue, batch.clone()))
                    {
                        eprintln!(
                            "[DS-HELD-RELEASE] queue={queue:#x} reason=watchdog timed hold expired"
                        );
                    }
                    if deferred.contains(&queue) {
                        eprintln!(
                            "[DS-DEFER-RETRY] queue={queue:#x} reason=watchdog retrying deferred drain"
                        );
                    }
                    match drain(&mut f, &mut memory, queue, false, &service) {
                        Ok(()) => {
                            drained_any = true;
                            if lane_is_empty(&f, queue) {
                                f.storage_batch.clear_held_pages(queue);
                            }
                        }
                        Err(error) => {
                            f.storage_batch.forget_deferred(queue);
                            eprintln!(
                                "[DS-HELD-RELEASE] queue={queue:#x} watchdog release failed ({error:?}); held reads stay queued"
                            );
                        }
                    }
                }
                // Restore the taken copy for the next tick unless a DS
                // call re-captured a fresher one meanwhile.
                if taken_slot
                    && let Ok(mut slot) = watchdog_memory_slot().lock()
                    && slot.0.is_none()
                {
                    slot.0 = Some(memory);
                }
                if drained_any {
                    service.hooks.signal();
                    service.hooks.bump_wake_generation();
                }
                // Prune reported batches that are no longer current.
                if let Ok(mut seen) = reported.lock() {
                    seen.retain(|(queue, batch)| {
                        f.storage_batch
                            .held_pages
                            .get(queue)
                            .is_some_and(|held| format!("{:?}", held.since) == *batch)
                    });
                }
            }
        });
    });
}

#[cfg(test)]
fn ds_poll_fixture() -> (
    ImportRegistry,
    Arc<Mutex<Factory>>,
    Arc<super::super::ServicesState>,
    GuestMemory,
) {
    let service = Arc::new(super::super::ServicesState::new(Arc::new(
        super::super::MockClock::new(0),
    )));
    let mut f = Factory::default();
    f.storage_batch.statuses.insert(
        2,
        Status {
            refs: 3,
            identity: UNKNOWN,
            values: vec![PENDING, PENDING],
        },
    );
    f.storage_batch.queues.insert(
        3,
        Lane {
            refs: 1,
            identity: UNKNOWN,
            capacity: 8,
            memory_source: true,
            priority: 0,
            name: 0,
            options: 1,
            closed: false,
            bytes: 0,
            first_failure: 0,
            commands: VecDeque::from([Command::Marker(2, 0)]),
        },
    );
    let shared = Arc::new(Mutex::new(f));
    let mut reg = ImportRegistry::new();
    register(&mut reg, &shared, &service);
    (reg, shared, service, GuestMemory::new())
}

#[cfg(test)]
fn ds_poll_invoke(
    reg: &ImportRegistry,
    m: &mut GuestMemory,
    name: &str,
    rcx: u64,
    rdx: u64,
) -> Result<u64, ExitReason> {
    let b = reg.binding(PRIVATE, name).unwrap();
    (b.handler)(
        &Win64Args {
            rcx,
            rdx,
            r8: 0,
            r9: 0,
            rsp: 0,
        },
        &mut crate::CpuState::new(0, 0),
        m,
    )
}

/// Polling is a pure status read: with garbage in the upper half of
/// rdx the u32 index still truncates to entry 0, but nothing executes —
/// the queued marker, the status values and the status refs are all
/// untouched, and entry 0 stays pending. Only the guest's explicit
/// Submit runs the held marker, in order, after which the same poll
/// reports completion.
#[cfg(test)]
#[test]
fn ds_status_poll_truncates_index_without_executing() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0xffff_ffff_0000_0000),
        Ok(0)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 0),
        Ok(PENDING)
    );
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
        assert_eq!(f.storage_batch.statuses[&2].refs, 3);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
        assert_eq!(f.storage_batch.statuses[&2].refs, 2);
        assert!(f.storage_batch.queues[&3].commands.is_empty());
    }
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 0),
        Ok(0)
    );
}

/// An entry nobody queued stays pending on poll, and the poll executes
/// nothing past commands still held ahead of it: the marker queued for
/// entry 0 remains queued and both entries remain pending.
#[cfg(test)]
#[test]
fn ds_status_poll_without_a_queued_marker_stays_pending() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 1),
        Ok(PENDING)
    );
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
}

/// The full-queue gate auto-drains held unsubmitted work before
/// accepting the command that would overflow, and the incoming command
/// is preserved behind the drained prefix — never lost. Enqueueing a
/// second marker at capacity 2 first completes the queued first
/// marker (auto-drain), then queues the second, which a later Submit
/// completes in order.
#[cfg(test)]
#[test]
fn ds_full_queue_gate_autodrains_and_preserves_incoming_command() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    shared
        .lock()
        .unwrap()
        .storage_batch
        .queues
        .get_mut(&3)
        .unwrap()
        .capacity = 2;
    let b = reg.binding(PRIVATE, "QueueEnqueueStatus").unwrap();
    let invoke = |m: &mut GuestMemory| {
        (b.handler)(
            &Win64Args {
                rcx: 3,
                rdx: 2,
                r8: 1,
                r9: 0,
                rsp: 0,
            },
            &mut crate::CpuState::new(0, 0),
            m,
        )
    };
    assert_eq!(invoke(&mut m), Ok(0));
    {
        let f = shared.lock().unwrap();
        // Auto-drain ran the held Marker(2, 0): entry 0 completed and
        // released its status ref; the incoming Marker(2, 1) is queued
        // (and took its own ref), still pending.
        assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
        assert_eq!(f.storage_batch.statuses[&2].refs, 3);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
        assert!(matches!(
            f.storage_batch.queues[&3].commands.front(),
            Some(Command::Marker(2, 1))
        ));
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, 0]);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Out-of-range poll indices read E_INVALIDARG; IsComplete reports
/// that as done, matching the reference model's status_result /
/// is_complete pair, instead of faulting the polling guest.
#[cfg(test)]
#[test]
fn ds_status_poll_out_of_range_index_completes_with_invalidarg() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 7),
        Ok(1)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 7),
        Ok(CIV_INVALIDARG)
    );
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
}

/// PAGE_DESTINATION requests enqueue as held reads (flagged for the
/// register handler's held bookkeeping), not NOT_IMPL failures: they
/// execute to their destination only on Submit, timed expiry, or the
/// >2 s poll release. BCPack requests (bits 1-4) enqueue normally and
/// decode at execute; only the formats with no decoder (2 and 8-15)
/// stay NOT_IMPL.
#[cfg(test)]
#[test]
fn ds_page_requests_enqueue_held_and_bcpack_requests_enqueue() {
    let service = super::super::ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut f = Factory::default();
    let mut memory = GuestMemory::new();
    let heap = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    f.storage_batch.queues.insert(
        9,
        Lane {
            refs: 1,
            identity: UNKNOWN,
            capacity: 8,
            memory_source: true,
            priority: 0,
            name: 0,
            options: 1,
            closed: false,
            bytes: 0,
            first_failure: 0,
            commands: VecDeque::new(),
        },
    );
    let req = |options: u64| {
        let mut b = [0u8; 72];
        b[0..8].copy_from_slice(&options.to_le_bytes());
        b[8..16].copy_from_slice(&(heap + 0x200).to_le_bytes());
        b[24..28].copy_from_slice(&4u32.to_le_bytes());
        b[32..40].copy_from_slice(&heap.to_le_bytes());
        b[48..52].copy_from_slice(&4u32.to_le_bytes());
        b
    };
    let (page, held) = request(&mut f, &memory, &service, 9, &req((1 << 21) | (1 << 22)))
        .expect("page-destination request enqueues held");
    assert!(held);
    assert_eq!(page.destination, heap + 0x200);
    // BC7 BCPack from memory source enqueues with its format recorded.
    let (bc7, held) = request(&mut f, &memory, &service, 9, &req((7 << 1) | (1 << 22)))
        .expect("bcpack request enqueues");
    assert!(!held);
    assert_eq!(bc7.bcpack, 7);
    assert!(!bc7.zlib);
    // BC2 has no decoder here, and format 9 is not a BC format at all.
    assert_eq!(
        request(&mut f, &memory, &service, 9, &req((2 << 1) | (1 << 22))).err(),
        Some(NOT_IMPL)
    );
    assert_eq!(
        request(&mut f, &memory, &service, 9, &req((9 << 1) | (1 << 22))).err(),
        Some(NOT_IMPL)
    );
    // zlib+BCPack carries the intermediate size through.
    let mut chained = req(1 | (4 << 1) | (1 << 22));
    chained[52..56].copy_from_slice(&123u32.to_le_bytes());
    let (chained, held) = request(&mut f, &memory, &service, 9, &chained).expect("chained request");
    assert!(!held);
    assert_eq!(
        (chained.zlib, chained.bcpack, chained.intermediate),
        (true, 4, 123)
    );
    let (_, held) = request(&mut f, &memory, &service, 9, &req(1 << 22)).expect("plain request");
    assert!(!held);
}

/// Held-page fixture on the poll fixture's lane 3 / status 2: one
/// PAGE_DESTINATION copy (recorded held) in front of marker (2, 0),
/// source bytes at `heap+0x200`, destination at `heap+0x300`.
#[cfg(test)]
fn ds_held_page_fixture() -> (ImportRegistry, Arc<Mutex<Factory>>, GuestMemory, u64) {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    let heap = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    m.write_bytes(heap + 0x200, b"abcd").unwrap();
    // Destination is the page list at heap+0x180, listing heap+0x300.
    m.write_bytes(heap + 0x180, &(heap + 0x300).to_le_bytes())
        .unwrap();
    let transfer = Transfer {
        source: Source::Memory(heap + 0x200),
        destination: heap + 0x180,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 7,
        page_destination: true,
        page_offset: 0,
    };
    let mut f = shared.lock().unwrap();
    let lane = f.storage_batch.queues.get_mut(&3).unwrap();
    lane.commands = VecDeque::from([Command::Copy(transfer), Command::Marker(2, 0)]);
    lane.bytes = PENDING_REQUEST_BYTES;
    f.storage_batch.note_held_page(3, Instant::now());
    drop(f);
    (reg, shared, m, heap)
}

#[cfg(test)]
fn ds_held_destination(m: &GuestMemory, heap: u64) -> [u8; 4] {
    let mut written = [0u8; 4];
    m.read_bytes(heap + 0x300, &mut written).unwrap();
    written
}

/// A poll of a status behind a held page read executes nothing while
/// the pending poll is young; once the entry has been polled
/// continuously pending for over 2 s, the poll releases the held read
/// through its marker (in order, status completing behind it), logs
/// the lane state, and the same poll then reports completion.
#[cfg(test)]
#[test]
fn ds_held_page_poll_releases_after_two_seconds_continuous_pending() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
        assert_eq!(f.storage_batch.held_page_count(3), 1);
    }
    // Age the open poll episode past the 2 s release threshold.
    shared
        .lock()
        .unwrap()
        .storage_batch
        .status_polls
        .get_mut(&(2, 0))
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.statuses[&2].refs, 2);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(!f.storage_batch.status_polls.contains_key(&(2, 0)));
}

/// The timed release (VICTORY_DSTORAGE_HOLD_MS, default 2 s): once the
/// held batch's hold has expired, the next poll releases it through
/// its marker even if this entry was only just polled.
#[cfg(test)]
#[test]
fn ds_held_page_timed_release_fires_on_poll() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    shared
        .lock()
        .unwrap()
        .storage_batch
        .held_pages
        .get_mut(&3)
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Clock-first expiry keeps the old conjunction exactly: a young
/// clock refuses, an absent clock refuses, an aged clock with a
/// held copy queued accepts (and is the only lane reported by
/// `expired_held_queues`), and an aged clock over a lane with no
/// held copy queued refuses again — the structural count still
/// decides once the clock passes.
#[cfg(test)]
#[test]
fn ds_held_page_expired_clock_first_semantics() {
    let (_reg, shared, _m, _heap) = ds_held_page_fixture();
    let hold = Duration::from_secs(2);
    let now = Instant::now();
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.held_page_count(3), 1);
        assert!(!f.storage_batch.held_page_expired(3, hold, now));
        assert_eq!(f.storage_batch.expired_held_queues(hold, now), Vec::<u64>::new());
        assert!(!f.storage_batch.held_page_expired(9, hold, now));
    }
    shared
        .lock()
        .unwrap()
        .storage_batch
        .held_pages
        .get_mut(&3)
        .unwrap()
        .since = now - Duration::from_secs(3);
    {
        let f = shared.lock().unwrap();
        assert!(f.storage_batch.held_page_expired(3, hold, now));
        assert_eq!(f.storage_batch.expired_held_queues(hold, now), vec![3]);
    }
    // Aged clock but no held copy queued any more: refuse.
    {
        let mut f = shared.lock().unwrap();
        f.storage_batch
            .queues
            .get_mut(&3)
            .unwrap()
            .commands
            .retain(|command| !matches!(command, Command::Copy(_)));
        assert_eq!(f.storage_batch.held_page_count(3), 0);
        assert!(!f.storage_batch.held_page_expired(3, hold, now));
        assert_eq!(f.storage_batch.expired_held_queues(hold, now), Vec::<u64>::new());
        // No clock at all: refuse even with the aged timestamp gone.
        f.storage_batch.held_pages.remove(&3);
        assert!(!f.storage_batch.held_page_expired(3, hold, now));
    }
}

/// An expired held batch on a lane that does NOT hold the polled
/// marker must not release the marker's lane on a young poll: the
/// deferred marker scan runs (an expired lane exists), the due
/// filter keeps only marker lanes that are themselves due, and
/// nothing executes.
#[cfg(test)]
#[test]
fn ds_poll_young_with_expired_other_lane_releases_nothing() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    {
        let mut f = shared.lock().unwrap();
        // Lane 4: one held copy, clock aged past the hold, no marker.
        let transfer = match &f.storage_batch.queues[&3].commands[0] {
            Command::Copy(transfer) => Transfer { ..clone_transfer(transfer) },
            _ => panic!("fixture front is the held copy"),
        };
        f.storage_batch.queues.insert(
            4,
            Lane {
                refs: 1,
                identity: UNKNOWN,
                capacity: 8,
                memory_source: true,
                priority: 0,
                name: 0,
                options: 1,
                closed: false,
                bytes: PENDING_REQUEST_BYTES,
                first_failure: 0,
                commands: VecDeque::from([Command::Copy(transfer)]),
            },
        );
        f.storage_batch.note_held_page(4, Instant::now() - Duration::from_secs(3));
    }
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
    assert_eq!(f.storage_batch.queues[&4].commands.len(), 1);
}

/// Explicit Submit releases held page reads to the destination mapped
/// by then, completing the status behind them and clearing the held
/// state, without any poll having run them.
#[cfg(test)]
#[test]
fn ds_held_page_submit_releases_to_mapped_destination() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Poll breaker without any held-key bookkeeping: a plain batch
/// queued in front of its marker (no PAGE_DESTINATION copy, so no
/// held key was ever recorded) still executes through the marker
/// once the entry has been polled continuously pending past the
/// release threshold — a held-key mismatch must not disarm it.
#[cfg(test)]
#[test]
fn ds_plain_batch_poll_releases_after_hold_without_held_keys() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    let heap = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    m.write_bytes(heap + 0x200, b"abcd").unwrap();
    let transfer = Transfer {
        source: Source::Memory(heap + 0x200),
        destination: heap + 0x300,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 7,
        page_destination: false,
        page_offset: 0,
    };
    {
        let mut f = shared.lock().unwrap();
        let lane = f.storage_batch.queues.get_mut(&3).unwrap();
        lane.commands = VecDeque::from([Command::Copy(transfer), Command::Marker(2, 0)]);
        lane.bytes = PENDING_REQUEST_BYTES;
        assert_eq!(f.storage_batch.held_page_count(3), 0);
    }
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    shared
        .lock()
        .unwrap()
        .storage_batch
        .status_polls
        .get_mut(&(2, 0))
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// A poll-triggered drain deferred by publish contention returns
/// `Ok` with the marker requeued still `PENDING`: the prefix's held
/// keys (and the poll episode) must survive, and a later poll —
/// still primed by the retained episode — completes the marker.
#[cfg(test)]
#[test]
fn ds_deferred_poll_drain_retains_held_keys_and_later_poll_completes() {
    let (reg, shared, service, mut m) = ds_poll_fixture();
    let heap = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    m.write_bytes(heap + 0x200, b"abcd").unwrap();
    m.write_bytes(heap + 0x180, &(heap + 0x300).to_le_bytes())
        .unwrap();
    let transfer = Transfer {
        source: Source::Memory(heap + 0x200),
        destination: heap + 0x180,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 7,
        page_destination: true,
        page_offset: 0,
    };
    {
        let mut f = shared.lock().unwrap();
        let lane = f.storage_batch.queues.get_mut(&3).unwrap();
        lane.commands = VecDeque::from([Command::Copy(transfer), Command::Marker(2, 0)]);
        lane.bytes = PENDING_REQUEST_BYTES;
        f.storage_batch.note_held_page(3, Instant::now());
    }
    // Age the poll episode past the breaker threshold, then hold the
    // graphics lock so the drain's `publish` defers at the marker.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    shared
        .lock()
        .unwrap()
        .storage_batch
        .status_polls
        .get_mut(&(2, 0))
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    let held_graphics = service.graphics.lock().unwrap();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
        assert_eq!(f.storage_batch.held_page_count(3), 1);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
        assert!(f.storage_batch.status_polls.contains_key(&(2, 0)));
    }
    drop(held_graphics);
    // The retained episode keeps the breaker due: this poll replays
    // the deferred prefix and completes the marker behind it.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert!(!f.storage_batch.status_polls.contains_key(&(2, 0)));
}

/// Full queue with an unexpired held page read: the enqueue that
/// would overflow submits the held read as-is instead of blocking
/// behind (or exceeding) capacity, and the held state is forgotten
/// only because that drain actually emptied the lane.
#[cfg(test)]
#[test]
fn ds_full_queue_submits_held_page_read_as_is() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    shared
        .lock()
        .unwrap()
        .storage_batch
        .queues
        .get_mut(&3)
        .unwrap()
        .capacity = 2;
    // Depth 2 (held copy + marker) at capacity 2: this enqueue is
    // the one that would overflow usable capacity.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "QueueEnqueueStatus", 3, 2),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.held_page_count(3), 0);
        // The incoming marker was preserved behind the drained
        // prefix; it re-pended entry 0 at enqueue.
        assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Half-full auto-submit on an automatic queue runs the leading
/// plain prefix (and publishes the marker ahead of the held read,
/// in order) while the held page read and the status behind it
/// stay queued until Submit.
#[cfg(test)]
#[test]
fn ds_half_full_autosubmit_executes_plain_prefix_in_order() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    let heap = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    m.write_bytes(heap + 0x200, b"abcd").unwrap();
    let copy = |destination: u64, tag: u64| Transfer {
        source: Source::Memory(heap + 0x200),
        destination,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag,
        page_destination: false,
        page_offset: 0,
    };
    m.write_bytes(heap + 0x180, &(heap + 0x310).to_le_bytes())
        .unwrap();
    let held = Transfer {
        page_destination: true,
        destination: heap + 0x180,
        tag: 8,
        ..copy(heap + 0x310, 8)
    };
    {
        let mut f = shared.lock().unwrap();
        let lane = f.storage_batch.queues.get_mut(&3).unwrap();
        lane.capacity = 8;
        lane.options = 0; // automatic queue: reports a threshold
        lane.commands = VecDeque::from([
            Command::Copy(copy(heap + 0x300, 7)),
            Command::Marker(2, 0),
            Command::Copy(held),
            Command::Copy(copy(heap + 0x320, 9)),
            Command::Marker(2, 1),
        ]);
        lane.bytes = 3 * PENDING_REQUEST_BYTES;
        f.storage_batch.note_held_page(3, Instant::now());
    }
    // Depth 4 reaches the rounded-up half of capacity 8 on this
    // enqueue (QueueSignal with no fence queues a skipped fence
    // behind everything, triggering the gate without side effects).
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSignal", 3, 0), Ok(0));
    let mut written = [0u8; 4];
    m.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    m.read_bytes(heap + 0x310, &mut written).unwrap();
    assert_eq!(written, [0u8; 4]);
    // Segregation: the plain read behind the held copy also ran.
    m.read_bytes(heap + 0x320, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    {
        let f = shared.lock().unwrap();
        // Plain prefix published in order; the status behind the
        // held read still waits.
        assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
        assert_eq!(f.storage_batch.held_page_count(3), 1);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 3);
        assert!(matches!(
            f.storage_batch.queues[&3].commands.front(),
            Some(Command::Copy(_))
        ));
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    m.read_bytes(heap + 0x310, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, 0]);
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Staging resize is locked by the first Submit, not by queue
/// creation: the fixture lane (and its queued marker) already exist,
/// yet resizing succeeds until QueueSubmit, and is refused — with
/// size and budget unchanged — from then on.
#[cfg(test)]
#[test]
fn ds_staging_resize_locked_by_first_submit_not_queue_creation() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    {
        let mut f = shared.lock().unwrap();
        assert!(!f.storage_batch.queues.is_empty());
        assert!(!f.storage_batch.has_submitted());
        assert_eq!(civ_staging(&mut f, (64 * CIV_MIB) as u32), 0);
        assert_eq!(f.storage_batch.staging_budget(), 64 * CIV_MIB as u64);
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    let mut f = shared.lock().unwrap();
    assert!(f.storage_batch.has_submitted());
    assert_eq!(civ_staging(&mut f, (16 * CIV_MIB) as u32), CIV_INVALIDARG);
    assert_eq!(civ_staging(&mut f, 0), CIV_INVALIDARG);
    assert_eq!(f.staging_size, 64 * CIV_MIB);
    assert_eq!(f.storage_batch.staging_budget(), 64 * CIV_MIB as u64);
}

/// Clause (a) of the submit latch: a QueueSubmit on an empty lane is
/// still a submit — it locks the staging size even though its drain
/// extracted nothing.
#[cfg(test)]
#[test]
fn ds_empty_submit_still_latches_staging_lock() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    shared
        .lock()
        .unwrap()
        .storage_batch
        .queues
        .get_mut(&3)
        .unwrap()
        .commands
        .clear();
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    let mut f = shared.lock().unwrap();
    assert!(f.storage_batch.has_submitted());
    assert_eq!(civ_staging(&mut f, (16 * CIV_MIB) as u32), CIV_INVALIDARG);
}

/// A plain copy shorter than its destination enqueues (and copies only
/// the source bytes at execute); a plain source larger than the
/// destination is E_INVALIDARG. Destination mapping is not checked at
/// enqueue: a destination the guest has not mapped yet still enqueues.
#[cfg(test)]
#[test]
fn ds_plain_short_copy_enqueues_and_long_copy_is_invalidarg() {
    let service = super::super::ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut f = Factory::default();
    let mut memory = GuestMemory::new();
    let heap = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    f.storage_batch.queues.insert(
        9,
        Lane {
            refs: 1,
            identity: UNKNOWN,
            capacity: 8,
            memory_source: true,
            priority: 0,
            name: 0,
            options: 1,
            closed: false,
            bytes: 0,
            first_failure: 0,
            commands: VecDeque::new(),
        },
    );
    let req = |input: u32, output: u32, destination: u64| {
        let mut b = [0u8; 72];
        b[0..8].copy_from_slice(&(1u64 << 22).to_le_bytes());
        b[8..16].copy_from_slice(&destination.to_le_bytes());
        b[24..28].copy_from_slice(&output.to_le_bytes());
        b[32..40].copy_from_slice(&heap.to_le_bytes());
        b[48..52].copy_from_slice(&input.to_le_bytes());
        b
    };
    // input 4 < output 16: accepted.
    assert!(request(&mut f, &memory, &service, 9, &req(4, 16, heap + 0x200)).is_ok());
    // input 16 > output 4: E_INVALIDARG, not a silent truncation.
    assert_eq!(
        request(&mut f, &memory, &service, 9, &req(16, 4, heap + 0x200)).err(),
        Some(CIV_INVALIDARG)
    );
    // Destination not yet mapped (the guest maps it at Submit): the
    // request still enqueues; validation is deferred to execute.
    assert!(request(&mut f, &memory, &service, 9, &req(4, 16, 0xdead_0000)).is_ok());
}

/// Query reports capacity-1 usable slots: the empty count is
/// (capacity - 1) - queued, for both query shapes.
#[cfg(test)]
#[test]
fn ds_query_reports_capacity_minus_one_usable_slots() {
    let f = Factory::default();
    let mut memory = GuestMemory::new();
    let heap = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let lane = Lane {
        refs: 1,
        identity: UNKNOWN,
        capacity: 4,
        memory_source: true,
        priority: 0,
        name: 0,
        options: 1,
        closed: false,
        bytes: 0,
        first_failure: 0,
        commands: VecDeque::from([Command::Marker(2, 0)]),
    };
    let mut out = [0u8; 40];
    assert_eq!(query(&f, &lane, &mut memory, heap, false), Ok(0));
    memory.read_bytes(heap, &mut out).unwrap();
    assert_eq!(u16::from_le_bytes(out[8..10].try_into().unwrap()), 4);
    assert_eq!(u16::from_le_bytes(out[24..26].try_into().unwrap()), 2);
    assert_eq!(u16::from_le_bytes(out[26..28].try_into().unwrap()), 0);
    let lane = Lane { options: 0, ..lane };
    assert_eq!(query(&f, &lane, &mut memory, heap, true), Ok(0));
    memory.read_bytes(heap, &mut out).unwrap();
    assert_eq!(u16::from_le_bytes(out[32..34].try_into().unwrap()), 2);
    assert_eq!(u16::from_le_bytes(out[34..36].try_into().unwrap()), 3);
}

/// The poll-release breaker is env-tunable (`XENORA_DS_POLL_RELEASE_MS`)
/// with the previous 2 s behavior as the default for unset and
/// unparsable values; an explicit `0` is honored. The process env
/// itself is not exercised here: `held_page_poll_release` reads it
/// once via `OnceLock`, so only the pure parse is pinned.
#[cfg(test)]
#[test]
fn ds_poll_release_ms_parse_defaults_to_2000_and_honors_values() {
    assert_eq!(parse_ds_poll_release_ms(None), Duration::from_millis(2000));
    assert_eq!(
        parse_ds_poll_release_ms(Some("250")),
        Duration::from_millis(250)
    );
    assert_eq!(
        parse_ds_poll_release_ms(Some(" 1500 ")),
        Duration::from_millis(1500)
    );
    assert_eq!(parse_ds_poll_release_ms(Some("0")), Duration::ZERO);
    assert_eq!(
        parse_ds_poll_release_ms(Some("junk")),
        Duration::from_millis(2000)
    );
    assert_eq!(
        parse_ds_poll_release_ms(Some("-5")),
        Duration::from_millis(2000)
    );
}
