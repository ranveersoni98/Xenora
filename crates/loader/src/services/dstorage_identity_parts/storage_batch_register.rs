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
/// How long a status entry may be polled continuously pending before
/// the poll releases the held page reads standing in front of its
/// marker (oracle `POLLING`).
const HELD_PAGE_POLL_RELEASE: Duration = Duration::from_secs(2);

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
        || (mem && offset != 0)
        || offset.checked_add(input as u64).is_none()
        || lane.bytes > MAX_BYTES - PENDING_REQUEST_BYTES
    {
        return Err(CIV_INVALIDARG);
    }
    let source = if mem {
        memory
            .validate_access(source_ptr, input, "read")
            .map_err(|_| CIV_INVALIDARG)?;
        Source::Memory(source_ptr)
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
            offset,
        )
    };
    if std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some() {
        eprintln!(
            "[DS-REQUEST] memory={mem} zlib={zlib} bcpack={bcpack} intermediate={intermediate} offset={offset:#x} input={input} output={output}"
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
        },
        page_destination,
    ))
}

/// Held page-read keys on `queue`'s commands strictly before the
/// `(status, index)` marker, in queue order (multiset-matched against
/// the lane's held keys, so identical plain copies queued alongside
/// are not mistaken for held ones beyond their recorded count).
fn held_prefix_keys(
    f: &Factory,
    queue: u64,
    status: u64,
    index: usize,
) -> Vec<(u64, usize, usize, u64)> {
    let Some(lane) = f.storage_batch.queues.get(&queue) else {
        return Vec::new();
    };
    let mut held = f.storage_batch.held_page_keys(queue);
    let mut keys = Vec::new();
    for command in &lane.commands {
        match command {
            Command::Marker(array, entry) if *array == status && *entry == index => break,
            Command::Copy(transfer) => {
                let key = transfer.held_key();
                if let Some(count) = held.get_mut(&key)
                    && *count > 0
                {
                    *count -= 1;
                    keys.push(key);
                }
            }
            _ => {}
        }
    }
    keys
}

/// Queues holding the `(status, index)` marker with at least one held
/// page read queued before it: exactly the lanes a poll/timed release
/// through that marker may run, in queue order.
fn queues_with_held_before_marker(f: &Factory, status: u64, index: usize) -> Vec<u64> {
    f.storage_batch
        .queues
        .keys()
        .copied()
        .filter(|queue| !held_prefix_keys(f, *queue, status, index).is_empty())
        .collect()
}

