fn create_device(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vtable: &[u64],
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let Some(iid) = read_iid(memory, args.r8)? else {
        return Ok(INVALID);
    };
    if args.r9 != 0 {
        memory
            .check_write(args.r9, 8)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(args.r9, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    let valid_level = matches!(
        args.rdx as u32,
        0x9100 | 0x9200 | 0x9300 | 0xa000 | 0xa100 | 0xb000 | 0xb100 | 0xc000 | 0xc100 | 0xc200
    );
    if !valid_level {
        return Ok(UNSUPPORTED);
    }
    let valid_adapter = if args.rcx == 0 {
        true
    } else {
        let o = objects.lock().unwrap();
        o.0.get(&args.rcx)
            .is_some_and(|obj| obj.kind == Kind::DxgiAdapter)
    };
    if !valid_adapter {
        return Ok(UNSUPPORTED);
    }
    if !is_device_iid(&iid) && iid != UNKNOWN {
        return Ok(NO_INTERFACE);
    }
    if args.r9 == 0 {
        return Ok(1);
    }
    let mut objects = objects.lock().unwrap();
    let mut graphics = state.graphics.lock().unwrap();
    let handle = graphics.create_device().map_err(|_| FAULT)?;
    let Some(at) = allocate(memory, &mut objects, Kind::Device, handle, None, vtable)? else {
        graphics.destroy_device(handle).map_err(|_| FAULT)?;
        return Ok(OUT_OF_MEMORY);
    };
    memory
        .write_u64(args.r9, at)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
fn create_child(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vtable: &[u64],
    kind: Kind,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // CXVIII: single-node queue descriptor. Preserve actual descriptor bytes.
    let queue_desc = if kind == Kind::Queue {
        if args.rdx == 0 {
            return Ok(INVALID);
        }
        let mut raw = [0u8; 16];
        memory
            .read_bytes(args.rdx, &mut raw)
            .map_err(ExitReason::MemoryFault)?;
        Some(raw)
    } else {
        None
    };
    let ty = queue_desc
        .as_ref()
        .map_or(args.rdx as u32, |raw| read32(raw, 0));
    if args.r9 == 0 {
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
    if let Some(raw) = queue_desc.as_ref() {
        let priority = read32(raw, 4) as i32;
        let flags = read32(raw, 8);
        let node = read32(raw, 12);
        if std::env::var_os("XENORA_CXVIII_QUEUE_TRACE").is_some() {
            eprintln!(
                "[phoenix-cxviii] queue desc type={ty} priority={priority} flags={flags:#x} node={node:#x} iid={iid:02x?}"
            );
        }
        // No unsupported scheduling priority or timeout flag is silently ignored.
        if priority != 0 || flags != 0 || node > 1 {
            return Ok(UNSUPPORTED);
        }
    }
    if iid != kind.iid() {
        return Ok(NO_INTERFACE);
    }
    let ty = match ty {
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
    let handle = if kind == Kind::Queue {
        graphics.create_command_queue(owner.handle, ty)
    } else {
        graphics.create_command_allocator(owner.handle, ty)
    }
    .map_err(|_| FAULT)?;
    let Some(at) = allocate(memory, &mut objects, kind, handle, Some(args.rcx), vtable)? else {
        if kind == Kind::Queue {
            graphics.destroy_command_queue(handle).map_err(|_| FAULT)?;
        } else {
            graphics
                .destroy_command_allocator(handle)
                .map_err(|_| FAULT)?;
        }
        return Ok(OUT_OF_MEMORY);
    };
    if let Some(raw) = queue_desc {
        objects.0.get_mut(&at).ok_or(FAULT)?.cxviii_queue_desc = Some(raw);
    }
    memory
        .write_u64(args.r9, at)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

