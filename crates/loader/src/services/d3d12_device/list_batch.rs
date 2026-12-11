fn list_batch3_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().unwrap();
    let list_handle =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?
            .handle;
    let device = list_device(&o, a.rcx).ok_or(FAULT)?;
    match name {
        "ListCopyTextureRegion" | "ListCopyTextureRegionX" => {
            // Console X variant (slots 85 newer / 83 older): desktop
            // arguments plus trailing copy-flags word(s) on the stack.
            // This handler reads only the base arguments (stack args
            // 4..=6); trailing X words are ignored, so a guest X call
            // whose base shape differs still fails closed below.
            if name == "ListCopyTextureRegionX" {
                eprintln!("[copyx] slot=85/86 delegated to base copy name={name}");
            }
            let dst_x = a.r8 as u32;
            let dst_y = a.r9 as u32;
            let dst_z = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
            let src_loc = a.get(5, m).map_err(ExitReason::MemoryFault)?;
            let src_box = a.get(6, m).map_err(ExitReason::MemoryFault)?;
            if a.rdx == 0 || src_loc == 0 || dst_x != 0 || dst_y != 0 || dst_z != 0 || src_box != 0
            {
                return Err(FAULT);
            }
            let mut dst_raw = [0u8; 48];
            let mut src_raw = [0u8; 48];
            m.read_bytes(a.rdx, &mut dst_raw)
                .map_err(ExitReason::MemoryFault)?;
            m.read_bytes(src_loc, &mut src_raw)
                .map_err(ExitReason::MemoryFault)?;
            if read32(&dst_raw, 8) != 0 || read32(&src_raw, 8) != 1 {
                return Err(FAULT);
            }
            let dst_ptr = read64(&dst_raw, 0);
            let dst_mip = read32(&dst_raw, 16);
            let src_ptr = read64(&src_raw, 0);
            let src_offset = read64(&src_raw, 16);
            let row_pitch = read32(&src_raw, 40);
            let dst_res =
                o.0.get(&dst_ptr)
                    .filter(|x| x.kind == Kind::Resource)
                    .ok_or(FAULT)?;
            let src_res =
                o.0.get(&src_ptr)
                    .filter(|x| x.kind == Kind::Resource)
                    .ok_or(FAULT)?;
            if dst_res
                .resource
                .as_ref()
                .is_none_or(|r| r.device_ptr != device)
                || src_res
                    .resource
                    .as_ref()
                    .is_none_or(|r| r.device_ptr != device)
            {
                return Err(FAULT);
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_copy_buffer_to_texture_mip(
                    list_handle,
                    dst_res.handle,
                    dst_mip,
                    src_res.handle,
                    src_offset,
                    row_pitch,
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListCopyResource" | "ListCopyResourceX" => {
            // Console X variant (slots 86 newer / 84 older): desktop
            // arguments plus a trailing copy-flags word on the stack,
            // ignored here (only rcx/rdx/r8 are read).
            if name == "ListCopyResourceX" {
                eprintln!("[copyx] slot=85/86 delegated to base copy name={name}");
            }
            let dst_res =
                o.0.get(&a.rdx)
                    .filter(|x| x.kind == Kind::Resource)
                    .ok_or(FAULT)?;
            let src_res =
                o.0.get(&a.r8)
                    .filter(|x| x.kind == Kind::Resource)
                    .ok_or(FAULT)?;
            if dst_res
                .resource
                .as_ref()
                .is_none_or(|r| r.device_ptr != device)
                || src_res
                    .resource
                    .as_ref()
                    .is_none_or(|r| r.device_ptr != device)
            {
                return Err(FAULT);
            }
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v27_cmd_copy_resource(list_handle, dst_res.handle, src_res.handle)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetDescriptorHeaps" => {
            let count = a.rdx as u32 as usize;
            if count > 2 || (count > 0 && (a.r8 == 0 || !m.can_read(a.r8, count * 8))) {
                return Err(FAULT);
            }
            let mut heaps = Vec::with_capacity(count);
            for i in 0..count {
                let ptr = m
                    .read_u64(a.r8 + i as u64 * 8)
                    .map_err(ExitReason::MemoryFault)?;
                let hp =
                    o.0.get(&ptr)
                        .filter(|x| x.kind == Kind::ViewHeap && x.parent == Some(device))
                        .ok_or(FAULT)?;
                heaps.push(hp.handle);
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_descriptor_heaps(list_handle, &heaps)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootTable" => {
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_descriptor_table(
                    list_handle,
                    a.rdx as u32,
                    GpuDescriptorHandle(a.r8),
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootConstant" => {
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_32bit_constants(
                    list_handle,
                    a.rdx as u32,
                    a.r9 as u32,
                    &[a.r8 as u32],
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootConstants" => {
            let num = a.r8 as u32 as usize;
            let dest_off = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
            if num == 0 || num > 64 || a.r9 == 0 || !m.can_read(a.r9, num * 4) {
                return Err(FAULT);
            }
            let mut vals = Vec::with_capacity(num);
            for i in 0..num {
                vals.push(
                    m.read_u32(a.r9 + i as u64 * 4)
                        .map_err(ExitReason::MemoryFault)?,
                );
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_32bit_constants(list_handle, a.rdx as u32, dest_off, &vals)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootCbv" => {
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_constant_buffer_view(list_handle, a.rdx as u32, a.r8)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootSrv" => {
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_shader_resource_view(list_handle, a.rdx as u32, a.r8)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetIndexBuffer" => {
            if a.rdx == 0 {
                // Measured guest shape (2026-12-10 run): the bind-state
                // sequence sets pipeline and root signature, then calls
                // this slot with a null view (rdx=0). A null view clears
                // the index binding: record the clear so a previously
                // bound index buffer cannot be used by a later indexed
                // draw without an explicit rebind (fail-closed).
                eprintln!(
                    "[PHOENIX-V36.9-IBNULL] list={:#x} null index view recorded as clear",
                    a.rcx
                );
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .cmd_clear_index_buffer(list_handle)
                    .map_err(|_| FAULT)?;
                return Ok(0);
            }
            let mut raw = [0u8; 16];
            m.read_bytes(a.rdx, &mut raw)
                .map_err(ExitReason::MemoryFault)?;
            let va = read64(&raw, 0);
            let size = read32(&raw, 8) as usize;
            let format = read32(&raw, 12);
            let (res_handle, offset) = resolve_upload_buffer(&o, device, va, size).ok_or(FAULT)?;
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_index_buffer(list_handle, res_handle, offset, format)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListDrawIndexed" => {
            let start_instance = a.get(5, m).map_err(ExitReason::MemoryFault)? as u32;
            let base_vertex = a.get(4, m).map_err(ExitReason::MemoryFault)? as i32;
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_draw_indexed_instanced(
                    list_handle,
                    a.rdx as u32,
                    a.r8 as u32,
                    a.r9 as u32,
                    base_vertex,
                    start_instance,
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        _ => Err(FAULT),
    }
}