/// Multiset of copy keys queued on `lane`, for cancel bookkeeping:
/// keys removed by a cancel pass are forgotten from the held set.
fn copy_key_counts(lane: &Lane) -> BTreeMap<(u64, usize, usize, u64), usize> {
    let mut counts = BTreeMap::new();
    for command in &lane.commands {
        if let Command::Copy(transfer) = command {
            *counts.entry(transfer.held_key()).or_insert(0) += 1;
        }
    }
    counts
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
                    // guest's Submit (or the full-queue auto-drain in
                    // the queue handlers below) — never at a poll,
                    // which would execute against destinations/pages
                    // the guest has not mapped yet in its own submit
                    // path. The exception is a held PAGE_DESTINATION
                    // batch standing in front of this entry's marker:
                    // once the entry has been polled continuously
                    // pending for HELD_PAGE_POLL_RELEASE (2 s), or the
                    // held batch's timed hold has expired
                    // (VICTORY_DSTORAGE_HOLD_MS, default 2 s), the poll
                    // releases those held reads through the marker, in
                    // queue order, logs the lane state once per poll
                    // episode, and only then reads the entry. A poll
                    // with no held page reads ahead of its marker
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
                        let poll_due = pending_for >= HELD_PAGE_POLL_RELEASE;
                        let hold = held_page_hold_delay();
                        let due_queues: Vec<(u64, Vec<(u64, usize, usize, u64)>)> =
                            queues_with_held_before_marker(&f, a.rcx, index)
                                .into_iter()
                                .filter_map(|queue| {
                                    let timed =
                                        f.storage_batch.held_page_expired(queue, hold, now);
                                    poll_due
                                        .then_some(queue)
                                        .or(timed.then_some(queue))
                                        .map(|queue| {
                                            (queue, held_prefix_keys(&f, queue, a.rcx, index))
                                        })
                                })
                                .collect();
                        if !due_queues.is_empty() {
                            if !reported {
                                log_held_lanes(&f, "a queue holds what the title polls for");
                                eprintln!(
                                    "[DS-HELD-RELEASE] status={:#x} index={index} polls={polls} \
                                     pending_ms={} reason={} queues={}",
                                    a.rcx,
                                    pending_for.as_millis(),
                                    if poll_due {
                                        "poll>2s"
                                    } else {
                                        "timed hold expired"
                                    },
                                    due_queues
                                        .iter()
                                        .map(|(queue, _)| format!("{queue:#x}"))
                                        .collect::<Vec<_>>()
                                        .join(",")
                                );
                                f.storage_batch.mark_status_poll_reported(a.rcx, index);
                            }
                            for (queue, keys) in &due_queues {
                                // Through-marker drain only: the held
                                // reads run first, in order, so the
                                // status completes behind them; later
                                // commands stay queued for their own
                                // submit or poll.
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
                                for key in keys {
                                    f.storage_batch.forget_held_page_key(*queue, key);
                                }
                            }
                            f.storage_batch.clear_status_poll(a.rcx, index);
                            let st = f.storage_batch.statuses.get(&a.rcx).ok_or(LIMIT)?;
                            hr = *st.values.get(index).ok_or(LIMIT)?;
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
                            Ok(())=>f.storage_batch.clear_held_pages(p),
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
                let mut held_pages_pending=f.storage_batch.held_page_count(p)>0;
                if matches!(slot, 3..=5 | 12)
                    && held_pages_pending
                    && f.storage_batch.queues.get(&p).is_some_and(|lane|!lane.closed)
                    && f.storage_batch.held_page_expired(p, held_page_hold_delay(), Instant::now())
                {
                    log_held_lanes(&f, "held page reads timed out");
                    eprintln!("[DS-HELD-RELEASE] queue={p:#x} reason=timed hold expired (Enqueue)");
                    match drain(&mut f, m, p, false, &service) {
                        Ok(())=>{f.storage_batch.clear_held_pages(p);held_pages_pending=false},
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
                // Requests must not execute before the guest's Submit: the
                // guest maps destinations and fills source/page lists in its
                // own submit path, after enqueueing. The only automatic
                // drain is the last-resort full-queue self-submit (as in
                // the reference model's `queue`): one slot always stays
                // free (usable capacity is capacity-1, matching Query's
                // empty count), and it fires only when the queue is full
                // with unsubmitted work — every queued command here is by
                // definition unsubmitted, so a non-empty lane at capacity
                // qualifies. No half-capacity or post-enqueue auto-submit.
                //
                // A failed auto-drain must not trap this enqueue or lose
                // the incoming command: log it and fall through, deferring
                // the held commands (still in FIFO order) to the guest's
                // next Submit or a later auto-drain, and queue the new
                // command behind them. The lane may then exceed usable
                // capacity until that drain; completion stays in-order
                // because nothing is reordered or dropped.
                // Held PAGE_DESTINATION reads are exempt from this
                // auto-drain while unexpired: executing them here
                // would read page lists the guest has not filled yet.
                // The lane may exceed usable capacity until Submit, a
                // timed release, or a >2 s poll releases them; in-order
                // completion is preserved because nothing is reordered.
                if matches!(slot, 3..=5 | 12)
                    && !held_pages_pending
                    && !lane.commands.is_empty()
                    && lane.commands.len() + 1 >= lane.capacity.max(2)
                    && let Err(error) = drain(&mut f, m, p, false, &service)
                {
                    eprintln!(
                        "[DS-AUTODRAIN] queue={p:#x} auto-drain failed ({error:?}); \
                         deferring held commands to next Submit and preserving this enqueue"
                    );
                }
                let mut queued_page_key: Option<(u64, usize, usize, u64)> = None;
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
                                    queued_page_key = Some(transfer.held_key());
                                }
                                Command::Copy(transfer)
                            }
                            Err(hr) => Command::Failed { hr, tag: q(&b, 56) },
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
                        Command::Marker(a.rdx, i)
                    }
                    5 => {
                        let (fence, value) = (a.rdx, a.r8);
                        if fence != 0 && value != u64::MAX
                            && fence_handlers.is_some_and(|h| h.retain(fence, m))
                        {
                            Command::SignalFence(fence, value)
                        } else {
                            static WARN: std::sync::Once = std::sync::Once::new();
                            WARN.call_once(|| eprintln!("[DS-FENCE] skipped unavailable fence {fence:#x} on queue {p:#x}"));
                            Command::SkippedFence
                        }
                    }
                    6 => {
                        // Explicit Submit releases every held page read
                        // on this lane, in order, with the status
                        // behind them (drain runs the whole FIFO).
                        let markers: Vec<(u64, usize)> = f.storage_batch.queues.get(&p).map_or_else(Vec::new, |lane| {
                            lane.commands.iter().filter_map(|command| match command {
                                Command::Marker(array, entry) => Some((*array, *entry)),
                                _ => None,
                            }).collect()
                        });
                        drain(&mut f, m, p, false, &service)?;
                        f.storage_batch.clear_held_pages(p);
                        for (status, index) in markers {
                            f.storage_batch.clear_status_poll(status, index);
                        }
                        return Ok(0)
                    }
                    7 => {
                        let before = f.storage_batch.queues.get(&p).map_or_else(BTreeMap::new, copy_key_counts);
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
                        // Cancelled copies are no longer held reads.
                        let after = f.storage_batch.queues.get(&p).map_or_else(BTreeMap::new, copy_key_counts);
                        for (key, count) in &before {
                            let removed = count.saturating_sub(after.get(key).copied().unwrap_or(0));
                            for _ in 0..removed {
                                f.storage_batch.forget_held_page_key(p, key);
                            }
                        }
                        return Ok(0)
                    }
                    12 => {
                        let Ok(event) = retain_event(&service, a.rdx) else {return Ok(CIV_INVALIDARG)};
                        if std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
                            eprintln!("[event-trace] DS QueueSetEvent queue={p:#x} handle={:#x} event_ptr={:p}", a.rdx, event);
                        }
                        Command::SetEvent(event)
                    }
                    _ => return Ok(NOT_IMPL),
                };
                {
                    let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
                    if let Command::Copy(request) = &command {
                        lane.bytes += request.cost();
                    }
                    lane.commands.push_back(command);
                }
                if let Some(key) = queued_page_key {
                    f.storage_batch.note_held_page_key(p, key, Instant::now());
                }
                if let Some((status, index)) = queued_poll_to_clear {
                    f.storage_batch.clear_status_poll(status, index);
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
    assert_eq!(ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 0), Ok(0));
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
    shared.lock().unwrap().storage_batch.queues.get_mut(&3).unwrap().capacity = 2;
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
    assert_eq!((chained.zlib, chained.bcpack, chained.intermediate), (true, 4, 123));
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
    let transfer = Transfer {
        source: Source::Memory(heap + 0x200),
        destination: heap + 0x300,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 7,
    };
    let key = transfer.held_key();
    let mut f = shared.lock().unwrap();
    let lane = f.storage_batch.queues.get_mut(&3).unwrap();
    lane.commands = VecDeque::from([Command::Copy(transfer), Command::Marker(2, 0)]);
    lane.bytes = PENDING_REQUEST_BYTES;
    f.storage_batch.note_held_page_key(3, key, Instant::now());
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
    shared.lock().unwrap().storage_batch.status_polls.get_mut(&(2, 0)).unwrap().since =
        Instant::now() - Duration::from_secs(3);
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
    shared.lock().unwrap().storage_batch.held_pages.get_mut(&3).unwrap().since =
        Instant::now() - Duration::from_secs(3);
    assert_eq!(ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 0), Ok(0));
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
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
