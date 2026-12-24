fn queue_get_desc(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().unwrap();
    let (queue, out, obj) = match (o.0.get(&a.rcx), o.0.get(&a.rdx)) {
        (Some(x), None) if x.kind == Kind::Queue => (a.rcx, a.rdx, x),
        (None, Some(x)) if x.kind == Kind::Queue => (a.rdx, a.rcx, x),
        _ => return Err(FAULT),
    };
    let end = out.checked_add(16).ok_or(FAULT)?;
    let size = m.heap_allocation_size(PROCESS_HEAP, queue).ok_or(FAULT)?;
    if out == 0 || (out < queue.checked_add(size as u64).ok_or(FAULT)? && queue < end) {
        return Err(FAULT);
    }
    // Existing QueueX path stores no descriptor; retain its old default.
    let raw = obj.cxviii_queue_desc.unwrap_or([0u8; 16]);
    let _ = state;
    m.check_write(out, 16).map_err(ExitReason::MemoryFault)?;
    m.write_bytes(out, &raw).map_err(ExitReason::MemoryFault)?;
    Ok(out)
}

fn resource_get_desc(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().unwrap();
    let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Resource) else {
        return Err(FAULT);
    };
    let info = obj.resource.as_ref().ok_or(FAULT)?;
    let out = a.rdx;
    if out == 0 {
        return Err(FAULT);
    }
    m.check_write(out, 56).map_err(ExitReason::MemoryFault)?;
    if let Some(raw) = obj.cxxviii_placed_desc.as_ref() {
        m.write_bytes(out, &raw[..56])
            .map_err(ExitReason::MemoryFault)?;
        return Ok(out);
    }
    let mut raw = [0u8; 56];
    let dim = match info.dimension {
        ResourceDimension::Buffer => 1u32,
        ResourceDimension::Texture2D => 3u32,
        _ => 0u32,
    };
    let width = if info.width != 0 {
        info.width
    } else {
        info.bytes as u64
    };
    let height = info.height.max(1);
    raw[0..4].copy_from_slice(&dim.to_le_bytes());
    raw[16..24].copy_from_slice(&width.to_le_bytes());
    raw[24..28].copy_from_slice(&height.to_le_bytes());
    raw[28..30].copy_from_slice(&1u16.to_le_bytes());
    raw[30..32].copy_from_slice(&info.mip_levels.max(1).to_le_bytes());
    raw[32..36].copy_from_slice(&info.format.to_le_bytes());
    raw[36..40].copy_from_slice(&1u32.to_le_bytes());
    raw[44..48].copy_from_slice(&u32::from(dim == 1).to_le_bytes());
    raw[48..52].copy_from_slice(&info.flags.to_le_bytes());
    m.write_bytes(out, &raw).map_err(ExitReason::MemoryFault)?;
    Ok(out)
}

fn create_queue_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vtable: &[u64],
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if args.rdx == 0 || args.r9 == 0 {
        return Ok(INVALID);
    }
    memory
        .check_write(args.r9, 8)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(args.r9, 0)
        .map_err(ExitReason::MemoryFault)?;
    let Some(iid) = read_iid(memory, args.r8)? else {
        return Ok(INVALID);
    };
    if iid != QUEUE && iid != UNKNOWN {
        return Ok(NO_INTERFACE);
    }
    let ty = match memory.read_u32(args.rdx).map_err(ExitReason::MemoryFault)? {
        0 => CommandListType::Direct,
        2 => CommandListType::Compute,
        3 => CommandListType::Copy,
        _ => return Ok(UNSUPPORTED),
    };
    let mut objects = objects.lock().unwrap();
    let Some(owner) = objects.0.get(&args.rcx) else {
        return Ok(INVALID);
    };
    if owner.kind != Kind::Device {
        return Ok(INVALID);
    }
    let mut graphics = state.graphics.lock().unwrap();
    let handle = graphics
        .create_command_queue(owner.handle, ty)
        .map_err(|_| FAULT)?;
    let Some(at) = allocate(
        memory,
        &mut objects,
        Kind::Queue,
        handle,
        Some(args.rcx),
        vtable,
    )?
    else {
        graphics.destroy_command_queue(handle).map_err(|_| FAULT)?;
        return Ok(OUT_OF_MEMORY);
    };
    memory
        .write_u64(args.r9, at)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

/// Allocate an Xbox-extended `ID3D12Device` COM object sharing `d3d12_device`'s
/// `Objects` registry and vtable (including `CreateCommandQueueX` and frame pacing slots).
pub(super) fn create_xbox_device_object(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    memory: &mut GuestMemory,
    iid: &[u8; 16],
    out_ptr: u64,
) -> Result<u64, ExitReason> {
    if !is_device_iid(iid) && *iid != UNKNOWN {
        return Ok(NO_INTERFACE);
    }
    let mut o = objects.lock().unwrap();
    let vtable = o.3.clone();
    if vtable.is_empty() {
        return Ok(UNSUPPORTED);
    }
    let mut g = state.graphics.lock().unwrap();
    let handle = g.create_device().map_err(|_| FAULT)?;
    // 0x58-byte Xbox Device header (vtable at 0x00, out_of_line[0]=1 at 0x18) followed by vtable.
    let total_bytes = 0x58 + vtable.len() * 8;
    let Ok(at) = memory.map_com_object_allocation(total_bytes) else {
        g.destroy_device(handle).map_err(|_| FAULT)?;
        return Ok(OUT_OF_MEMORY);
    };
    let write = (|| {
        memory
            .write_bytes(at, &[0u8; 0x58])
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(at, at + 0x58)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(at + 0x18, 1)
            .map_err(ExitReason::MemoryFault)?;
        for (i, entry) in vtable.iter().enumerate() {
            memory
                .write_u64(at + 0x58 + i as u64 * 8, *entry)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok::<_, ExitReason>(())
    })();
    if let Err(err) = write {
        memory.release_heap_allocation(PROCESS_HEAP, at);
        g.destroy_device(handle).map_err(|_| FAULT)?;
        return Err(err);
    }
    o.0.insert(
        at,
        Object {
            kind: Kind::Device,
            references: 1,
            handle,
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
    if let Err(err) = memory.write_u64(out_ptr, at) {
        o.0.remove(&at);
        memory.release_heap_allocation(PROCESS_HEAP, at);
        g.destroy_device(handle).map_err(|_| FAULT)?;
        return Err(ExitReason::MemoryFault(err));
    }
    Ok(0)
}

