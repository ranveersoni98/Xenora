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
            let dst_type = read32(&dst_raw, 8);
            let src_type = read32(&src_raw, 8);
            // Type 0 names a texture subresource, type 1 a placed
            // footprint in a buffer. Texture->buffer (destination type 1)
            // keeps failing closed: reading texels back into the title's
            // buffer needs a deferred guest-memory write this recorder
            // does not have, so it must not be silently dropped.
            if dst_type != 0 || (src_type != 0 && src_type != 1) {
                return Err(FAULT);
            }
            let dst_ptr = read64(&dst_raw, 0);
            let dst_mip = read32(&dst_raw, 16);
            let src_ptr = read64(&src_raw, 0);
            let src_offset = read64(&src_raw, 16);
            let src_subresource = read32(&src_raw, 16);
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
            if src_type == 0 {
                // Texture->texture: admit only the whole-resource shape
                // (origin corner and no source box, checked above, and
                // subresource 0 on both sides) and record it through the
                // CopyResource path. That recorder re-checks two distinct
                // same-device Texture2D resources of equal size and format
                // (single-subresource RGBA8, neither swizzled, destination
                // not guest-backed) and its executor re-checks the
                // COPY_DEST / COPY_SOURCE states after barriers, reading a
                // guest-backed source from guest memory. Every slice
                // (offset, box, mip or array subresource), read-back,
                // swizzled, multi-mip or non-RGBA8 shape fails closed here
                // or in that recorder rather than copying the wrong bytes.
                if dst_mip != 0
                    || src_subresource != 0
                    || dst_res
                        .resource
                        .as_ref()
                        .is_none_or(|r| r.dimension != ResourceDimension::Texture2D)
                    || src_res
                        .resource
                        .as_ref()
                        .is_none_or(|r| r.dimension != ResourceDimension::Texture2D)
                {
                    return Err(FAULT);
                }
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v27_cmd_copy_resource(list_handle, dst_res.handle, src_res.handle)
                    .map_err(|_| FAULT)?;
                return Ok(0);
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
                // Sampled like PHOENIX-V36.3-TOKEN in queues.rs: the guest
                // binds a null index view per list/frame, so log the
                // first handful and every thousandth only.
                static IBNULL_SEQ: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let seq = IBNULL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if seq <= 20 || seq % 1000 == 0 {
                    eprintln!(
                        "[PHOENIX-V36.9-IBNULL] list={:#x} null index view recorded as clear",
                        a.rcx
                    );
                }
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
            let list = o.0.get(&a.rcx).ok_or(FAULT)?;
            // Triangle-strip draws record with their raw index count;
            // the recorded `SetPrimitiveTopology` state expands them
            // at staging. Counted below, after the suppression check
            // decides this draw is recorded at all.
            let strip_topology = dxil_list_is_strip_topology(a.rcx);
            // Same rectangle classification as `ListDxilDraw` (dxil.rs):
            // counts follow the list's most recent topology, routing and
            // the drop line below are unchanged.
            let rect_topology = dxil_list_is_rect_topology(a.rcx);
            if rect_topology {
                dxil_rect_count(&DXIL_RECT_DRAWS_ATTEMPTED, "indexed-draw-attempted", a.rcx);
            }
            if list.dxil_suppressed || list.multi_target {
                if rect_topology {
                    dxil_rect_count(
                        &DXIL_RECT_DRAWS_DROPPED,
                        "indexed-draw-dropped-suppressed",
                        a.rcx,
                    );
                }
                static FIRST_DROP: std::sync::Once = std::sync::Once::new();
                FIRST_DROP.call_once(|| {
                    eprintln!(
                        "[PHOENIX-LIST-DRAW-DROP] indexed=true stage=record list={list_handle:?} indices={} instances={} pipeline_suppressed={} target_suppressed={}",
                        a.rdx as u32, a.r8 as u32, list.dxil_suppressed, list.multi_target
                    );
                });
                return Ok(0);
            }
            if strip_topology {
                dxil_strip_draw_recorded(
                    a.rcx,
                    true,
                    u32::try_from(a.rdx).unwrap_or(u32::MAX),
                );
            }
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
            if rect_topology {
                dxil_rect_count(&DXIL_RECT_DRAWS_RECORDED, "indexed-draw-recorded", a.rcx);
            }
            Ok(0)
        }
        _ => Err(FAULT),
    }
}

