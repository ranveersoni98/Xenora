/// Reserve a guest GPU virtual address range on a device.
fn xenora_reserve_gpu_address(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let base = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let size = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |device_handle| graphics.reserve_gpu_address(device_handle, base, size),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Map a committed resource range into an existing reservation.
fn xenora_map_gpu_address(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let base = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let size = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let resource = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    let offset = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |device_handle| {
            with_handle(
                resource,
                memory,
                GraphicsError::InvalidResourceHandle,
                |resource_handle| {
                    graphics.map_gpu_address(device_handle, base, size, resource_handle, offset)
                },
            )
        },
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Remove the resource from a reservation without releasing the range.
fn xenora_unmap_gpu_address(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let base = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |device_handle| graphics.unmap_gpu_address(device_handle, base),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Release an unmapped reservation.
fn xenora_release_gpu_address(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let base = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let mut graphics = lock_graphics(state)?;
    let result = with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |device_handle| graphics.release_gpu_address(device_handle, base),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(hresult(&error)),
    }
}

/// Translate a guest GPU virtual address to its resource and byte offset.
fn xenora_translate_gpu_address(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let address = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let len = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let out_resource = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    let out_offset = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
    if out_resource == 0
        || out_offset == 0
        || !writable_out(memory, out_resource)
        || !writable_out(memory, out_offset)
    {
        return Ok(invalid_arg());
    }
    let graphics = lock_graphics(state)?;
    let (resource, offset) = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |device_handle| graphics.translate_gpu_address(device_handle, address, len),
    ) {
        Ok(translated) => translated,
        Err(error) => return Ok(hresult(&error)),
    };
    if memory.write_u64(out_resource, resource.to_u64()).is_err()
        || memory
            .write_u64(out_offset, u64::try_from(offset).unwrap_or(u64::MAX))
            .is_err()
    {
        return Ok(invalid_arg());
    }
    Ok(ok())
}
