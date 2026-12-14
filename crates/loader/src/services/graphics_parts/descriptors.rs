/// Create a shader-visible descriptor heap of `numDescriptors` descriptors.
fn xenora_create_descriptor_heap(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let heap_type = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let num_descriptors = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let out = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0
        || !writable_out(memory, out)
        || !matches!(heap_type, HEAP_TYPE_CBV_SRV_UAV | HEAP_TYPE_SAMPLER)
    {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let mut creator = None;
    let heap = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| {
            creator = Some(handle.to_u64());
            graphics.create_descriptor_heap(handle, heap_type, num_descriptors, true)
        },
    ) {
        Ok(heap) => heap,
        Err(error) => return Ok(binding_hresult(&error)),
    };
    if memory.write_u64(out, heap.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    remember_heap(
        state,
        heap,
        GuestHeap {
            heap_type,
            num_descriptors,
            device: creator.unwrap_or(0),
        },
    );
    Ok(ok())
}

/// Copy a contiguous range of descriptors between two guest heaps.
fn xenora_copy_descriptors(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let dst_heap = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let dst_slot = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let src_heap = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let src_slot = args.get(3, memory).map_err(ExitReason::MemoryFault)? as u32;
    let count = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32;
    let Some((dst_handle, dst_info)) = named_heap(state, dst_heap, memory) else {
        return Ok(invalid_arg());
    };
    let Some((src_handle, src_info)) = named_heap(state, src_heap, memory) else {
        return Ok(invalid_arg());
    };
    if dst_info.heap_type != src_info.heap_type
        || dst_info.device != src_info.device
        || dst_slot
            .checked_add(count)
            .is_none_or(|end| end > dst_info.num_descriptors)
        || src_slot
            .checked_add(count)
            .is_none_or(|end| end > src_info.num_descriptors)
    {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    match graphics.copy_descriptors(dst_handle, dst_slot, src_handle, src_slot, count) {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(binding_hresult(&error)),
    }
}

/// Copy descriptors within one heap, the `CopyDescriptorsSimple` shape.
fn xenora_copy_descriptors_simple(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let heap = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let dst_slot = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let src_slot = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let count = args.get(3, memory).map_err(ExitReason::MemoryFault)? as u32;
    let Some((heap_handle, info)) = named_heap(state, heap, memory) else {
        return Ok(invalid_arg());
    };
    if dst_slot
        .checked_add(count)
        .is_none_or(|end| end > info.num_descriptors)
        || src_slot
            .checked_add(count)
            .is_none_or(|end| end > info.num_descriptors)
    {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    match graphics.copy_descriptors_simple(heap_handle, dst_slot, src_slot, count) {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(binding_hresult(&error)),
    }
}

/// Write the increment size for a `D3D12_DESCRIPTOR_HEAP_TYPE` to `pOut`.
fn xenora_get_descriptor_handle_increment_size(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let heap_type = args.get(0, memory).map_err(ExitReason::MemoryFault)? as u32;
    let out = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0 || !memory.check_write(out, 4).is_ok() {
        return Ok(invalid_arg());
    }
    let graphics = lock_graphics(state)?;
    let increment = match graphics.descriptor_handle_increment_size(heap_type) {
        Ok(increment) => increment,
        Err(error) => return Ok(binding_hresult(&error)),
    };
    if memory.write_u32(out, increment).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// Write a shader resource view into slot `slot` of a view heap of `device`.
fn write_shader_resource_view(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    (device, heap, slot, resource): (u64, u64, u32, u64),
    desc: ShaderResourceViewDesc,
) -> Result<u64, ExitReason> {
    let Some((heap_handle, heap_info)) = named_heap(state, heap, memory) else {
        return Ok(invalid_arg());
    };
    if heap_info.heap_type != HEAP_TYPE_CBV_SRV_UAV
        || slot >= heap_info.num_descriptors
        || !handle_candidates(device, memory).contains(&heap_info.device)
    {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let dest = match graphics
        .cpu_descriptor_handle_for_heap_start(heap_handle)
        .ok()
        .and_then(|start| start.offset(slot))
    {
        Some(dest) => dest,
        None => return Ok(invalid_arg()),
    };
    let result = with_handle(
        resource,
        memory,
        GraphicsError::InvalidResourceHandle,
        |resource_handle| graphics.create_shader_resource_view(resource_handle, &desc, dest),
    );
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(binding_hresult(&error)),
    }
}

/// Write a shader resource view over a texture into a heap slot.
fn xenora_create_shader_resource_view(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let heap = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let slot = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let resource = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    let format = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32;
    if !guest_sampled_texture_format(format) {
        return Ok(invalid_arg());
    }
    let desc = ShaderResourceViewDesc {
        format,
        view_dimension: SrvDimension::Texture2D,
        most_detailed_mip: 0,
        mip_levels: 1,
    };
    write_shader_resource_view(state, memory, (device, heap, slot, resource), desc)
}

/// `D3D12_SRV_DIMENSION_TEXTURE2D`.
const D3D12_SRV_DIMENSION_TEXTURE2D: u32 = 4;
/// `D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING`.
const DEFAULT_COMPONENT_MAPPING: u32 = 0x1688;

/// A `Texture2D` view from a 40-byte Win64
/// `D3D12_SHADER_RESOURCE_VIEW_DESC`: default component mapping, plane zero and
/// no LOD clamp.
fn guest_view_desc(bytes: &[u8; 40]) -> Option<ShaderResourceViewDesc> {
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default());
    let supported = guest_sampled_texture_format(word(0))
        && word(4) == D3D12_SRV_DIMENSION_TEXTURE2D
        && word(8) == DEFAULT_COMPONENT_MAPPING
        && word(24) == 0
        && f32::from_bits(word(28)) == 0.0;
    supported.then(|| ShaderResourceViewDesc {
        format: word(0),
        view_dimension: SrvDimension::Texture2D,
        most_detailed_mip: word(16),
        mip_levels: word(20),
    })
}

/// Write a shader resource view with an explicit mip range from a guest
/// description.
fn xenora_create_shader_resource_view_from_desc(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let heap = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let slot = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let resource = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    let address = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
    let mut bytes = [0; 40];
    if !address.is_multiple_of(8) || memory.read_bytes(address, &mut bytes).is_err() {
        return Ok(invalid_arg());
    }
    let Some(desc) = guest_view_desc(&bytes) else {
        return Ok(invalid_arg());
    };
    write_shader_resource_view(state, memory, (device, heap, slot, resource), desc)
}

/// Write a sampler into a heap slot.
fn xenora_create_sampler(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let heap = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let slot = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let filter = args.get(3, memory).map_err(ExitReason::MemoryFault)? as u32;
    let address_u = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32;
    let address_v = args.get(5, memory).map_err(ExitReason::MemoryFault)? as u32;
    let address_w = args.get(6, memory).map_err(ExitReason::MemoryFault)? as u32;
    if filter != D3D12_FILTER_MIN_MAG_MIP_POINT {
        return Ok(invalid_arg());
    }
    let (Some(address_u), Some(address_v), Some(D3D12_TEXTURE_ADDRESS_MODE_CLAMP)) = (
        guest_address_mode(address_u),
        guest_address_mode(address_v),
        guest_address_mode(address_w),
    ) else {
        return Ok(invalid_arg());
    };
    let desc = SamplerDesc {
        filter,
        address_u,
        address_v,
        address_w: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        mip_lod_bias: 0.0,
        min_lod: 0.0,
        max_lod: f32::MAX,
        // The guest ABI passes the sampler fields as separate arguments and
        // carries no border colour. None of the accepted modes uses one.
        border_color: [0.0; 4],
        max_aniso_ratio_log2: 0,
    };
    write_guest_sampler(state, memory, device, heap, slot, desc)
}

/// Synthetic descriptor entry point. Unlike the legacy scalar arguments,
/// address fields use D3D12 values directly (1 means WRAP, not CLAMP).
fn xenora_create_sampler_from_desc(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let heap = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let slot = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let address = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    let mut bytes = [0u8; 52];
    if address == 0 || !address.is_multiple_of(4) || memory.read_bytes(address, &mut bytes).is_err()
    {
        return Ok(invalid_arg());
    }
    // D3D12_SAMPLER_DESC is thirteen little-endian DWORDs in the Win64 ABI.
    let words: [u32; 13] =
        std::array::from_fn(|i| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()));
    let [
        filter,
        address_u,
        address_v,
        address_w,
        bias,
        anisotropy,
        comparison,
        r,
        g,
        b,
        a,
        min,
        max,
    ] = words;
    if address_w != D3D12_TEXTURE_ADDRESS_MODE_CLAMP
        || anisotropy != 1
        || comparison != 1
        || !f32::from_bits(max).is_finite()
    {
        return Ok(invalid_arg());
    }
    let desc = SamplerDesc {
        filter,
        address_u,
        address_v,
        address_w,
        mip_lod_bias: f32::from_bits(bias),
        min_lod: f32::from_bits(min),
        max_lod: f32::from_bits(max),
        border_color: [r, g, b, a].map(f32::from_bits),
        max_aniso_ratio_log2: 0,
    };
    write_guest_sampler(state, memory, device, heap, slot, desc)
}

fn write_guest_sampler(
    state: &Arc<ServicesState>,
    memory: &GuestMemory,
    device: u64,
    heap: u64,
    slot: u32,
    desc: SamplerDesc,
) -> Result<u64, ExitReason> {
    let Some((heap_handle, heap_info)) = named_heap(state, heap, memory) else {
        return Ok(invalid_arg());
    };
    if heap_info.heap_type != HEAP_TYPE_SAMPLER
        || slot >= heap_info.num_descriptors
        || !handle_candidates(device, memory).contains(&heap_info.device)
    {
        return Ok(invalid_arg());
    }
    let mut graphics = lock_graphics(state)?;
    let dest = match graphics
        .cpu_descriptor_handle_for_heap_start(heap_handle)
        .ok()
        .and_then(|start| start.offset(slot))
    {
        Some(dest) => dest,
        None => return Ok(invalid_arg()),
    };
    let result = graphics.create_sampler(&desc, dest);
    match result {
        Ok(()) => Ok(ok()),
        Err(error) => Ok(binding_hresult(&error)),
    }
}

/// Create a root signature with one shader resource view table and one
/// sampler table, at the root parameter indices the guest names.
fn xenora_create_root_signature(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let srv_parameter = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let sampler_parameter = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let out = args.get(3, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0
        || !writable_out(memory, out)
        || srv_parameter == sampler_parameter
        || srv_parameter > 1
        || sampler_parameter > 1
    {
        return Ok(invalid_arg());
    }
    let table = |range_type| RootParameter::DescriptorTable {
        ranges: vec![DescriptorRange {
            range_type,
            num_descriptors: 1,
            base_shader_register: 0,
            register_space: 0,
            offset_in_descriptors_from_table_start: 0,
        }],
        visibility: ShaderVisibility::Pixel,
    };
    let mut parameters = Vec::with_capacity(2);
    for index in 0..2u32 {
        let range_type = if index == srv_parameter {
            DescriptorRangeType::Srv
        } else {
            DescriptorRangeType::Sampler
        };
        parameters.push(table(range_type));
    }
    let desc = RootSignatureDesc {
        parameters,
        static_sampler_count: 0,
    };
    let mut graphics = lock_graphics(state)?;
    let root_signature = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| graphics.create_root_signature(handle, &desc),
    ) {
        Ok(root_signature) => root_signature,
        Err(error) => return Ok(binding_hresult(&error)),
    };
    if memory.write_u64(out, root_signature.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}
