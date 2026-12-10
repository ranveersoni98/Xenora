/// Create a root signature from a standalone RTS0 payload. The guest ABI is
/// `(device, payloadAddress, payloadBytes, ppRootSignature)`. The payload must
/// be 4-byte aligned, whole DWORDs and at most the codec's bounded 64 KiB;
/// unsupported binding forms fail explicitly instead of being ignored.
fn xenora_create_root_signature_rts0(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let address = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let length = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let out = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0
        || !writable_out(memory, out)
        || address == 0
        || !address.is_multiple_of(4)
        || !(24..=64 * 1024).contains(&length)
        || !length.is_multiple_of(4)
    {
        return Ok(invalid_arg());
    }
    let length = length as usize;
    let mut payload = vec![0u8; length];
    if memory.read_bytes(address, &mut payload).is_err() {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let root_signature = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| graphics.create_root_signature_rts0(handle, &payload),
    ) {
        Ok(root_signature) => root_signature,
        Err(error) => return Ok(binding_hresult(&error)),
    };
    if memory.write_u64(out, root_signature.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// Bind at most one descriptor heap of each type to a command list. A heap
/// handle of zero means that no heap of that type is bound.
fn xenora_set_descriptor_heaps(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let srv_heap = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let sampler_heap = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let mut heaps = Vec::with_capacity(2);
    let mut types: Vec<u32> = Vec::with_capacity(2);
    for raw in [srv_heap, sampler_heap] {
        if raw == 0 {
            continue;
        }
        let Some((handle, info)) = named_heap(state, raw, memory) else {
            return Ok(invalid_arg());
        };
        if types.contains(&info.heap_type) {
            return Ok(invalid_arg());
        }
        types.push(info.heap_type);
        heaps.push(handle);
    }
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| graphics.cmd_set_descriptor_heaps(list_handle, &heaps),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(binding_hresult(&error)),
    }
}

/// Bind a root signature to a command list.
fn xenora_set_graphics_root_signature(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let root_signature = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| {
            with_handle(
                root_signature,
                memory,
                GraphicsError::InvalidDescriptor,
                |root_signature_handle| {
                    graphics.cmd_set_graphics_root_signature(list_handle, root_signature_handle)
                },
            )
        },
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(binding_hresult(&error)),
    }
}

/// Bind the descriptor table of one root parameter to a heap slot. The
/// service computes the GPU descriptor handle, so the guest never does
/// descriptor handle arithmetic.
fn xenora_set_graphics_root_descriptor_table(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let root_parameter_index = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let heap = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let slot = args.get(3, memory).map_err(ExitReason::MemoryFault)? as u32;
    if root_parameter_index > 1 {
        return Ok(invalid_arg());
    }
    let Some((heap_handle, heap_info)) = named_heap(state, heap, memory) else {
        return Ok(invalid_arg());
    };
    if slot >= heap_info.num_descriptors {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let base = match graphics
        .gpu_descriptor_handle_for_heap_start(heap_handle)
        .ok()
        .and_then(|start| start.offset(slot))
    {
        Some(base) => base,
        None => return Ok(invalid_arg()),
    };
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| {
            graphics.cmd_set_graphics_root_descriptor_table(list_handle, root_parameter_index, base)
        },
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(binding_hresult(&error)),
    }
}