#[cfg(test)]
mod copy_texture_region_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    const STACK: u64 = 0x8000;
    const DST_LOC: u64 = 0x9000;
    const SRC_LOC: u64 = 0x9030;
    const SRC_GUEST: u64 = 0x2_0000;
    const DST_GUEST: u64 = 0x2_1000;
    const PATTERN: [u8; 16] = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
    ];

    struct Fixture {
        state: Arc<ServicesState>,
        objects: Mutex<Objects>,
        memory: GuestMemory,
        list_ptr: u64,
        list_handle: GraphicsHandle,
        queue: GraphicsHandle,
        dst_ptr: u64,
        src_ptr: u64,
        dst_handle: GraphicsHandle,
    }

    fn write_loc(memory: &mut GuestMemory, at: u64, resource: u64, kind: u32, sub: u64) {
        let mut raw = [0u8; 48];
        raw[0..8].copy_from_slice(&resource.to_le_bytes());
        raw[8..12].copy_from_slice(&kind.to_le_bytes());
        raw[16..24].copy_from_slice(&sub.to_le_bytes());
        memory.write_bytes(at, &raw).unwrap();
    }

    fn fixture(
        src_guest: Option<u64>,
        dst_guest: Option<u64>,
        src_width: u64,
    ) -> Fixture {
        let state = Arc::new(ServicesState::new(Arc::new(
            super::super::MockClock::new(0),
        )));
        let mut memory = GuestMemory::new();
        for at in [STACK, DST_LOC, SRC_GUEST, DST_GUEST] {
            memory
                .map_region(at, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(SRC_GUEST, &PATTERN).unwrap();
        let (device, alloc_handle, list_handle, queue, src_handle, dst_handle) = {
            let mut g = state.graphics.lock().unwrap();
            let device = g.create_device().unwrap();
            let alloc = g
                .create_command_allocator(device, CommandListType::Direct)
                .unwrap();
            let list = g
                .create_command_list(device, alloc, CommandListType::Direct)
                .unwrap();
            let queue = g
                .create_command_queue(device, CommandListType::Direct)
                .unwrap();
            let src = g
                .create_committed_resource(
                    device,
                    ResourceDesc {
                        dimension: ResourceDimension::Texture2D,
                        width: src_width,
                        height: 2,
                        depth_or_array_size: 1,
                        mip_levels: 1,
                        format_rgba8: true,
                    },
                    ResourceStates::COPY_SOURCE,
                    src_guest,
                )
                .unwrap();
            let dst = g
                .create_committed_resource(
                    device,
                    ResourceDesc {
                        dimension: ResourceDimension::Texture2D,
                        width: 2,
                        height: 2,
                        depth_or_array_size: 1,
                        mip_levels: 1,
                        format_rgba8: true,
                    },
                    ResourceStates::COPY_DEST,
                    dst_guest,
                )
                .unwrap();
            (device, alloc, list, queue, src, dst)
        };
        let mut objects = Objects::default();
        let dev_ptr = allocate(&mut memory, &mut objects, Kind::Device, device, None, &[0u64; 3])
            .unwrap()
            .unwrap();
        let alloc_ptr = allocate(
            &mut memory,
            &mut objects,
            Kind::Allocator,
            alloc_handle,
            Some(dev_ptr),
            &[0u64; 3],
        )
        .unwrap()
        .unwrap();
        let list_ptr = allocate(
            &mut memory,
            &mut objects,
            Kind::List,
            list_handle,
            Some(alloc_ptr),
            &[0u64; 3],
        )
        .unwrap()
        .unwrap();
        let mut make_resource = |objects: &mut Objects,
                             handle: GraphicsHandle,
                             width: u64,
                             state: ResourceStates|
         -> u64 {
            let ptr = allocate(
                &mut memory,
                objects,
                Kind::Resource,
                handle,
                Some(dev_ptr),
                &[0u64; 3],
            )
            .unwrap()
            .unwrap();
            objects.0.get_mut(&ptr).unwrap().resource = Some(ResourceInfo {
                bytes: (width * 2 * 4) as usize,
                upload: None,
                dimension: ResourceDimension::Texture2D,
                width,
                height: 2,
                mip_levels: 1,
                format: 28,
                initial_state: state.0,
                flags: 0,
                device_ptr: dev_ptr,
                maps: 0,
            });
            ptr
        };
        let src_ptr = make_resource(&mut objects, src_handle, src_width, ResourceStates::COPY_SOURCE);
        let dst_ptr = make_resource(&mut objects, dst_handle, 2, ResourceStates::COPY_DEST);
        write_loc(&mut memory, DST_LOC, dst_ptr, 0, 0);
        write_loc(&mut memory, SRC_LOC, src_ptr, 0, 0);
        Fixture {
            state,
            objects: Mutex::new(objects),
            memory,
            list_ptr,
            list_handle,
            queue,
            dst_ptr,
            src_ptr,
            dst_handle,
        }
    }

    fn call(f: &mut Fixture, name: &str, dst_x: u64, src_box: u64) -> Result<u64, ExitReason> {
        f.memory.write_u64(STACK + 40, 0).unwrap();
        f.memory.write_u64(STACK + 48, SRC_LOC).unwrap();
        f.memory.write_u64(STACK + 56, src_box).unwrap();
        let args = Win64Args {
            rcx: f.list_ptr,
            rdx: DST_LOC,
            r8: dst_x,
            r9: 0,
            rsp: STACK,
        };
        list_batch3_method(name, &f.state, &f.objects, &args, &f.memory)
    }

    fn execute_and_check_dst(f: &Fixture) {
        {
            let mut g = f.state.graphics.lock().unwrap();
            g.close_command_list(f.list_handle).unwrap();
            g.execute_command_list(f.queue, f.list_handle, &f.memory)
                .unwrap();
        }
        let g = f.state.graphics.lock().unwrap();
        assert_eq!(g.resource_bytes(f.dst_handle).unwrap(), &PATTERN[..]);
    }

    #[test]
    fn copy_texture_region_texture_to_texture_guest_backed_source() {
        for name in ["ListCopyTextureRegion", "ListCopyTextureRegionX"] {
            let mut f = fixture(Some(SRC_GUEST), None, 2);
            assert_eq!(call(&mut f, name, 0, 0).unwrap(), 0, "{name}");
            execute_and_check_dst(&f);
        }
    }

    #[test]
    fn copy_texture_region_texture_rejects_nonwhole_shapes() {
        let mut f = fixture(Some(SRC_GUEST), None, 2);
        // A destination corner other than the origin is a slice.
        assert!(call(&mut f, "ListCopyTextureRegion", 1, 0).is_err());
        // A source box would make it a region copy, not a whole copy.
        assert!(call(&mut f, "ListCopyTextureRegion", 0, DST_LOC).is_err());
        // A nonzero source subresource is not the whole texture.
        write_loc(&mut f.memory, SRC_LOC, f.src_ptr, 0, 1);
        assert!(call(&mut f, "ListCopyTextureRegion", 0, 0).is_err());
        write_loc(&mut f.memory, SRC_LOC, f.src_ptr, 0, 0);
        // Texture->buffer read-back is not recorded by this handler.
        write_loc(&mut f.memory, DST_LOC, f.dst_ptr, 1, 0);
        assert!(call(&mut f, "ListCopyTextureRegion", 0, 0).is_err());
        write_loc(&mut f.memory, DST_LOC, f.dst_ptr, 0, 0);
        // Copying a resource onto itself is rejected by the recorder.
        write_loc(&mut f.memory, SRC_LOC, f.dst_ptr, 0, 0);
        assert!(call(&mut f, "ListCopyTextureRegion", 0, 0).is_err());
        write_loc(&mut f.memory, SRC_LOC, f.src_ptr, 0, 0);
        // None of the failures above recorded a command: the whole-texture
        // shape still records and executes on the same list.
        assert_eq!(call(&mut f, "ListCopyTextureRegion", 0, 0).unwrap(), 0);
        execute_and_check_dst(&f);
    }

    #[test]
    fn copy_texture_region_texture_rejects_guest_destination_and_mismatch() {
        // The CopyResource executor does not write guest memory for a
        // texture destination, so a guest-backed destination fails closed.
        let mut f = fixture(Some(SRC_GUEST), Some(DST_GUEST), 2);
        assert!(call(&mut f, "ListCopyTextureRegion", 0, 0).is_err());
        // Differing extents are a CopyResource mismatch, not a clipped copy.
        let mut f = fixture(Some(SRC_GUEST), None, 4);
        assert!(call(&mut f, "ListCopyTextureRegion", 0, 0).is_err());
    }
}

