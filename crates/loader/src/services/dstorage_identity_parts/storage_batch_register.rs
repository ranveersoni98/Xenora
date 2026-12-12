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
    // PAGE_DESTINATION (bit 21), BCPack (bits 1-4) and any nonzero
    // intermediate_size (offset 52) are unsupported here: they fall into
    // this gate and the caller queues them as Command::Failed, completed
    // in order through the next status marker at drain.
    if options & !((1u64 << 22) | 1) != 0 || w(b, 52) != 0 {
        return Err(NOT_IMPL);
    }
    if mem != lane.memory_source
        || q(b, 16) != 0
        || !(1..=MAX_COPY).contains(&input)
        || !(1..=MAX_COPY).contains(&output)
        || (!zlib && input != output)
        || (mem && offset != 0)
        || offset.checked_add(input as u64).is_none()
        || lane.bytes > MAX_BYTES - PENDING_REQUEST_BYTES
        || !range_free(f, destination, output as u64)
        || memory
            .validate_access(destination, output, "write")
            .is_err()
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
            "[DS-REQUEST] memory={mem} zlib={zlib} offset={offset:#x} input={input} output={output}"
        );
    }
    Ok(Transfer {
        source,
        destination,
        input,
        output,
        zlib,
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
                    let index = a.rdx as usize;
                    let mut hr = *st.values.get(index).ok_or(LIMIT)?;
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
