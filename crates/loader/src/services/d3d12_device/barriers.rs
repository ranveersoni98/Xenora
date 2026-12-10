fn list_resource_barrier(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let count = a.rdx as u32 as usize;
    if count == 0 || count > 64 || a.r8 == 0 || !m.can_read(a.r8, count * 32) {
        return Err(FAULT);
    }
    #[derive(Clone, Copy)]
    enum ParsedBarrier {
        Transition {
            resource: GraphicsHandle,
            before: ResourceStates,
            after: ResourceStates,
        },
        Uav {
            resource: Option<GraphicsHandle>,
        },
    }
    let o = objects.lock().unwrap();
    let list =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?;
    let alloc =
        o.0.get(&list.parent.ok_or(FAULT)?)
            .filter(|x| x.kind == Kind::Allocator)
            .ok_or(FAULT)?;
    let device_ptr = alloc.parent.ok_or(FAULT)?;
    let device_obj =
        o.0.get(&device_ptr)
            .filter(|x| x.kind == Kind::Device)
            .ok_or(FAULT)?;
    let g = state.graphics.lock().unwrap();
    let mut parsed = Vec::with_capacity(count);
    for index in 0..count {
        let addr = a.r8.checked_add((index * 32) as u64).ok_or(FAULT)?;
        let mut raw = [0u8; 32];
        m.read_bytes(addr, &mut raw)
            .map_err(ExitReason::MemoryFault)?;
        let barrier_type = read32(&raw, 0);
        let flags = read32(&raw, 4);
        if !matches!(flags, 0..=2) {
            return Err(FAULT);
        }
        match barrier_type {
            0 => {
                let res_ptr = read64(&raw, 8);
                let subresource = read32(&raw, 16);
                let before = read32(&raw, 20);
                let after = read32(&raw, 24);
                if before == after {
                    return Err(FAULT);
                }
                let res =
                    o.0.get(&res_ptr)
                        .filter(|x| x.kind == Kind::Resource)
                        .ok_or(FAULT)?;
                if res.parent != Some(device_ptr)
                    && g.resource_device(res.handle) != Ok(device_obj.handle)
                {
                    return Err(FAULT);
                }
                if subresource != u32::MAX && subresource != 0 {
                    // Subresource 0 and ALL_SUBRESOURCES are always accepted; higher mip slices require Valid range.
                    let mips = g.resource_mip_levels(res.handle).map_err(|_| FAULT)?;
                    if subresource >= mips {
                        return Err(FAULT);
                    }
                }
                parsed.push(ParsedBarrier::Transition {
                    resource: res.handle,
                    before: ResourceStates(before),
                    after: ResourceStates(after),
                });
            }
            2 => {
                let res_ptr = read64(&raw, 8);
                let resource = if res_ptr == 0 {
                    None
                } else {
                    let res =
                        o.0.get(&res_ptr)
                            .filter(|x| x.kind == Kind::Resource)
                            .ok_or(FAULT)?;
                    if res.parent != Some(device_ptr)
                        && g.resource_device(res.handle) != Ok(device_obj.handle)
                    {
                        return Err(FAULT);
                    }
                    Some(res.handle)
                };
                parsed.push(ParsedBarrier::Uav { resource });
            }
            _ => return Err(FAULT),
        }
    }
    drop(g);
    let mut g = state.graphics.lock().unwrap();
    for barrier in parsed {
        match barrier {
            ParsedBarrier::Transition {
                resource,
                before,
                after,
            } => g
                .cmd_resource_barrier(list.handle, resource, before, after)
                .map_err(|_| FAULT)?,
            ParsedBarrier::Uav { resource } => g
                .cmd_uav_barrier(list.handle, resource)
                .map_err(|_| FAULT)?,
        }
    }
    Ok(0)
}

