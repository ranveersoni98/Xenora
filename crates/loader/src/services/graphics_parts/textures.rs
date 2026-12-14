fn guest_sampled_texture_format(format: u32) -> bool {
    matches!(
        format,
        DXGI_FORMAT_R8G8B8A8_UNORM
            | DXGI_FORMAT_BC1_UNORM
            | DXGI_FORMAT_BC3_UNORM
            | DXGI_FORMAT_BC7_UNORM
    )
}

/// Create a sampled RGBA8 or BC1 texture whose tightly packed data are the
/// guest bytes at `guestAddr`. A `guestAddr` of zero creates a texture with
/// no guest backing.
fn xenora_create_texture2d(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let width = args.get(1, memory).map_err(ExitReason::MemoryFault)? as u32;
    let height = args.get(2, memory).map_err(ExitReason::MemoryFault)? as u32;
    let format = args.get(3, memory).map_err(ExitReason::MemoryFault)? as u32;
    let guest_addr = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
    let out = args.get(5, memory).map_err(ExitReason::MemoryFault)?;
    if out == 0 || !writable_out(memory, out) || !guest_sampled_texture_format(format) {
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
                format,
                ResourceStates::COMMON,
                (guest_addr != 0).then_some(guest_addr),
            )
        },
    ) {
        Ok(resource) => resource,
        Err(error) => return Ok(binding_hresult(&error)),
    };
    if memory.write_u64(out, resource.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}

/// `D3D12_RESOURCE_DIMENSION_TEXTURE2D`.
const D3D12_RESOURCE_DIMENSION_TEXTURE2D: u32 = 3;
/// `D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT`.
const DEFAULT_PLACEMENT_ALIGNMENT: u64 = 65_536;

/// The texture a guest description names: the Win64 `D3D12_RESOURCE_DESC`
/// (56 bytes) followed by Xenora's extension, the `u64` guest address of the
/// tightly packed mip chain (0 for none).
struct GuestTexture {
    width: u32,
    height: u32,
    mip_levels: u32,
    format: u32,
    backing: u64,
}

fn guest_texture_desc(bytes: &[u8; 64]) -> Option<GuestTexture> {
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default());
    let wide = |at: usize| u64::from(word(at)) | u64::from(word(at + 4)) << 32;
    let half = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let alignment = wide(8);
    let width = u32::try_from(wide(16)).ok()?;
    let supported = word(0) == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && (alignment == 0 || alignment == DEFAULT_PLACEMENT_ALIGNMENT)
        // One slice, one sample, unknown layout and no flags.
        && half(28) == 1
        && word(36) == 1
        && word(40) == 0
        && word(44) == 0
        && word(48) == 0
        && guest_sampled_texture_format(word(32));
    supported.then(|| GuestTexture {
        width,
        height: word(24),
        // Zero asks D3D12 for the full chain, which is not supported.
        mip_levels: u32::from(half(30)),
        format: word(32),
        backing: wide(56),
    })
}

/// Create a 2D texture from a guest `D3D12_RESOURCE_DESC` with up to eight
/// mip levels.
fn xenora_create_texture2d_from_desc(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let device = args.get(0, memory).map_err(ExitReason::MemoryFault)?;
    let address = args.get(1, memory).map_err(ExitReason::MemoryFault)?;
    let out = args.get(2, memory).map_err(ExitReason::MemoryFault)?;
    let mut bytes = [0; 64];
    if out == 0
        || !writable_out(memory, out)
        || !address.is_multiple_of(8)
        || memory.read_bytes(address, &mut bytes).is_err()
    {
        return Ok(invalid_arg());
    }
    let Some(texture) = guest_texture_desc(&bytes) else {
        return Ok(invalid_arg());
    };
    let mut graphics = lock_graphics(state)?;
    let resource = match with_handle(
        device,
        memory,
        GraphicsError::InvalidDeviceHandle,
        |handle| {
            graphics.create_committed_texture2d_mips(
                handle,
                texture.width,
                texture.height,
                texture.mip_levels,
                texture.format,
                ResourceStates::COMMON,
                (texture.backing != 0).then_some(texture.backing),
            )
        },
    ) {
        Ok(resource) => resource,
        Err(error) => return Ok(binding_hresult(&error)),
    };
    if memory.write_u64(out, resource.to_u64()).is_err() {
        return Ok(invalid_arg());
    }
    Ok(ok())
}