/// Bind a vertex buffer at `slot`.
fn xenora_set_vertex_buffer(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let slot = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let resource = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let offset = args.get(3, memory).map_err(ExitReason::MemoryFault)? as usize;
    let stride = args.get(4, memory).map_err(ExitReason::MemoryFault)? as usize;
    if slot != 0 || stride < MIN_VERTEX_STRIDE {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| {
            with_handle(
                resource,
                memory,
                GraphicsError::InvalidResourceHandle,
                |resource_handle| {
                    graphics.cmd_set_vertex_buffer(list_handle, resource_handle, offset, stride)
                },
            )
        },
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Bind an index buffer.
fn xenora_set_index_buffer(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let resource = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let offset = args.get(2, memory).map_err(ExitReason::MemoryFault)? as usize;
    let format = args.get(3, memory).map_err(ExitReason::MemoryFault)? as u32;
    if IndexFormat::from_dxgi(format).is_none() {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| {
            with_handle(
                resource,
                memory,
                GraphicsError::InvalidResourceHandle,
                |resource_handle| {
                    graphics.cmd_set_index_buffer(list_handle, resource_handle, offset, format)
                },
            )
        },
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Bind the colour target and the clear colour.
fn xenora_set_render_target(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let resource = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let clear = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let clear_color = [
        (clear & 0xFF) as u8,
        ((clear >> 8) & 0xFF) as u8,
        ((clear >> 16) & 0xFF) as u8,
        ((clear >> 24) & 0xFF) as u8,
    ];
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| {
            if resource == 0 {
                return graphics.cmd_set_render_targets(list_handle, None, clear_color);
            }
            with_handle(
                resource,
                memory,
                GraphicsError::InvalidResourceHandle,
                |resource_handle| {
                    graphics.cmd_set_render_targets(list_handle, Some(resource_handle), clear_color)
                },
            )
        },
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Set the viewport.
fn xenora_set_viewport(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let width = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let height = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    if !(1..=MAX_VIEWPORT_DIMENSION).contains(&width)
        || !(1..=MAX_VIEWPORT_DIMENSION).contains(&height)
    {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| graphics.cmd_set_viewport(list_handle, width as usize, height as usize),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Record a non-indexed draw.
fn xenora_draw(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let vertex_count = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let instance_count = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let start_vertex = args.get(3, memory).map_err(ExitReason::MemoryFault)? as u32;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| {
            graphics.cmd_draw_instanced(list_handle, vertex_count, instance_count, start_vertex, 0)
        },
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Record an indexed draw. `start_index_base` packs the start index in its
/// low 32 bits and a sign-extended 16-bit base vertex in its high 32 bits.
fn xenora_draw_indexed(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let index_count = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let instance_count = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let start_index_base = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    let start_index = start_index_base as u32;
    let base_vertex = i32::from(((start_index_base >> 32) as u16) as i16);
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| {
            graphics.cmd_draw_indexed_instanced(
                list_handle,
                index_count,
                instance_count,
                start_index,
                base_vertex,
                0,
            )
        },
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// End recording so the list can be executed.
fn xenora_close_command_list(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| graphics.close_command_list(list_handle),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Reset a closed or recording command list onto an allocator.
fn xenora_reset_command_list(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let list = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let allocator = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        list,
        memory,
        GraphicsError::InvalidCommandListHandle,
        |list_handle| {
            with_handle(
                allocator,
                memory,
                GraphicsError::InvalidAllocatorHandle,
                |allocator_handle| graphics.reset_command_list(list_handle, allocator_handle),
            )
        },
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Reset a command allocator once every list that uses it is closed.
fn xenora_reset_command_allocator(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let allocator = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        allocator,
        memory,
        GraphicsError::InvalidAllocatorHandle,
        |allocator_handle| graphics.reset_command_allocator(allocator_handle),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Execute a closed command list on a queue.
fn xenora_execute_command_lists(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let queue = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let list = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        queue,
        memory,
        GraphicsError::InvalidQueueHandle,
        |queue_handle| {
            with_handle(
                list,
                memory,
                GraphicsError::InvalidCommandListHandle,
                |list_handle| graphics.execute_command_list(queue_handle, list_handle, memory),
            )
        },
    );
    match result {
        Ok(_) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Copy the contents of a resource into guest memory.
fn xenora_readback_resource(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let resource = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let guest_addr = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let byte_length = args.get(2, memory).map_err(ExitReason::MemoryFault)? as usize;
    if guest_addr == 0 {
        return Ok(invalid_arg());
    }
    let graphics = lock_graphics(state)?;
    let bytes = match with_handle(
        resource,
        memory,
        GraphicsError::InvalidResourceHandle,
        |resource_handle| graphics.resource_bytes(resource_handle),
    ) {
        Ok(bytes) => bytes,
        Err(error) => return Ok(hresult(&error)),
    };
    let Some(requested) = bytes.get(..byte_length).filter(|bytes| !bytes.is_empty()) else {
        return Ok(invalid_arg());
    };
    if memory.write_bytes(guest_addr, requested).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// Write the backend, width, height and draw count of the last frame.
fn xenora_get_last_frame_info(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let out = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0 || !writable_out(memory, out) {
        return Ok(invalid_arg());
    }
    let graphics = lock_graphics(state)?;
    let presentation = match graphics.last_presentation.lock() {
        Ok(presentation) => presentation,
        Err(_) => return Ok(HResult::FAIL.guest_return()),
    };
    let backend = match presentation.backend {
        Some(GraphicsBackendId::MetalNative) => BACKEND_METAL_NATIVE,
        Some(GraphicsBackendId::SoftwareReference) | None => BACKEND_SOFTWARE_REFERENCE,
    };
    let width = u32::try_from(presentation.width).unwrap_or(u32::MAX);
    let height = u32::try_from(presentation.height).unwrap_or(u32::MAX);
    let draw_count = u32::try_from(presentation.draw_count).unwrap_or(u32::MAX);
    drop(presentation);
    let mut record = [0u8; 16];
    record[0..4].copy_from_slice(&backend.to_le_bytes());
    record[4..8].copy_from_slice(&width.to_le_bytes());
    record[8..12].copy_from_slice(&height.to_le_bytes());
    record[12..16].copy_from_slice(&draw_count.to_le_bytes());
    if memory.write_bytes(out, &record).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}
