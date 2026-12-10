/// Create a device and write its handle to `*ppDevice`.
fn xenora_create_device(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let out = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0 || !writable_out(memory, out) {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let device = match graphics.create_device() {
        Ok(device) => device,
        Err(error) => return Ok(hresult(&error)),
    };
    if memory.write_u64(out, device.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// Create a command queue for a device.
fn xenora_create_command_queue(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let list_type = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let out = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    if list_type != 0 || out == 0 || !writable_out(memory, out) {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let queue = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| graphics.create_command_queue(handle, CommandListType::Direct),
    ) {
        Ok(queue) => queue,
        Err(error) => return Ok(hresult(&error)),
    };
    if memory.write_u64(out, queue.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// Create a timeline fence at a guest-supplied initial value.
fn xenora_create_fence(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let initial = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let out = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0 || !writable_out(memory, out) {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let fence = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| graphics.create_fence(handle, initial),
    ) {
        Ok(fence) => fence,
        Err(error) => return Ok(binding_hresult(&error)),
    };
    if memory.write_u64(out, fence.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// Apply a queue operation with the same device and handle checks for waits and signals.
fn queue_fence(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &GuestMemory,
    operation: fn(
        &mut GraphicsContext,
        GraphicsHandle,
        GraphicsHandle,
        u64,
    ) -> Result<(), GraphicsError>,
) -> Result<u64, ExitReason> {
    let queue = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let fence = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let value = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        queue,
        memory,
        GraphicsError::InvalidQueueHandle,
        |queue_handle| {
            with_handle(
                fence,
                memory,
                GraphicsError::InvalidFenceHandle,
                |fence_handle| operation(&mut graphics, queue_handle, fence_handle, value),
            )
        },
    );
    Ok(result.map_or_else(|error| binding_hresult(&error), |()| ok()))
}

fn xenora_queue_wait(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    queue_fence(state, args, memory, GraphicsContext::queue_wait)
}

fn xenora_queue_signal(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // The signal follows the queue's pending frame submissions.
    let queue = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    {
        let mut graphics = lock_graphics(state)?;
        for candidate in handle_candidates(queue, memory) {
            let queue = GraphicsHandle::from_u64(candidate);
            if graphics.frame_drain_queue(queue, memory).is_err() {
                return Ok(HResult::FAIL.guest_return());
            }
        }
    }
    queue_fence(state, args, memory, GraphicsContext::queue_signal)
}

/// Write the completed fence value to `*pValue`.
fn xenora_get_fence_completed_value(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let fence = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let out = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0 || !writable_out(memory, out) {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    // Completed frame submissions signal their fences when observed.
    if graphics.frame_poll(memory).is_err() {
        return Ok(HResult::FAIL.guest_return());
    }
    let value = match with_handle(fence, memory, GraphicsError::InvalidFenceHandle, |handle| {
        graphics.fence_completed_value(handle)
    }) {
        Ok(value) => value,
        Err(error) => return Ok(binding_hresult(&error)),
    };
    if memory.write_u64(out, value).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

fn xenora_destroy_fence(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let fence = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(fence, memory, GraphicsError::InvalidFenceHandle, |handle| {
        graphics.destroy_fence(handle)
    });
    Ok(result.map_or_else(|error| binding_hresult(&error), |()| ok()))
}

/// Create a command allocator for a device.
fn xenora_create_command_allocator(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let list_type = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let out = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    if list_type != 0 || out == 0 || !writable_out(memory, out) {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let allocator = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| graphics.create_command_allocator(handle, CommandListType::Direct),
    ) {
        Ok(allocator) => allocator,
        Err(error) => return Ok(hresult(&error)),
    };
    if memory.write_u64(out, allocator.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// Create a recording command list.
fn xenora_create_command_list(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let allocator = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let list_type = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let out = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    if list_type != 0 || out == 0 || !writable_out(memory, out) {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let list = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| {
            with_handle(
                allocator,
                memory,
                GraphicsError::InvalidAllocatorHandle,
                |allocator_handle| {
                    graphics.create_command_list(handle, allocator_handle, CommandListType::Direct)
                },
            )
        },
    ) {
        Ok(list) => list,
        Err(error) => return Ok(hresult(&error)),
    };
    if memory.write_u64(out, list.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// Create a buffer whose contents are the guest bytes at `guestAddr`.
fn xenora_create_buffer(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let guest_addr = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let byte_length = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let out = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0 || !writable_out(memory, out) || guest_addr == 0 || byte_length == 0 {
        return Ok(invalid_arg());
    }
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: byte_length,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let mut graphics = lock_graphics(state)?;
    let resource = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| {
            graphics.create_committed_resource(
                handle,
                desc.clone(),
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                Some(guest_addr),
            )
        },
    ) {
        Ok(resource) => resource,
        Err(error) => return Ok(hresult(&error)),
    };
    if memory.write_u64(out, resource.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// Create an `R8G8B8A8_UNORM` two-dimensional render target.
fn xenora_create_render_target(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let width = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let height = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let out = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0 || !writable_out(memory, out) || width == 0 || height == 0 {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let resource = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| {
            graphics.create_committed_texture2d(
                handle,
                width,
                height,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                ResourceStates::RENDER_TARGET,
                None,
            )
        },
    ) {
        Ok(resource) => resource,
        Err(error) => return Ok(hresult(&error)),
    };
    if memory.write_u64(out, resource.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}
