/// Destroy a descriptor heap and forget its guest slot inventory.
fn xenora_destroy_descriptor_heap(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let raw = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let Some((heap, _)) = named_heap(state, raw, memory) else {
        return Ok(invalid_arg());
    };
    let mut graphics = lock_graphics(state)?;
    match graphics.destroy_descriptor_heap(heap) {
        Ok(()) => {
            forget_heap(state, heap);
            Ok(ok())
        }
        Err(error) => Ok(hresult(&error)),
    }
}

/// Destroy a root signature.
fn xenora_destroy_root_signature(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let root_signature = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        root_signature,
        memory,
        GraphicsError::InvalidDescriptor,
        |signature_handle| graphics.destroy_root_signature(signature_handle),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Destroy a resource.
fn xenora_destroy_resource(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let resource = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        resource,
        memory,
        GraphicsError::InvalidResourceHandle,
        |resource_handle| graphics.destroy_resource(resource_handle),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Destroy a command list.
fn xenora_destroy_command_list(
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
        |list_handle| graphics.destroy_command_list(list_handle),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Destroy a command allocator.
fn xenora_destroy_command_allocator(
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
        |allocator_handle| graphics.destroy_command_allocator(allocator_handle),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Destroy a command queue.
fn xenora_destroy_command_queue(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let queue = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        queue,
        memory,
        GraphicsError::InvalidQueueHandle,
        |queue_handle| graphics.destroy_command_queue(queue_handle),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Destroy a device.
fn xenora_destroy_device(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |device_handle| graphics.destroy_device(device_handle),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}
