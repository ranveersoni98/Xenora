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

fn auto(
    f: &mut Factory,
    m: &mut GuestMemory,
    p: u64,
    service: &ServicesState,
) -> Result<(), ExitReason> {
    let lane = f.storage_batch.queues.get(&p).ok_or(LIMIT)?;
    if lane
        .auto_threshold()
        .is_some_and(|threshold| lane.commands.len() >= threshold)
    {
        drain(f, m, p, false, service)?;
    }
    Ok(())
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
                    let hr = *st.values.get(a.rdx as usize).ok_or(LIMIT)?;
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
                if lane.closed{return Err(LIMIT)}
                match slot {
                    3=>{
                        // Only virtual-address destinations and reference-observed
                        // file/memory source bits; unknown transformations fail closed.
                        let mut b = [0u8; 72];
                        read(m, a.rdx, &mut b)?;
                        let options = q(&b, 0);
                        let destination = q(&b, 8);
                        let output = w(&b, 24) as usize;
                        let source_ptr = q(&b, 32);
                        let offset = q(&b, 40);
                        let input = w(&b, 48) as usize;
                        let tag = q(&b, 56);
                        let mem = options & (1 << 22) != 0;
                        let zlib = options & 1 != 0;
                        let cost = PENDING_REQUEST_BYTES;
                        if options & !((1u64 << 22) | 1) != 0
                            || mem != lane.memory_source || q(&b, 16) != 0
                            || w(&b, 52) != 0 || input == 0 || output == 0
                            || input > MAX_COPY || output > MAX_COPY
                            || (!zlib && input != output)
                            || (mem && offset != 0)
                            || lane.commands.len() >= lane.capacity
                            || lane.bytes.checked_add(cost).is_none_or(|n| n > MAX_BYTES)
                        {
                            eprintln!("[DS-REQUEST-REJECT] options={options:#x} memory={mem} queue_memory={} input={input} output={output} offset={offset:#x} page_offset={:#x} intermediate={} depth={} budget={}", lane.memory_source, q(&b,16), w(&b,52), lane.commands.len(), lane.bytes);
                            return Err(LIMIT);
                        }
                        let source = if mem {
                            m.validate_access(source_ptr, input, "read").map_err(ExitReason::MemoryFault)?;
                            Source::Memory(source_ptr)
                        } else {
                            let Some(file) = f.files.get_mut(&source_ptr) else {
                                eprintln!("[DS-REQUEST-REJECT] not an open file object");
                                return Err(LIMIT);
                            };
                            let Some(handle) = file.handle else { return Err(LIMIT); };
                            let pinned = if let Some(source) = &file.pinned {
                                Arc::clone(source)
                            } else {
                                let source = match super::super::files::phoenix_pin_read_source(&service, handle) {
                                    Ok(source) => Arc::new(source),
                                    Err(error) => { eprintln!("[DS-REQUEST-REJECT] pin: {error}"); return Err(LIMIT); }
                                };
                                file.pinned = Some(Arc::clone(&source));
                                source
                            };
                            if offset.checked_add(input as u64).is_none() { return Err(LIMIT); }
                            Source::File(pinned, offset)
                        };
                        m.validate_access(destination, output, "write").map_err(ExitReason::MemoryFault)?;
                        if !range_free(&f, destination, output as u64) { return Err(LIMIT); }
                        let request = Transfer { source, destination, input, output, zlib, tag };
                        let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
                        lane.bytes += request.cost();
                        lane.commands.push_back(Command::Copy(request));
                        if std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some() {
                            eprintln!("[DS-REQUEST] memory={mem} zlib={zlib} offset={offset:#x} input={input} output={output}");
                        }
                        auto(&mut f, m, p, &service)?;
                        Ok(0)
                    }
                    4=>{
                        if lane.commands.len()>=lane.capacity{return Err(LIMIT)}
                        let i=a.r8 as usize;let st=f.storage_batch.statuses.get_mut(&a.rdx).ok_or(LIMIT)?;
                        let entry=st.values.get_mut(i).ok_or(LIMIT)?;if *entry==PENDING{return Err(LIMIT)}
                        st.refs=st.refs.checked_add(1).ok_or(LIMIT)?;*entry=PENDING;
                        f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?.commands.push_back(Command::Marker(a.rdx,i));auto(&mut f,m,p,&service)?;Ok(0)
                    }
                    5=>{
                        // SignalFence(fence, value): queue slot 5 (rcx=queue,
                        // rdx=fence object, r8=value). The fence is retained
                        // now and signaled in order at drain; u64::MAX is the
                        // graphics layer's reserved value and is refused here
                        // before any reference is taken.
                        if lane.commands.len()>=lane.capacity{return Err(LIMIT)}
                        let fence=a.rdx;let value=a.r8;
                        if fence==0||value==u64::MAX{eprintln!("[DS-FENCE-REJECT] queue={p:#x} fence={fence:#x} value={value}");return Err(LIMIT)}
                        let Some(handlers)=fence_handlers.clone() else{eprintln!("[DS-FENCE-REJECT] queue={p:#x} fence={fence:#x} value={value} no d3d12 fence handlers");return Err(LIMIT)};
                        if !handlers.retain(fence,m){eprintln!("[DS-FENCE-REJECT] queue={p:#x} untracked fence={fence:#x} value={value}");return Err(LIMIT)}
                        lane.commands.push_back(Command::SignalFence(fence,value));
                        auto(&mut f,m,p,&service)?;Ok(0)
                    },
                    6=>{drain(&mut f,m,p,false,&service)?;Ok(0)},
                    7=>{let mut removed=0;lane.commands.retain(|cmd|match cmd{Command::Copy(r) if super::ds_tag_matches(r.tag,a.rdx,a.r8)=>{removed+=r.cost();false},_=>true});lane.bytes-=removed;Ok(0)},
                    12 => {
                        if lane.commands.len() >= lane.capacity {
                            return Err(LIMIT);
                        }
                        let event = retain_event(&service, a.rdx)?;
                        if std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
                            eprintln!("[event-trace] DS QueueSetEvent queue={p:#x} handle={:#x} event_ptr={:p}", a.rdx, event);
                        }
                        lane.commands.push_back(Command::SetEvent(event));
                        auto(&mut f, m, p, &service)?;
                        Ok(0)
                    }
                    _=>{eprintln!("[DS-BATCH] unsupported queue slot={slot}");Err(LIMIT)}
                }
            });
    }
    let expose = |name: &str| {
        reg.dynamic_trampolines()
            .expose(reg.service_index(PRIVATE, name).expect("storage method"))
    };
    (sn.map(expose), qn.map(expose))
}
