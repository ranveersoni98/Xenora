#[cfg(test)]
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let _ = register_objects(registry, state);
}

pub(super) fn register_objects(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) -> Arc<Mutex<Objects>> {
    let objects = Arc::new(Mutex::new(Objects::default()));
    // Frame-clock state shared by the four frame handlers registered
    // below. Mirrors the tick arithmetic of larp's `frame.rs` clock
    // (interval set by the title, ticks counted from the clock start,
    // one consumed tick per event kind), adapted to Xenora's
    // cooperative guest executor: waits evaluate the tick and return
    // without parking the host thread (a host sleep here would stall
    // every guest thread this executor multiplexes).
    static FRAME_INTERVAL_NS: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(16_667_000);
    static FRAME_CLOCK_START_NS: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    static FRAME_CLOCK_STARTED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    static FRAME_FIRST_TICK: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    static FRAME_TOKENS: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    static FRAME_LAST_TICK: [std::sync::atomic::AtomicU64; 3] = [
        std::sync::atomic::AtomicU64::new(0),
        std::sync::atomic::AtomicU64::new(0),
        std::sync::atomic::AtomicU64::new(0),
    ];
    for name in [
        "QueryInterface",
        "AddRef",
        "Release",
        "ObjectSetName",
        "ChildGetDevice",
        "GetNodeCount",
        "GetAdapterLuid",
        "DeviceCheckFeatureSupport",
        "DeviceGetResourceAllocationInfo",
        "DeviceGetCustomHeapProperties",
        "DeviceGetDeviceRemovedReason",
        "DeviceGetCopyableFootprints",
        "QueueGetDesc",
        "QueueGetTimestampFrequency",
        "QueueGetClockCalibration",
        "SetFrameIntervalX",
        "ScheduleFrameEventX",
        "WaitFrameEventX",
        "FrameStatisticsX",
        "Unsupported",
        "AllocatorReset",
        "AllocatorRegisterCallbackX",
        "ListClose",
        "ListReset",
        "ListResetX",
        "QueueExecute",
        "QueueExecuteX",
        "QueueSignal",
        "QueueWait",
        "FenceCompleted",
        "FenceSetEvent",
        "FenceSignal",
        "FenceCompletedCell",
        "ListResourceBarrier",
    ] {
        let state = Arc::clone(state);
        let objects = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            name,
            ServiceStatus::Partial,
            move |args, _, memory| match name {
                "QueryInterface" => query(&objects, args, memory),
                "AddRef" => Ok(add_ref(&objects, args.rcx)),
                "Release" => release(&objects, &state, memory, args.rcx),
                "ObjectSetName" => object_set_name(&objects, args, memory),
                "ChildGetDevice" => child_get_device(&objects, args, memory),
                "GetNodeCount" => {
                    let o = objects.lock().unwrap();
                    if o.0.get(&args.rcx).is_some_and(|x| x.kind == Kind::Device) {
                        Ok(1)
                    } else {
                        Err(FAULT)
                    }
                }
                "GetAdapterLuid" => {
                    let o = objects.lock().unwrap();
                    if !o.0.get(&args.rcx).is_some_and(|x| x.kind == Kind::Device) {
                        return Err(FAULT);
                    }
                    drop(o);
                    if args.rdx == 0 {
                        return Err(FAULT);
                    }
                    memory
                        .check_write(args.rdx, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.rdx, super::dxgi::ADAPTER_LUID)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(args.rdx)
                }
                "DeviceCheckFeatureSupport" => device_check_feature_support(&objects, args, memory),
                "DeviceGetResourceAllocationInfo" => {
                    device_get_resource_allocation_info(&objects, args, memory)
                }
                "DeviceGetCustomHeapProperties" => {
                    device_get_custom_heap_properties(&objects, args, memory)
                }
                "DeviceGetDeviceRemovedReason" => {
                    if objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        Ok(0)
                    } else {
                        Err(FAULT)
                    }
                }
                "DeviceGetCopyableFootprints" => {
                    device_get_copyable_footprints(&objects, args, memory)
                }
                // V28: console allocator extension, slot 9. Record the
                // registration, not a guessed invocation ABI. Our recorded
                // command model does not allocate console command pages.
                "AllocatorRegisterCallbackX" => {
                    let mut o=objects.lock().map_err(|_|FAULT)?;
                    let Some(obj)=o.0.get_mut(&args.rcx).filter(|o|o.kind==Kind::Allocator) else{return Ok(INVALID);};
                    if args.rdx!=0 && memory.fetch_instruction_byte(args.rdx).is_err(){return Ok(INVALID);}
                    obj.phoenix_v28_callback=if args.rdx==0{None}else{Some((args.rdx,args.r8))};
                    if std::env::var_os("XENORA_PHOENIX_V27_OBJECTS").is_some(){
                        eprintln!("[PHOENIX-V28-ALLOCATOR] object={:#x} registration={:x?} invocation=unsupported",args.rcx,obj.phoenix_v28_callback);
                    }
                    Ok(0)
                }
                "ListResetX" => phoenix_v29_reset_x(&state,&objects,args,memory),
                "QueueGetDesc" => queue_get_desc(&state, &objects, args, memory),
                "QueueGetTimestampFrequency" => {
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Queue)
                    {
                        return Err(FAULT);
                    }
                    if args.rdx == 0 {
                        return Ok(INVALID);
                    }
                    memory
                        .check_write(args.rdx, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.rdx, 100_000_000)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(0)
                }
                "QueueGetClockCalibration" => {
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Queue)
                    {
                        return Err(FAULT);
                    }
                    if args.rdx == 0 || args.r8 == 0 {
                        return Ok(INVALID);
                    }
                    let ticks = crate::graphics::monotonic_nanos() / 10;
                    memory
                        .check_write(args.rdx, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .check_write(args.r8, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.rdx, ticks)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.r8, ticks)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(0)
                }
                "SetFrameIntervalX" => {
                    // Device slot 78: set_interval(this, output, length_us,
                    // period, flags). A new interval restarts the clock
                    // from now, after the last tick handed out, so ticks
                    // stay absolute across interval changes.
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    let interval_ns = if args.r8 == 0 {
                        16_667_000
                    } else {
                        (args.r8 as u32 as u64) * 1000
                    };
                    FRAME_INTERVAL_NS
                        .store(interval_ns.max(1), std::sync::atomic::Ordering::Relaxed);
                    FRAME_CLOCK_START_NS.store(
                        crate::graphics::monotonic_nanos(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    let first = FRAME_LAST_TICK
                        .iter()
                        .map(|t| t.load(std::sync::atomic::Ordering::Relaxed))
                        .max()
                        .unwrap_or(0);
                    FRAME_FIRST_TICK.store(first, std::sync::atomic::Ordering::Relaxed);
                    FRAME_CLOCK_STARTED.store(true, std::sync::atomic::Ordering::Relaxed);
                    Ok(0)
                }
                "ScheduleFrameEventX" => {
                    // Device slot 79: schedule(this, kind, offset, list,
                    // flags). Events fire at every tick; the offset is a
                    // shortcut we ignore, as larp's clock does.
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    Ok(0)
                }
                "WaitFrameEventX" => {
                    // Device slot 80: wait(this, kind, timeout_ms, list,
                    // flags, token*). Tokens count frames begun, not
                    // waits: only an origin wait (kind 0) hands out the
                    // new frame's token; other events (vblank, flip)
                    // keep the token the title passes. Previously every
                    // wait minted a token, inflating the frame number
                    // the title later presents to FrameStatisticsX.
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    let token_out = args.get(5, memory).map_err(ExitReason::MemoryFault)?;
                    if !FRAME_CLOCK_STARTED.load(std::sync::atomic::Ordering::Relaxed) {
                        FRAME_CLOCK_START_NS.store(
                            crate::graphics::monotonic_nanos(),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        FRAME_CLOCK_STARTED.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    // Consume this kind's next tick (an event happens
                    // once per tick, so a wait never ends on a tick an
                    // earlier wait for the kind already ended on). The
                    // timeout is not slept out here: this executor parks
                    // guest threads through its pending-wait machinery,
                    // and a host sleep would stall all of them.
                    let kind = args.rdx as u32;
                    let interval_ns = FRAME_INTERVAL_NS
                        .load(std::sync::atomic::Ordering::Relaxed)
                        .max(1);
                    let elapsed = crate::graphics::monotonic_nanos().saturating_sub(
                        FRAME_CLOCK_START_NS.load(std::sync::atomic::Ordering::Relaxed),
                    );
                    let first = FRAME_FIRST_TICK.load(std::sync::atomic::Ordering::Relaxed);
                    let last = &FRAME_LAST_TICK[(kind as usize).min(2)];
                    let tick = (first + elapsed / interval_ns + 1)
                        .max(last.load(std::sync::atomic::Ordering::Relaxed) + 1);
                    last.fetch_max(tick, std::sync::atomic::Ordering::Relaxed);
                    if kind == 0 && token_out != 0 {
                        let token =
                            FRAME_TOKENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        memory
                            .write_u64(token_out, token)
                            .map_err(ExitReason::MemoryFault)?;
                    }
                    Ok(0)
                }
                "FrameStatisticsX" => {
                    // Device slot 81: statistics(this, token, kinds,
                    // count*, out*). The guest asks for RENDER, PRESENT
                    // and DISPLAY records (kinds 0x11100) on real frame
                    // tokens. No statistics are kept here, and present
                    // counters are not a substitute for GPU-completion
                    // and display-flip timestamps, so no records are
                    // fabricated: count = 0, `out` untouched, and the
                    // GDK availability status for unavailable records,
                    // S_FALSE (1), instead of S_OK with an empty list
                    // (larp PR #747).
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    if args.r9 != 0 {
                        memory
                            .write_u32(args.r9, 0)
                            .map_err(ExitReason::MemoryFault)?;
                    }
                    Ok(1)
                }
                "Unsupported" => {
                    if std::env::var_os("XENORA_CLXXVIII_TRACE")
                        .is_some_and(|v| v == "1")
                    {
                        let caller = memory.read_u64(args.rsp).ok();

                        let words = |base: u64, count: usize| {
                            (0..count)
                                .map(|i| {
                                    base.checked_add((i * 4) as u64)
                                        .and_then(|p| memory.read_u32(p).ok())
                                })
                                .collect::<Vec<_>>()
                        };

                        let iid = read_iid(memory, args.r9).ok();

                        if std::env::var_os("XENORA_CXCVI_PIPELINE_TRACE")
                            .is_some()
                        {
                            let size = memory.read_u64(args.rdx).ok();
                            let stream = args.rdx.checked_add(8)
                                .and_then(|p| memory.read_u64(p).ok());

                            eprintln!(
                                "[CXCVI] candidate size={size:#x?} stream={stream:#x?} iid={:02x?} out={:#x} writable={}",
                                read_iid(memory, args.r8).ok(),
                                args.r9,
                                memory.check_write(args.r9, 8).is_ok(),
                            );

                            if let (Some(n), Some(ptr)) = (size, stream) {
                                if n > 0 && n <= 4096 && ptr != 0 {
                                    eprintln!(
                                        "[CXCVI] stream readable={}",
                                        memory.can_read(ptr, n as usize),
                                    );


                                    // CXCVII: inspect bounded shader headers.
                                    if n == 688
                                        && memory.read_u32(ptr).ok() == Some(0)
                                        && memory.read_u32(ptr + 16).ok() == Some(1)
                                        && memory.read_u32(ptr + 40).ok() == Some(2)
                                    {
                                        for (stage, po, so) in [
                                            ("VS", 0x18u64, 0x20u64),
                                            ("PS", 0x30u64, 0x38u64),
                                        ] {
                                            let address = memory.read_u64(ptr + po).ok();
                                            let length = memory.read_u64(ptr + so).ok();

                                            if let (Some(address), Some(length)) =
                                                (address, length)
                                            {
                                                if (16..=1048576).contains(&length)
                                                    && memory.can_read(address, length as usize)
                                                {

                                                    let mut blob =
                                                        vec![0u8; length as usize];

                                                    if memory.read_bytes(address, &mut blob).is_ok() {
                                                        match cxcviii_dxcontainer_parts(&blob) {
                                                            Some(parts) => {
                                                                eprintln!(
                                                                    "[CXCVIII] stage={stage} container_valid=true parts={}",
                                                                    parts.len(),
                                                                );

                                                                for (tag, offset, size) in parts {

    if tag == *b"DXIL" {

    let payload = &blob[offset..offset + size];

    let words: Vec<u32> = payload
        .chunks_exact(4)
        .take(8)
        .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
        .collect();

    eprintln!(
        "[CC-header] stage={stage} size={size} words={words:08x?}"
    );

    for (name, magic) in [
        ("LLVM-bitcode", b"BC\xc0\xde"),
        ("DXIL", b"DXIL"),
        ("DXBC", b"DXBC"),
    ] {
        let offsets: Vec<usize> = payload
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == magic).then_some(i))
            .collect();

        eprintln!(
            "[CC-magic] stage={stage} type={name} offsets={offsets:x?}"
        );
    }

    if words.len() >= 6 {
        eprintln!(
            "[CC-validation] stage={stage} program_version={:#x} declared_bytes={} magic={:#x} dxil_version={:#x} relative_offset={} bitcode_size={}",
            words[0],
            u64::from(words[1]) * 4,
            words[2],
            words[3],
            words[4],
            words[5],
        );
    }

        let program =
            cxcix_parse_dxil_program(
                &blob[offset..offset + size]
            );

        match program {
            Some(program) => {
                let expected_kind = if stage == "VS" { 1 } else { 0 };

                eprintln!(
                    "[CXCIX-DXIL] stage={stage} model={}.{} kind={} version={:#x} bitcode_bytes={} stage_match={}",
                    program.shader_model >> 4,
                    program.shader_model & 15,
                    program.shader_kind,
                    program.dxil_version,
                    program.bitcode_size,
                    program.shader_kind == expected_kind,
                );
            }
            None => {
                eprintln!(
                    "[CXCIX-DXIL] stage={stage} standard_program=false size={size}"
                );
            }
        }
    }

                                                                    eprintln!(
                                                                        "[CXCVIII-part] stage={stage} tag={} offset={offset:#x} size={size}",
                                                                        String::from_utf8_lossy(&tag),
                                                                    );
                                                                }
                                                            }
                                                            None => {
                                                                eprintln!(
                                                                    "[CXCVIII] stage={stage} container_valid=false"
                                                                );
                                                            }
                                                        }
                                                    }

                                                    let mut header = [0u8; 16];

                                                    if memory.read_bytes(address, &mut header).is_ok() {
                                                        eprintln!(
                                                            "[CXCVII-shader] stage={stage} address={address:#x} bytes={length} format={} header={header:02x?}",
                                                            shader_container_kind(&header),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    for offset in (0..n).step_by(8) {
                                        if offset + 8 <= n {
                                            let word = ptr.checked_add(offset)
                                                .and_then(|p| memory.read_u64(p).ok());

                                            eprintln!(
                                                "[CXCVI-stream] offset={offset:#06x} word={word:#018x?}"
                                            );
                                        }
                                    }
                                }
                            }
                        }



                        eprintln!(
                            "[CLXXVIII] Unsupported this={:#x} caller={caller:#x?} rdx={:#x} r8={:#x} r9={:#x} iid={iid:02x?} arg5={:#x?}",
                            args.rcx,
                            args.rdx,
                            args.r8,
                            args.r9,
                            args.get(4, memory).ok(),
                        );

                        eprintln!(
                            "[CLXXVIII] desc_words={:08x?}",
                            words(args.rdx, 6),
                        );

                        if let Some(ret) = caller {
                            if let Some(start) = ret.checked_sub(12) {
                                let mut raw = [0u8; 12];

                                if memory.read_bytes(start, &mut raw).is_ok() {
                                    eprintln!(
                                        "[CLXXVIII] call_bytes address={start:#x} bytes={raw:02x?}"
                                    );
                                }
                            }
                        }
                    }

                    Err(FAULT)
                },
                "QueueExecuteX" => {
                    let flags = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32;
                    eprintln!("[PHOENIX-V36.1-EXECUTEX] queue={:#x} count={} lists={:#x} token={:#x} flags={:#x}",
                        args.rcx, args.rdx as u32, args.r8, args.r9, flags);
                    let enabled = std::env::var_os("XENORA_PHOENIX_V36_3_EXECUTE_FLAGS").is_some_and(|v|v=="1");
                    let result = phoenix_v36_3_execute_x(&state, &objects, args, memory, flags, enabled);
                    eprintln!("[PHOENIX-V36.1-EXECUTEX] result={result:?}");
                    result
                }
                _ => command_method(name, &state, &objects, args, memory),
            },
        );
    }
    let trampoline = |r: &ImportRegistry, name: &str| {
        r.dynamic_trampolines()
            .expose(r.service_index(PRIVATE, name).unwrap())
    };
    let base = [
        trampoline(registry, "QueryInterface"),
        trampoline(registry, "AddRef"),
        trampoline(registry, "Release"),
    ];
    let set_name = trampoline(registry, "ObjectSetName");
    let get_device = trampoline(registry, "ChildGetDevice");
    let unsupported = trampoline(registry, "Unsupported");
    register_rtv_services(
        registry,
        state,
        &objects,
        &base,
        set_name,
        get_device,
        unsupported,
    );
    register_dxil_services(
        registry,
        state,
        &objects,
        &base,
        set_name,
        get_device,
        unsupported,
    );
    register_resource_services(
        registry,
        state,
        &objects,
        &base,
        set_name,
        get_device,
        unsupported,
    );
    // CLXXI: ID3D12QueryHeap derives from ID3D12Pageable (8 base slots).
    let mut clxxi_vt = vec![unsupported; 8];
    clxxi_vt[..3].copy_from_slice(&base);
    clxxi_vt[6] = set_name;
    clxxi_vt[7] = get_device;
    let clxxi_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateQueryHeap",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os("XENORA_CLXXI_QUERY_HEAP").is_some_and(|v| v == "1") {
                return Err(FAULT);
            }
            clxxi_create_query_heap(&clxxi_objects, &clxxi_vt, a, m)
        },
    );

    // CLXXIX: ID3D12CommandSignature derives from Pageable.
    let mut clxxix_vt = vec![unsupported; 8];

    clxxix_vt[..3].copy_from_slice(&base);
    clxxix_vt[6] = set_name;
    clxxix_vt[7] = get_device;

    let clxxix_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateCommandSignature",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os("XENORA_CLXXIX_COMMAND_SIGNATURE").is_some_and(|v| v == "1") {
                return Err(FAULT);
            }

            clxxix_create_command_signature(&clxxix_objects, &clxxix_vt, a, m)
        },
    );

    let mut device = vec![unsupported; 82];
    device[..3].copy_from_slice(&base);
    device[6] = set_name;
    device[7] = trampoline(registry, "GetNodeCount");
    device[13] = trampoline(registry, "DeviceCheckFeatureSupport");
    device[25] = trampoline(registry, "DeviceGetResourceAllocationInfo");
    device[26] = trampoline(registry, "DeviceGetCustomHeapProperties");
    device[37] = trampoline(registry, "DeviceGetDeviceRemovedReason");
    device[38] = trampoline(registry, "DeviceGetCopyableFootprints");
    device[43] = trampoline(registry, "GetAdapterLuid");
    device[78] = trampoline(registry, "SetFrameIntervalX");
    device[79] = trampoline(registry, "ScheduleFrameEventX");
    device[80] = trampoline(registry, "WaitFrameEventX");
    device[81] = trampoline(registry, "FrameStatisticsX");
    let mut queue = vec![unsupported; 20];
    queue[..3].copy_from_slice(&base);
    queue[6] = set_name;
    queue[7] = get_device;
    queue[8] = trampoline(registry, "QueueGetDesc");
    queue[10] = trampoline(registry, "QueueExecute");
    queue[14] = trampoline(registry, "QueueSignal");
    queue[15] = trampoline(registry, "QueueWait");
    queue[18] = trampoline(registry, "QueueGetTimestampFrequency");
    queue[19] = trampoline(registry, "QueueGetClockCalibration");
    // Newer console layout: Signal/Wait also at 16/17; desktop 14/15 kept.
    phoenix_queue_dual_layout_slots(&mut queue);
    if std::env::var_os("XENORA_PHOENIX_V36_1_QUEUE_X").is_some_and(|v| v == "1") {
        phoenix_v36_1_queue_table(
            &mut queue,
            unsupported,
            trampoline(registry, "QueueExecuteX"),
        );
        eprintln!("[PHOENIX-V36.1-LAYOUT] extended queue slots=44 execute_x=35");
        if std::env::var_os("XENORA_PHOENIX_V36_4_QUEUE_SYNC").is_some_and(|v| v == "1") {
            phoenix_v36_4_queue_sync(&mut queue, unsupported);
            eprintln!("[PHOENIX-V36.4-LAYOUT] newer queue signal=16 wait=17; timestamp=18/19");
        }
    }
    if queue.len() == 44
        && std::env::var_os("XENORA_PHOENIX_V36_4_PRESENT_X").is_some_and(|v| v == "1")
    {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE,"PhoenixV364PresentX",ServiceStatus::Partial,move |a,_,m|{
            eprintln!("[PHOENIX-V36.4-PRESENT-X] queue={:#x} planes={} desc={:#x} options={:#x}",a.rcx,a.rdx as u32,a.r8,a.r9);
            phoenix_v36_9_log_planes(m,a.rdx,a.r8);
            let enabled=std::env::var_os("XENORA_PHOENIX_V36_5_PRESENT_OPTIONS").is_some_and(|v|v=="1");
            let (token,ptr)=phoenix_v36_5_present_prefix(m,a.rdx,a.r8,a.r9,enabled)?;
            let (qh,rh)={
                let o=obs.lock().map_err(|_|FAULT)?;
                let queue=o.0.get(&a.rcx).filter(|v|v.kind==Kind::Queue).ok_or_else(||{
                    eprintln!("[PHOENIX-V36.5-PRESENT-REJECT] invalid queue {:#x}",a.rcx);FAULT})?;
                let candidate=o.0.get(&ptr);
                if let Some(v)=candidate {
                    eprintln!("[PHOENIX-V36.5-PRESENT-RESOURCE] object={ptr:#x} handle={:?} parent={:?} backing={:?} info={:?}",v.handle,v.parent,v.clxvi_backing,v.resource.as_ref().map(|i|(i.width,i.height,i.format,i.flags,i.initial_state)));
                }
                let res=candidate.filter(|v|v.kind==Kind::Resource && v.clxvi_backing.is_some()
                    && v.parent==queue.parent && v.resource.as_ref().is_some_and(|i|i.flags==0x00300005 && i.format==28)).ok_or_else(||{
                        eprintln!("[PHOENIX-V36.5-PRESENT-REJECT] unsupported or unknown display object {ptr:#x}");FAULT})?;
                (queue.handle,res.handle)
            };
            let mut g=st.graphics.lock().map_err(|_|FAULT)?;
            // Poll only executable work. A blocked wait is still blocked;
            // the existing present gate rejects in-flight ownership.
            g.phoenix_v36_pump(m).map_err(|e|{eprintln!("[PHOENIX-V36.5-PRESENT-PUMP-REJECT] {e:?}");FAULT})?;
            g.phoenix_v36_4_present_display(qh,rh)
                .map_err(|e|{eprintln!("[PHOENIX-V36.4-PRESENT-REJECT] token={token:#x} {e:?}");FAULT})?;
            Ok(0)
        });
        queue[32] = trampoline(registry, "PhoenixV364PresentX");
    }
    if queue.len() == 44
        && std::env::var_os("XENORA_PHOENIX_V36_5_QUEUE_METADATA").is_some_and(|v| v == "1")
    {
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV365QueueMarker",
            ServiceStatus::Partial,
            move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::Queue) {
                    return Err(FAULT);
                }
                // Profiling metadata only. Never complete or submit work here.
                Ok(0)
            },
        );
        let marker = trampoline(registry, "PhoenixV365QueueMarker");
        for slot in [11usize, 12, 13] {
            if queue[slot] == unsupported {
                queue[slot] = marker;
            }
        }
        if queue[28] == unsupported {
            queue[28] = trampoline(registry, "QueueGetDesc");
        }
        eprintln!("[PHOENIX-V36.5-QUEUE-METADATA] profiling slots=11/12/13 newer GetDesc=28");
    }
    if std::env::var_os("XENORA_PHOENIX_V36_4_SLOT_TRACE").is_some_and(|v| v == "1")
        && queue.len() == 44
    {
        for (slot, entry) in queue.iter_mut().enumerate() {
            if *entry != unsupported {
                continue;
            }
            let name = format!("PhoenixV364QueueSlot{slot}");
            registry.register_with_status(PRIVATE,&name,ServiceStatus::Partial,move |a,_,m|{
                eprintln!("[PHOENIX-V36.4-UNKNOWN-SLOT] kind=Queue slot={slot} caller={:x?} this={:#x} args=[{:#x},{:#x},{:#x}]",m.read_u64(a.rsp).ok(),a.rcx,a.rdx,a.r8,a.r9);
                Err(FAULT)
            });
            *entry = trampoline(registry, &name);
        }
    }
    let mut allocator = vec![unsupported; 10];
    allocator[..3].copy_from_slice(&base);
    allocator[6] = set_name;
    allocator[7] = get_device;
    allocator[8] = trampoline(registry, "AllocatorReset");
    allocator[9] = trampoline(registry, "AllocatorRegisterCallbackX");
    let mut list = vec![unsupported; 60];
    list[..3].copy_from_slice(&base);
    list[6] = set_name;
    list[7] = get_device;
    list[9] = trampoline(registry, "ListClose");
    list[10] = trampoline(registry, "ListReset");
    list[15] = trampoline(registry, "ListCopyBuffer");
    list[21] = trampoline(registry, "ListViewport");
    list[22] = trampoline(registry, "ListScissor");
    list[26] = trampoline(registry, "ListResourceBarrier");
    list[44] = trampoline(registry, "ListVertexBuffers");
    list[48] = trampoline(registry, "ListClearRtv");
    list[12] = trampoline(registry, "ListDxilDraw");
    list[13] = trampoline(registry, "ListDrawIndexed");
    list[16] = trampoline(registry, "ListCopyTextureRegion");
    list[17] = trampoline(registry, "ListCopyResource");
    list[20] = trampoline(registry, "ListDxilTopology");
    list[25] = trampoline(registry, "ListDxilPipeline");
    list[28] = trampoline(registry, "ListSetDescriptorHeaps");
    list[30] = trampoline(registry, "ListDxilRoot");
    list[32] = trampoline(registry, "ListSetRootTable");
    list[34] = trampoline(registry, "ListSetRootConstant");
    list[36] = trampoline(registry, "ListSetRootConstants");
    list[38] = trampoline(registry, "ListSetRootCbv");
    list[40] = trampoline(registry, "ListSetRootSrv");
    list[43] = trampoline(registry, "ListSetIndexBuffer");
    list[46] = trampoline(registry, "ListDxilTarget");
    list[47] = trampoline(registry, "ListClearDsv");

    // R4 slot 8 (GetType): common to desktop and newer console layouts
    // (the v33b remap leaves slots 0..27 intact). The recorded type is
    // cxx_list_desc word 0 for CreateCommandListX lists (creation admits
    // only 0=Direct / 2=Compute there). Desktop-created lists record no
    // type in Object and graphics exposes no list-type accessor, so fail
    // closed instead of guessing Direct.
    {
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "ListGetType",
            ServiceStatus::Partial,
            move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                let l = o
                    .0
                    .get(&a.rcx)
                    .filter(|x| x.kind == Kind::List)
                    .ok_or(FAULT)?;
                let Some(desc) = l.cxx_list_desc.as_ref() else {
                    eprintln!(
                        "[get-type-unknown] list={:#x} type not recorded (desktop-created list)",
                        a.rcx
                    );
                    return Err(FAULT);
                };
                match read32(desc, 0) {
                    ty @ 0..=3 => Ok(u64::from(ty)),
                    ty => {
                        eprintln!("[get-type-unknown] list={:#x} recorded type={ty}", a.rcx);
                        Err(FAULT)
                    }
                }
            },
        );
        list[8] = trampoline(registry, "ListGetType");
        // R4 slot 14 (Dispatch): no compute-dispatch recording exists in
        // graphics (GraphicsCommand has no Dispatch variant and there is
        // no cmd_dispatch), so log the counts and fail closed rather than
        // silently dropping the work. Handles.rs is outside this change.
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "ListDispatch",
            ServiceStatus::Partial,
            move |a, _, _| {
                let ty = {
                    let o = obs.lock().map_err(|_| FAULT)?;
                    let l = o
                        .0
                        .get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                    l.cxx_list_desc.as_ref().map(|d| read32(d, 0))
                };
                eprintln!(
                    "[dispatch-unrecorded] list={:#x} x={} y={} z={} desc_type={ty:?}",
                    a.rcx,
                    a.rdx as u32,
                    a.r8 as u32,
                    a.r9 as u32
                );
                Err(FAULT)
            },
        );
        list[14] = trampoline(registry, "ListDispatch");
    }
    // R4 slots 56-58 (SetMarker/BeginEvent/EndEvent): same numbers in
    // desktop and newer console layouts (the v33b shift starts at 59);
    // void, argument pointers are never dereferenced here.
    for (slot, name) in [
        (56usize, "ListSetMarker"),
        (57, "ListBeginEvent"),
        (58, "ListEndEvent"),
    ] {
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, _| {
            let o = obs.lock().map_err(|_| FAULT)?;
            if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                return Err(FAULT);
            }
            eprintln!(
                "[marker] slot={slot} list={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                a.rcx, a.rdx, a.r8, a.r9
            );
            Ok(0)
        });
        list[slot] = trampoline(registry, name);
    }

    if std::env::var_os("XENORA_PHOENIX_V36_8_RESOLVE").is_some_and(|v| v == "1") {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV368ResolveSubresource",
            ServiceStatus::Partial,
            move |a, _, m| {
                if a.r8 != 0
                    || a.get(4, m).map_err(ExitReason::MemoryFault)? != 0
                    || a.get(5, m).map_err(ExitReason::MemoryFault)? as u32 != 28
                {
                    return Err(FAULT);
                }
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                let dev = list_device(&o, a.rcx).ok_or(FAULT)?;
                let d =
                    o.0.get(&a.rdx)
                        .filter(|x| x.kind == Kind::Resource && x.parent == Some(dev))
                        .ok_or(FAULT)?;
                let s =
                    o.0.get(&a.r9)
                        .filter(|x| x.kind == Kind::Resource && x.parent == Some(dev))
                        .ok_or(FAULT)?;
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v368_record_resolve(l.handle, d.handle, s.handle)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V36.8-RESOLVE-REJECT] {e:?}");
                        FAULT
                    })?;
                Ok(0)
            },
        );
        list[19] = trampoline(registry, "PhoenixV368ResolveSubresource");
    }

    // Console and desktop slot 24: OMSetStencilRef(uint32). Slots 23/24 are
    // spec slots in every layout (larp table + D3D12 agree); register them
    // unconditionally instead of behind the attachments opt-in.
    {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV371StencilRef",
            ServiceStatus::Partial,
            move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v371_record_stencil_ref(l.handle, a.rdx as u32)
                    .map_err(|_| FAULT)?;
                Ok(0)
            },
        );
        list[24] = trampoline(registry, "PhoenixV371StencilRef");
        // Console and desktop slot 23: OMSetBlendFactor(const float[4]).
        // Measured guest shape: rdx points at four blend-factor floats.
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV372BlendFactor",
            ServiceStatus::Partial,
            move |a, _, m| {
                // larp/D3D12 OMSetBlendFactor accepts a null pointer: the
                // factor falls back to the D3D12 default (1, 1, 1, 1).
                let factor = if a.rdx == 0 {
                    eprintln!(
                        "[PHOENIX-V372-BLENDFACTOR] list={:#x} NULL-as-default factor=[1.0; 4]",
                        a.rcx
                    );
                    [1.0; 4]
                } else {
                    let mut raw = [0u8; 16];
                    m.read_bytes(a.rdx, &mut raw)
                        .map_err(ExitReason::MemoryFault)?;
                    let mut factor = [0f32; 4];
                    for (i, slot) in factor.iter_mut().enumerate() {
                        *slot = f32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
                    }
                    factor
                };
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                eprintln!(
                    "[PHOENIX-V36.9-BLENDFACTOR] list={:#x} factor={factor:?}",
                    a.rcx
                );
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v372_record_blend_factor(l.handle, factor)
                    .map_err(|_| FAULT)?;
                Ok(0)
            },
        );
        list[23] = trampoline(registry, "PhoenixV372BlendFactor");
    }

    // Console fence slot 12 returns the address of the per-fence cell
    // holding the completed value; slot 11 stays unsupported.
    let mut fence = vec![unsupported; 13];
    fence[..3].copy_from_slice(&base);
    fence[6] = set_name;
    fence[7] = get_device;
    fence[8] = trampoline(registry, "FenceCompleted");
    fence[9] = trampoline(registry, "FenceSetEvent");
    fence[10] = trampoline(registry, "FenceSignal");
    fence[12] = trampoline(registry, "FenceCompletedCell");
    for (name, kind, methods) in [
        ("CreateCommandQueue", Kind::Queue, queue.clone()),
        ("CreateCommandAllocator", Kind::Allocator, allocator),
    ] {
        let state = Arc::clone(state);
        let objects = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            name,
            ServiceStatus::Partial,
            move |args, _, memory| {
                let result = create_child(&state, &objects, &methods, kind, args, memory);
                if std::env::var_os("XENORA_CXVIII_QUEUE_TRACE").is_some() {
                    eprintln!("[phoenix-cxviii] {name} this={:#x} arg2={:#x} iid={:#x} out={:#x} result={result:?}", args.rcx, args.rdx, args.r8, args.r9);
                }
                result
            },
        );
    }
    let st_qx = Arc::clone(state);
    let o_qx = Arc::clone(&objects);
    let q_vt_x = queue;
    registry.register_with_status(
        PRIVATE,
        "CreateCommandQueueX",
        ServiceStatus::Partial,
        move |args, _, memory| create_queue_x(&st_qx, &o_qx, &q_vt_x, args, memory),
    );
    // Keep desktop slot 12 unchanged. Extend only the Xbox list vtable to
    // cover observed extension slots, with explicit traps for unknown methods.
    let mut cxx_vt = list.clone();
    cxx_vt.resize(160, unsupported);
    cxx_vt[139] = trampoline(registry, "ListResetX");
    // Console CopyTextureRegionX/CopyResourceX: newer slots 85/86,
    // older layout 83/84 (both pairs currently unsupported/free in
    // this table; the V33B remap below does not touch 83..=86).
    // X = base copy arguments plus trailing flags word(s), delegated
    // to the base handlers in list_batch3_method, which ignore the
    // trailing stack words. Desktop slots 16/17 are unchanged.
    for (slot_new, slot_old, name) in [
        (85usize, 83usize, "ListCopyTextureRegionX"),
        (86, 84, "ListCopyResourceX"),
    ] {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            list_batch3_method(name, &st, &obs, a, m)
        });
        let tramp = trampoline(registry, name);
        cxx_vt[slot_new] = tramp;
        cxx_vt[slot_old] = tramp;
    }
    // OMSetDepthBounds(float min, float max): legacy slot 68, newer slot
    // 70 (+2 shift at >=59). Float args arrive in XMM1/XMM2 (Win64 arg
    // positions 1/2); integer registers hold stale values on this call.
    {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "ListDepthBounds",
            ServiceStatus::Partial,
            move |a, cpu, _| {
                let min = f32::from_bits(cpu.xmm[1] as u32);
                let max = f32::from_bits(cpu.xmm[2] as u32);
                let o = obs.lock().map_err(|_| FAULT)?;
                let l = o
                    .0
                    .get(&a.rcx)
                    .filter(|x| x.kind == Kind::List)
                    .ok_or(FAULT)?;
                eprintln!(
                    "[PHOENIX-V374-DEPTHBOUNDS] list={:#x} min={min:?} max={max:?}",
                    a.rcx
                );
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v374_record_depth_bounds(l.handle, min, max)
                    .map_err(|_| FAULT)?;
                Ok(0)
            },
        );
        cxx_vt[68] = trampoline(registry, "ListDepthBounds");
    }
    for (slot, name) in [
        (69usize, "ListWrite32BottomX"),
        (70, "ListWrite64BottomX"),
        (71, "ListWait32BitValueX"),
        (72, "ListWait64BitValueX"),
        (88, "ListWrite32TopX"),
        (89, "ListWrite64TopX"),
    ] {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            phoenix_v30_memory_method(name, &st, &obs, a, m)
        });
        cxx_vt[slot] = trampoline(registry, name);
    }
    for (slot, name) in [
        (131usize, "ListXFlushGpuCacheRange"),
        (132usize, "ListXFlushShaderCacheRange"),
    ] {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            cxxi_cache_order(
                &st,
                &obs,
                slot,
                a,
                m,
                std::env::var_os("XENORA_CXXI_CACHE_ORDER").is_some_and(|v| v == "1"),
            )
        });
        cxx_vt[slot] = trampoline(registry, name);
    }
    if std::env::var_os("XENORA_PHOENIX_V33B_NEW_LIST").is_some_and(|v| v == "1") {
        phoenix_v33b_console_base(&list, &mut cxx_vt, unsupported);
        for slot in [69usize, 70, 71, 72, 73, 74, 88, 89, 90, 91] {
            cxx_vt[slot] = unsupported;
        }
        for (slot, name) in [
            (71usize, "ListWrite32BottomX"),
            (72, "ListWrite64BottomX"),
            (73, "ListWait32BitValueX"),
            (74, "ListWait64BitValueX"),
            (90, "ListWrite32TopX"),
            (91, "ListWrite64TopX"),
        ] {
            cxx_vt[slot] = trampoline(registry, name);
        }
        cxx_vt[70] = trampoline(registry, "ListDepthBounds");
        // R4 slots 59/60 (InsertGpuMarker/InsertTimingMarker), newer
        // console layout only: registered in cxx_vt here, never in the
        // 60-slot desktop list[]. Void; argument pointers not dereferenced.
        for (slot, name) in [
            (59usize, "ListInsertGpuMarker"),
            (60, "ListInsertTimingMarker"),
        ] {
            let obs = Arc::clone(&objects);
            registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                    return Err(FAULT);
                }
                eprintln!(
                    "[marker] slot={slot} list={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                    a.rcx, a.rdx, a.r8, a.r9
                );
                Ok(0)
            });
            cxx_vt[slot] = trampoline(registry, name);
        }
        // R4 slot 101 (DriverHintX), newer only: larp returns 0.
        {
            let obs = Arc::clone(&objects);
            registry.register_with_status(
                PRIVATE,
                "ListDriverHintX101",
                ServiceStatus::Partial,
                move |a, _, _| {
                    let o = obs.lock().map_err(|_| FAULT)?;
                    if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                        return Err(FAULT);
                    }
                    eprintln!(
                        "[driver-hint-x] slot=101 list={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                        a.rcx, a.rdx, a.r8, a.r9
                    );
                    Ok(0)
                },
            );
            cxx_vt[101] = trampoline(registry, "ListDriverHintX101");
        }
        // R4 slot 148 (AllocateUpload(size, align) -> guest ptr), newer
        // only. Allocations are made inside GuestMemory via the heap
        // allocation API, so the result is a real guest VA (never a host
        // pointer): each call gets its own aligned guest allocation whose
        // pointer stays stable. Per-(list, graphics handle) totals are
        // kept in this closure map with a 64MiB cap. Limitation: no
        // Reset/Release hook exists in this file, so allocations are not
        // rewound or freed on list reset/release; they live for the
        // process duration (bounded by the per-list cap).
        {
            let obs = Arc::clone(&objects);
            let totals = Arc::new(Mutex::new(BTreeMap::<(u64, u64), u64>::new()));
            registry.register_with_status(
                PRIVATE,
                "ListAllocateUpload148",
                ServiceStatus::Partial,
                move |a, _, m| {
                    let size = a.rdx as u32;
                    let align = a.r8 as u32;
                    let handle = {
                        let o = obs.lock().map_err(|_| FAULT)?;
                        o.0.get(&a.rcx)
                            .filter(|x| x.kind == Kind::List)
                            .ok_or(FAULT)?
                            .handle
                    };
                    if size == 0 || align == 0 || !align.is_power_of_two() || align > 4096 {
                        eprintln!(
                            "[allocate-upload-reject] list={:#x} size={size} align={align} invalid size/alignment",
                            a.rcx
                        );
                        return Err(FAULT);
                    }
                    let key = (a.rcx, handle.to_u64());
                    {
                        let totals = totals.lock().map_err(|_| FAULT)?;
                        let used = totals.get(&key).copied().unwrap_or(0);
                        let exceeds = match used.checked_add(u64::from(size)) {
                            Some(total) => total > 64 * 1024 * 1024,
                            None => true,
                        };
                        if exceeds {
                            eprintln!(
                                "[allocate-upload-reject] list={:#x} size={size} used={used} exceeds 64MiB per-list cap",
                                a.rcx
                            );
                            return Err(FAULT);
                        }
                    }
                    let at = m
                        .map_heap_allocation_aligned(
                            PROCESS_HEAP,
                            size as usize,
                            u64::from(align),
                        )
                        .map_err(|e| {
                            eprintln!(
                                "[allocate-upload-reject] list={:#x} guest allocation failed: {e:?}",
                                a.rcx
                            );
                            FAULT
                        })?;
                    {
                        let mut totals = totals.lock().map_err(|_| FAULT)?;
                        *totals.entry(key).or_insert(0) += u64::from(size);
                    }
                    eprintln!(
                        "[allocate-upload] list={:#x} size={size} align={align} ptr={at:#x}",
                        a.rcx
                    );
                    Ok(at)
                },
            );
            cxx_vt[148] = trampoline(registry, "ListAllocateUpload148");
        }
        if std::env::var_os("XENORA_PHOENIX_V36_1_QUEUE_X").is_some_and(|v| v == "1") {
            let st = Arc::clone(state);
            let obs = Arc::clone(&objects);
            registry.register_with_status(
                PRIVATE,
                "ListBarrier146X",
                ServiceStatus::Partial,
                move |a, _, m| {
                    let enabled = std::env::var_os("XENORA_PHOENIX_V36_2_BARRIER146")
                        .is_some_and(|v| v == "1");
                    phoenix_v36_2_barrier146(&st, &obs, a, m, enabled)
                },
            );
            cxx_vt[146] = trampoline(registry, "ListBarrier146X");
            // Console list slot 126: recorder fallback for the packed
            // state word + 16-byte block (measured shape: packed dword
            // in rdx, block pointer in r8). The recorder's inline packet
            // path already recorded the underlying state; answer void.
            let obs126 = Arc::clone(&objects);
            registry.register_with_status(
                PRIVATE,
                "ListSlot126State",
                ServiceStatus::Partial,
                move |a, _, m| {
                    let _ = m;
                    let o = obs126.lock().map_err(|_| FAULT)?;
                    if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                        return Err(FAULT);
                    }
                    eprintln!(
                        "[PHOENIX-V36.9-SLOT126] list={:#x} packed={:#x} block={:#x}",
                        a.rcx, a.rdx, a.r8
                    );
                    Ok(0)
                },
            );
            cxx_vt[126] = trampoline(registry, "ListSlot126State");
            // Console list slot 75: measured recorder fallback, answered 0
            // and not forwarded on console.
            {
                let obs_s = Arc::clone(&objects);
                registry.register_with_status(
                    PRIVATE,
                    "ListSlot75State",
                    ServiceStatus::Partial,
                    move |a, _, m| {
                        let _ = m;
                        let o = obs_s.lock().map_err(|_| FAULT)?;
                        if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                            return Err(FAULT);
                        }
                        eprintln!(
                            "[PHOENIX-V36.9-SLOT75] list={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                            a.rcx, a.rdx, a.r8, a.r9
                        );
                        Ok(0)
                    },
                );
                cxx_vt[75] = trampoline(registry, "ListSlot75State");
            }
            // Console list slot 142: quad/sample mask (larp slot-table:
            // records a u64 sample-mask state applied at draw via a
            // killed-pixel pipeline variant). Record the mask into the
            // list here; applying it to rendering is future work, so a
            // non-full mask is logged as a warning instead of silently
            // rendering differently. Slots 131/132 are NOT shadowed
            // here: they already carry the flush-cache-range handlers
            // above, which record into the list; a no-op shadow once
            // left submitted lists empty.
            {
                let st142 = Arc::clone(&state);
                let obs142 = Arc::clone(&objects);
                registry.register_with_status(
                    PRIVATE,
                    "ListSlot142State",
                    ServiceStatus::Partial,
                    move |a, _, _| {
                        let (handle, mask) = {
                            let o = obs142.lock().map_err(|_| FAULT)?;
                            let l = o
                                .0
                                .get(&a.rcx)
                                .filter(|x| x.kind == Kind::List)
                                .ok_or(FAULT)?;
                            (l.handle, a.rdx)
                        };
                        st142
                            .graphics
                            .lock()
                            .unwrap()
                            .phoenix_v373_record_quad_mask(handle, mask)
                            .map_err(|_| FAULT)?;
                        eprintln!(
                            "[PHOENIX-V373-QUADMASK] list={:#x} mask={:#x}",
                            a.rcx, mask
                        );
                        if mask != u64::MAX {
                            eprintln!("[PHOENIX-V373-QUADMASK-WARN] non-full quad mask recorded but not yet applied to pipeline variant — pixels may differ");
                        }
                        Ok(0)
                    },
                );
                cxx_vt[142] = trampoline(registry, "ListSlot142State");
            }
        }
        eprintln!(
            "[PHOENIX-V33B-LAYOUT] newer console list: heaps=32 writes=71/72 waits=73/74 reset=139"
        );
    }
    if std::env::var_os("XENORA_PHOENIX_V36_4_SLOT_TRACE").is_some_and(|v| v == "1") {
        for (slot, entry) in cxx_vt.iter_mut().enumerate() {
            if *entry != unsupported {
                continue;
            }
            let name = format!("PhoenixV364ListSlot{slot}");
            registry.register_with_status(PRIVATE,&name,ServiceStatus::Partial,move |a,_,m|{
                eprintln!("[PHOENIX-V36.4-UNKNOWN-SLOT] kind=List slot={slot} caller={:x?} this={:#x} args=[{:#x},{:#x},{:#x}]",m.read_u64(a.rsp).ok(),a.rcx,a.rdx,a.r8,a.r9);
                Err(FAULT)
            });
            *entry = trampoline(registry, &name);
        }
    }
    let cxx_state = Arc::clone(state);
    let cxx_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateCommandListX",
        ServiceStatus::Partial,
        move |a, _, m| {
            let enabled = std::env::var_os("XENORA_CXX_LIST_X").is_some_and(|v| v == "1");
            let result = cxx_new_command_list_x(&cxx_state, &cxx_objects, &cxx_vt, a, m, enabled);
            if std::env::var_os("XENORA_CXX_LIST_TRACE").is_some() {
                eprintln!("[phoenix-cxx] CreateCommandListX result={result:?}");
            }
            result
        },
    );
    let st = Arc::clone(state);
    let o = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateCommandList",
        ServiceStatus::Partial,
        move |args, _, memory| new_command_list(&st, &o, &list, args, memory),
    );
    let st = Arc::clone(state);
    let o = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateFence",
        ServiceStatus::Partial,
        move |args, _, memory| new_fence(&st, &o, &fence, args, memory),
    );
    for (slot, name) in [
        (8, "CreateCommandQueue"),
        (9, "CreateCommandAllocator"),
        (12, "CreateCommandList"),
        (36, "CreateFence"),
        (48, "CreateCommandQueueX"),
    ] {
        device[slot] = trampoline(registry, name);
    }
    let state = Arc::clone(state);
    let result = Arc::clone(&objects);
    device[27] = trampoline(registry, "CreateCommittedResource");
    device[14] = trampoline(registry, "CreateRtvHeap");
    device[15] = trampoline(registry, "RtvIncrement");
    device[17] = trampoline(registry, "CreateCbv");
    device[18] = trampoline(registry, "CreateSrv");
    device[19] = trampoline(registry, "CreateUav");
    device[20] = trampoline(registry, "CreateRtv");
    device[21] = trampoline(registry, "CreateDsv");
    device[22] = trampoline(registry, "CreateSampler");
    device[23] = trampoline(registry, "CopyDescriptors");
    device[24] = trampoline(registry, "CopyDescriptorsSimple");
    device[10] = trampoline(registry, "CreateDxilGraphicsPipeline");
    device[16] = trampoline(registry, "CreateEmptyRootSignature");
    for (extended, name) in [
        (false, "CreateComputePipelineState"),
        (true, "CreateComputePipelineStateX"),
    ] {
        let compute_objects = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            phoenix_v8_compute_pso(&compute_objects, a, m, extended)
        });
    }
    device[11] = trampoline(registry, "CreateComputePipelineState");

    let cxliii_st = Arc::clone(&state);
    let cxliii_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateRawSrvX",
        ServiceStatus::Partial,
        move |a, _, m| {
            let enabled = std::env::var_os("XENORA_CXLIII_RAW_SRV").is_some_and(|v| v == "1");

            cxliii_create_raw_srv_x(&cxliii_st, &cxliii_objects, a, m, enabled)
        },
    );

    device[73] = trampoline(registry, "CreateCommandListX");
    device[76] = device[27];
    // Keep the public desktop vtable unchanged. Every unimplemented Xbox
    // extension in this expanded table has an explicit unsupported thunk.
    let cxxviii_st = Arc::clone(&state);
    let cxxviii_o = Arc::clone(&objects);
    registry.register_with_status(PRIVATE, "CreatePlacedResourceX", ServiceStatus::Partial,
        move |a, _, m| {
            let enabled = std::env::var_os("XENORA_CXXVIII_PLACED_BUFFER").is_some_and(|v| v == "1");
            let result = cxxviii_create_placed_resource_x(&cxxviii_st, &cxxviii_o, a, m, enabled);
            if enabled {
                eprintln!("[phoenix-cxxviii] CreatePlacedResourceX this={:#x} va={:#x} desc={:#x} layout={:#x} result={result:?}", a.rcx, a.rdx, a.r8, a.r9);
            }
            result
        });
    let mut xbox_device = device.clone();
    xbox_device[39] = trampoline(registry, "CreateQueryHeap");
    xbox_device[41] = trampoline(registry, "CreateCommandSignature");

    xbox_device.resize(134, unsupported);
    let v11_alloc_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "GetResourceAllocationInfo2X",
        ServiceStatus::Partial,
        move |a, _, m| phoenix_v11_allocation_info2(&v11_alloc_objects, a, m),
    );
    xbox_device[108] = trampoline(registry, "GetResourceAllocationInfo2X");
    xbox_device[70] = trampoline(registry, "CreateRawSrvX");
    xbox_device[62] = trampoline(registry, "CreateComputePipelineStateX");

    // PHOENIX_GRAPHICS_BATCH_V5: the cache-specific PSO methods are not
    // ordinary pipeline descriptors. Reject the cache path without trapping,
    // creating a dummy object, or interpreting opaque serialized GPU data.
    for (slot, name) in [
        (57usize, "CreatePrecompiledGraphicsPipelineX"),
        (67usize, "CreatePrecompiledComputePipelineX"),
    ] {
        let cache_objects = Arc::clone(&objects);
        let calls = std::sync::atomic::AtomicU64::new(0);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial,
            move |a, _, m| {
                if !cache_objects.lock().map_err(|_| FAULT)?.0.get(&a.rcx)
                    .is_some_and(|o| o.kind == Kind::Device) {
                    return Ok(INVALID);
                }
                if a.r9 == 0 { return Ok(0x8000_4003); }
                if m.check_write(a.r9, 8).is_err() { return Ok(0x8000_4003); }
                m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
                if a.rdx == 0 { return Ok(INVALID); }
                if !matches!(read_iid(m, a.r8), Ok(Some(iid)) if iid == DXIL_PIPELINE) {
                    return Ok(NO_INTERFACE);
                }
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed).saturating_add(1);
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some()
                    && (n <= 8 || n.is_power_of_two()) {
                    eprintln!("[PHOENIX-V5-PSO-CACHE] slot={slot} calls={n} hr=0x80004001 out=null");
                }
                if std::env::var_os("XENORA_PHOENIX_V36_8_CACHE_TRACE").is_some_and(|v|v=="1") && (n<=16||n.is_power_of_two()) {
                    let mut head=[0u8;64];if m.read_bytes(a.rdx,&mut head).is_ok(){
                        eprintln!("[PHOENIX-V36.8-CACHE] slot={slot} bytes={head:02x?}; opaque cache not executed");
                    }
                }
                // E_NOTIMPL: the guest may choose its normal creation path.
                Ok(0x8000_4001)
            });
        xbox_device[slot] = trampoline(registry, name);
    }

    // Slot 86: console CreatePipelineState over a pipeline-stream descriptor.
    let mut slot86_pipeline_vt = vec![unsupported; 9];
    slot86_pipeline_vt[..3].copy_from_slice(&base);
    slot86_pipeline_vt[6] = set_name;
    slot86_pipeline_vt[7] = get_device;
    let slot86_state = Arc::clone(&state);
    let slot86_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreatePipelineStateX",
        ServiceStatus::Partial,
        move |a, _, m| {
            slot86_create_pipeline_state(&slot86_state, &slot86_objects, &slot86_pipeline_vt, a, m)
        },
    );
    xbox_device[86] = trampoline(registry, "CreatePipelineStateX");

    // CLXXXVI: console RegisterPagePool.
    let clxxxvi_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "RegisterPagePool",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os(
                "XENORA_CLXXXVI_PAGE_POOL"
            ).is_some_and(|v| v == "1") {
                return Err(FAULT);
            }

            let mut o = clxxxvi_objects
                .lock()
                .map_err(|_| FAULT)?;

            let Some(device) = o.0.get(&a.rcx) else {
                return Ok(INVALID);
            };

            if device.kind != Kind::Device {
                return Ok(INVALID);
            }

            let out_end = match a.r9.checked_add(8) {
                Some(end) => end,
                None => return Ok(INVALID),
            };

            // Protect all live COM object storage.
            for &ptr in o.0.keys() {
                let size = m.heap_allocation_size(
                    PROCESS_HEAP,
                    ptr,
                ).ok_or(FAULT)?;

                let end = ptr.checked_add(
                    size as u64
                ).ok_or(FAULT)?;

                if a.r9 < end && ptr < out_end {
                    return Ok(INVALID);
                }
            }

            let dev = o.0.get_mut(&a.rcx)
                .ok_or(FAULT)?;

            match dev.clxxxvi_page_pools
                .clxxxvi_register_page_pool(
                    m,
                    a.rdx,
                    a.r8 as u32,
                    a.r9,
                )
            {
                Ok(handle) => {
                    eprintln!(
                        "[CLXXXVI] RegisterPagePool device={:#x} base={:#x} pages={} bytes={} handle={handle:#x} out={:#x} execution=unsupported",
                        a.rcx,
                        a.rdx,
                        a.r8 as u32,
                        u64::from(a.r8 as u32) * 65536,
                        a.r9,
                    );

                    Ok(0)
                }

                Err(hr) => {
                    eprintln!(
                        "[CLXXXVI] RegisterPagePool rejected base={:#x} pages={} out={:#x} hr={hr:#x}",
                        a.rdx,
                        a.r8 as u32,
                        a.r9,
                    );

                    Ok(hr)
                }
            }
        },
    );

    xbox_device[74] = trampoline(registry, "RegisterPagePool");

    // CLXXXII: console sampler ABI diagnostics.
    let clxxxii_state = Arc::clone(&state);
    let clxxxii_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateSamplerX",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os("XENORA_CLXXXII_SAMPLER_TRACE")
                .is_some_and(|v| v == "1")
            {
                return Err(FAULT);
            }

            let o = clxxxii_objects.lock().unwrap();

            if !o.0.get(&a.rcx)
                .is_some_and(|x| x.kind == Kind::Device)
            {
                return Err(FAULT);
            }

            let caller = m.read_u64(a.rsp).ok();

            let words = |base: u64, count: usize| {
                (0..count)
                    .map(|i| {
                        base.checked_add((i * 4) as u64)
                            .and_then(|p| m.read_u32(p).ok())
                    })
                    .collect::<Vec<_>>()
            };

            let slot = decode_view_heap_slot(
                &o,
                &clxxxii_state,
                a.rcx,
                a.r8,
            );

            let dest_readable = m.can_read(a.r8, 16);
            let dest_writable = m.check_write(a.r8, 16).is_ok();

            eprintln!(
                "[CLXXXII] sampler caller={caller:#x?} device={:#x} desc={:#x} dest={:#x} arg4={:#x} arg5={:#x?} arg6={:#x?}",
                a.rcx,
                a.rdx,
                a.r8,
                a.r9,
                a.get(4, m).ok(),
                a.get(5, m).ok(),
            );

            eprintln!(
                "[CLXXXII] sampler desc_words={:08x?}",
                words(a.rdx, 27),
            );

            eprintln!(
                "[CLXXXII] sampler destination slot={slot:?} readable={dest_readable} writable={dest_writable} words={:08x?}",
                words(a.r8, 4),
            );

            // Distinguish a descriptor destination from a COM object.
            if let Some(obj) = o.0.get(&a.r8) {
                eprintln!(
                    "[CLXXXII] sampler destination_is_com_object handle={:?} parent={:#x?}",
                    obj.handle,
                    obj.parent,
                );
            }


            // CLXXXIII: bounded, opt-in metadata admission.
            if std::env::var_os(
                "XENORA_CLXXXIII_CONSOLE_SAMPLER"
            ).is_some_and(|v| v == "1") {
                let Some((heap, index)) = slot else {
                    eprintln!(
                        "[CLXXXIII] rejected: no live destination heap"
                    );

                    return Err(FAULT);
                };

                if !dest_readable || !dest_writable {
                    eprintln!(
                        "[CLXXXIII] rejected: inaccessible destination"
                    );

                    return Err(FAULT);
                }

                let arg5 = a.get(4, m)
                    .map_err(ExitReason::MemoryFault)?;

                // Read only the observed 84-byte prefix.
                // Do not assume trailing captured words belong
                // to the same descriptor.
                let mut raw = [0u8; 84];

                m.read_bytes(a.rdx, &mut raw)
                    .map_err(ExitReason::MemoryFault)?;

                let mut descriptor = [0u32; 21];

                for (i, value) in
                    descriptor.iter_mut().enumerate()
                {
                    *value = read32(&raw, i * 4);
                }

                let device = o.0.get(&a.rcx)
                    .filter(|obj| obj.kind == Kind::Device)
                    .ok_or(FAULT)?
                    .handle;

                let result = clxxxii_state
                    .graphics
                    .lock()
                    .unwrap()
                    .clxxxiii_create_console_sampler(
                        device,
                        descriptor,
                        a.r9,
                        arg5,
                        CpuDescriptorHandle(a.r8),
                    );

                match result {
                    Ok(()) => {
                        eprintln!(
                            "[CLXXXIII] ConsoleSampler installed heap={heap:?} slot={index} dest={:#x} arg4={:#x} arg5={arg5:#x} execution=unsupported",
                            a.r8,
                            a.r9,
                        );

                        return Ok(0);
                    }

                    Err(error) => {
                        let reason = clxxxii_state
                            .graphics
                            .lock()
                            .unwrap()
                            .clxxxiii_console_sampler_rejection(
                                &descriptor,
                                a.r9,
                                arg5,
                                CpuDescriptorHandle(a.r8),
                            );

                        eprintln!(
                            "[CLXXXIII] sampler rejected error={error:?} reason={reason:?} words={descriptor:08x?}"
                        );

                        return Err(FAULT);
                    }
                }
            }

            // Preserve the diagnostic-only path when disabled.
            Err(FAULT)
        },
    );

    xbox_device[61] = trampoline(registry, "CreateSamplerX");

    // Phoenix CXLIX: slot 127 resource creation.
    let cxlix_st = Arc::clone(&state);
    let cxlix_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateCommittedResource3X",
        ServiceStatus::Partial,
        move |a, _, m| {
            let enabled =
                std::env::var_os("XENORA_CXLIX_DISPLAY_RESOURCE").is_some_and(|v| v == "1");

            let result =
                cxlix_create_committed_resource3_x(&cxlix_st, &cxlix_objects, a, m, enabled);

            eprintln!("[CXLIX] CreateCommittedResource3X result={result:?}");

            result
        },
    );

    xbox_device[127] = trampoline(registry, "CreateCommittedResource3X");

    xbox_device[133] = trampoline(registry, "CreatePlacedResourceX");
    objects.lock().unwrap().3 = xbox_device;
    registry.register_with_status(
        DLL,
        "D3D12CreateDevice",
        ServiceStatus::Partial,
        move |args, _, memory| create_device(&state, &objects, &device, args, memory),
    );
    registry.register_with_status(
        DLL,
        "D3D12GetDebugInterface",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if args.rdx != 0 {
                memory
                    .check_write(args.rdx, 8)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_u64(args.rdx, 0)
                    .map_err(ExitReason::MemoryFault)?;
            }
            if read_iid(memory, args.rcx)?.is_none() {
                return Ok(INVALID);
            }
            Ok(NO_INTERFACE)
        },
    );
    result
}
