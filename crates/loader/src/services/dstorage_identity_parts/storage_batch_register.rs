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
fn request(
    f: &mut Factory,
    memory: &GuestMemory,
    service: &ServicesState,
    queue: u64,
    b: &[u8; 72],
) -> Result<Transfer, u64> {
    let lane = &f.storage_batch.queues[&queue];
    let options = q(b, 0);
    let destination = q(b, 8);
    let output = w(b, 24) as usize;
    let source_ptr = q(b, 32);
    let offset = q(b, 40);
    let input = w(b, 48) as usize;
    let mem = options & (1 << 22) != 0;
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
    // PAGE_DESTINATION (bit 21) and any option bit outside the zlib /
    // BCPack / memory-source set are unsupported here: they fall into
    // this gate and the caller queues them as Command::Failed,
    // completed in order through the next status marker at drain.
    // BCPack formats with no decoder (2 and 8-15) take the same path.
    if options & !((1u64 << 22) | 1 | (0xfu64 << 1)) != 0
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
    Ok(Transfer {
        source,
        destination,
        input,
        output,
        zlib,
        bcpack,
        intermediate,
        tag: q(b, 56),
    })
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
                2 => drop_status(&mut f, m, a.rcx),
                3 | 4 => {
                    // The index is a u32 parameter (as in EnqueueStatus
                    // above and in the reference model's status_result):
                    // the upper bits of rdx are not part of it.
                    let index = a.rdx as u32 as usize;
                    let Some(mut hr) = st.values.get(index).copied() else {
                        // Out-of-range index: the reference model reads
                        // E_INVALIDARG there, which IsComplete reports as
                        // done (!= E_PENDING). Match that completion shape
                        // instead of faulting the polling guest.
                        return Ok(if slot == 3 { 1 } else { CIV_INVALIDARG });
                    };
                    if hr == PENDING {
                        // Poll-triggered late release: a held batch whose
                        // status the title is actively polling drains
                        // through this marker, in queue order, before the
                        // poll reads the entry (mirrors the reference
                        // model's poll-point release).
                        drop(st);
                        let _ = drain_held_through_status(&mut f, m, a.rcx, index, &service);
                        let st = f.storage_batch.statuses.get(&a.rcx).ok_or(LIMIT)?;
                        hr = *st.values.get(index).ok_or(LIMIT)?;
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
                    let lane = f.storage_batch.queues.get(&a.rcx).ok_or(LIMIT)?;
                    if lane.closed {
                        return Err(LIMIT);
                    }
                    return query(&f, lane, m, a.rdx, slot == 13);
                }
                let fence_handlers=f.d3d_fence.clone();
                let lane=f.storage_batch.queues.get_mut(&a.rcx).ok_or(LIMIT)?;
                let p=a.rcx;
                match slot {
                    0=>{let id=lane.identity;return query_identity(&mut f,a,m,id,false)},
                    1=>{lane.refs=lane.refs.checked_add(1).ok_or(LIMIT)?;return Ok(lane.refs as u64)},
                    2=>{lane.refs=lane.refs.checked_sub(1).ok_or(LIMIT)?;let n=lane.refs;if n==0{drain(&mut f,m,p,true,&service)?;f.storage_batch.queues.remove(&p);if !m.release_heap_allocation(PROCESS_HEAP,p){return Err(LIMIT)}}return Ok(n as u64)},
                    8=>{lane.closed=true;drain(&mut f,m,p,true,&service)?;return Ok(0)},
                    _=>{}
                }
                if matches!(slot, 9 | 10) {return Ok(NOT_IMPL)}
                if lane.closed{return Err(LIMIT)}
                // Requests must not execute before the guest's Submit: the
                // guest maps destinations and fills source/page lists in its
                // own submit path, after enqueueing. The only automatic
                // drain is the last-resort full-queue self-submit (as in
                // longroad's dstorage `queue`): one slot always stays free
                // (usable capacity is capacity-1, matching Query's empty
                // count), so when the next command would overflow, drain
                // the pending queue first, then accept it. No half-capacity
                // or post-enqueue auto-submit.
                if matches!(slot, 3..=5 | 12)
                    && lane.commands.len() + 1 >= lane.capacity.max(2)
                {
                    drain(&mut f, m, p, false, &service)?;
                }
                let command = match slot {
                    3 => {
                        let mut b = [0; 72];
                        let transfer = read(m, a.rdx, &mut b)
                            .map_err(|_| CIV_INVALIDARG)
                            .and_then(|()| request(&mut f, m, &service, p, &b));
                        match transfer {
                            Ok(transfer) => Command::Copy(transfer),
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
                    6 => {drain(&mut f, m, p, false, &service)?; return Ok(0)}
                    7 => {
                        let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
                        lane.commands.retain(|cmd| match cmd {
                            Command::Copy(r) if super::ds_tag_matches(r.tag, a.rdx, a.r8) => {
                                lane.bytes -= r.cost();
                                false
                            }
                            Command::Failed {tag, ..} => !super::ds_tag_matches(*tag, a.rdx, a.r8),
                            _ => true,
                        });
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
                let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
                if let Command::Copy(request) = &command {
                    lane.bytes += request.cost();
                }
                lane.commands.push_back(command);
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

/// The poll-triggered late release is already wired in the status
/// handlers above (single call site): polling a queued marker with
/// garbage in the upper half of rdx still reads the u32 index, drains
/// through that marker, and reports completion.
#[cfg(test)]
#[test]
fn ds_status_poll_truncates_index_and_releases_through_marker() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0xffff_ffff_0000_0000),
        Ok(1)
    );
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.statuses[&2].refs, 2);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// An entry nobody queued stays pending on poll: the poll-trigger
/// completes nothing past commands still held ahead of it.
#[cfg(test)]
#[test]
fn ds_status_poll_without_a_queued_marker_stays_pending() {
    let (reg, _shared, _service, mut m) = ds_poll_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 1),
        Ok(PENDING)
    );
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

/// PAGE_DESTINATION requests classify as NOT_IMPL at enqueue; the
/// caller queues them as failed commands that complete (as failures)
/// through the next status marker at drain. BCPack requests (bits 1-4)
/// enqueue normally and decode at execute; only the formats with no
/// decoder (2 and 8-15) stay NOT_IMPL.
#[cfg(test)]
#[test]
fn ds_page_requests_are_not_impl_and_bcpack_requests_enqueue() {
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
    assert_eq!(
        request(&mut f, &memory, &service, 9, &req((1 << 21) | (1 << 22))).err(),
        Some(NOT_IMPL)
    );
    // BC7 BCPack from memory source enqueues with its format recorded.
    let bc7 = request(&mut f, &memory, &service, 9, &req((7 << 1) | (1 << 22)))
        .expect("bcpack request enqueues");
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
    let chained = request(&mut f, &memory, &service, 9, &chained).expect("chained request");
    assert_eq!((chained.zlib, chained.bcpack, chained.intermediate), (true, 4, 123));
    assert!(request(&mut f, &memory, &service, 9, &req(1 << 22)).is_ok());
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
