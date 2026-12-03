// SPDX-License-Identifier: GPL-3.0-or-later

//! Win64 exports of the synthetic frame pipeline in `xenora_graphics.dll`.
//!
//! The ABI is documented in `docs/runtime/guest-frame.md`. Every export
//! returns an `HRESULT`; a bad argument never faults the guest. Handles are
//! passed by value and structures are little-endian and 4-byte aligned.

use super::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ServicesState};
use crate::cpu::ExitReason;
use crate::graphics::frame::{
    AddressMode, BackendKind, BorderColor, Command, CompareFunction, CullMode, DepthState,
    FilterMode, Footprint, Format, FrameError, HeapType, PipelineDesc, Program, SamplerDesc,
    Scissor, StencilMode, TextureDesc, ViewHeapType, Viewport,
};
use crate::graphics::{
    GraphicsContext, GraphicsError, GraphicsHandle, IndexFormat, ResourceStates,
};
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::HResult;
use std::sync::Arc;
use std::time::Duration;

const MODULE: &str = "xenora_graphics.dll";
const ERROR_OUTOFMEMORY: u32 = 14;
const ERROR_TIMEOUT: u32 = 1460;
/// `D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET`.
const ALLOW_RENDER_TARGET: u32 = 0x1;
/// `D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL`.
const ALLOW_DEPTH_STENCIL: u32 = 0x2;
/// `DXGI_FORMAT_R32_FLOAT`, the format a depth view of `D32_FLOAT` uses.
const R32_FLOAT: u32 = 41;

/// A service body: the arguments in Win64 order.
type Body = fn(&mut GraphicsContext, &[u64], &mut GuestMemory) -> Result<(), FrameError>;

fn hresult(error: &FrameError) -> u64 {
    let win32 = |code| HResult::from_win32(code).guest_return();
    match error {
        FrameError::InvalidHandle(_) | FrameError::Invalid(_) => win32(ERROR_INVALID_PARAMETER),
        FrameError::Lifetime(_) => win32(ERROR_ACCESS_DENIED),
        FrameError::OutOfMemory(_) => win32(ERROR_OUTOFMEMORY),
        FrameError::Graphics(error) => match error {
            GraphicsError::FenceTimeout { .. } => win32(ERROR_TIMEOUT),
            GraphicsError::ResourceLifetimeViolation => win32(ERROR_ACCESS_DENIED),
            GraphicsError::InvalidDeviceHandle
            | GraphicsError::InvalidQueueHandle
            | GraphicsError::InvalidFenceHandle
            | GraphicsError::Memory(_) => win32(ERROR_INVALID_PARAMETER),
            _ => HResult::FAIL.guest_return(),
        },
        FrameError::NativeRequired | FrameError::Backend(_) => HResult::FAIL.guest_return(),
    }
}

fn handle(value: u64) -> GraphicsHandle {
    GraphicsHandle::from_u64(value)
}

/// A `UINT` argument: the upper half of the register is ignored.
fn uint(value: u64) -> u32 {
    value as u32
}

fn read<const N: usize>(memory: &GuestMemory, address: u64) -> Result<[u8; N], FrameError> {
    if address == 0 || !address.is_multiple_of(4) {
        return Err(FrameError::Invalid("structure pointer"));
    }
    let mut bytes = [0; N];
    memory.read_bytes(address, &mut bytes)?;
    Ok(bytes)
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn quad(bytes: &[u8], offset: usize) -> u64 {
    u64::from(word(bytes, offset)) | u64::from(word(bytes, offset + 4)) << 32
}

fn float(bytes: &[u8], offset: usize) -> f32 {
    f32::from_bits(word(bytes, offset))
}

/// Check that an out pointer can take `len` bytes before anything happens.
fn writable(memory: &GuestMemory, address: u64, len: usize) -> Result<(), FrameError> {
    if address == 0 {
        return Err(FrameError::Invalid("output pointer"));
    }
    memory.check_write(address, len)?;
    Ok(())
}

/// Create an object and write its handle to `out`.
fn publish(
    memory: &mut GuestMemory,
    out: u64,
    create: impl FnOnce(&mut GuestMemory) -> Result<GraphicsHandle, FrameError>,
) -> Result<(), FrameError> {
    writable(memory, out, 8)?;
    let created = create(memory)?;
    memory.write_u64(out, created.to_u64())?;
    Ok(())
}

fn create_buffer(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let heap = HeapType::from_d3d12(uint(a[1])).ok_or(FrameError::Invalid("heap type"))?;
    publish(memory, a[3], |memory| {
        graphics.frame_create_buffer(handle(a[0]), heap, a[2], memory)
    })
}

/// `{u32 width, u32 height, u32 mipLevels, u32 format, u32 flags,
/// u32 initialState}`.
fn create_texture(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let bytes: [u8; 24] = read(memory, a[1])?;
    let flags = word(&bytes, 16);
    if flags & !(ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL) != 0 {
        return Err(FrameError::Invalid("resource flags"));
    }
    let desc = TextureDesc {
        width: word(&bytes, 0),
        height: word(&bytes, 4),
        mip_levels: word(&bytes, 8),
        format: Format::from_dxgi(word(&bytes, 12)).ok_or(FrameError::Invalid("format"))?,
        render_target: flags & ALLOW_RENDER_TARGET != 0,
        depth_stencil: flags & ALLOW_DEPTH_STENCIL != 0,
    };
    let state = ResourceStates(word(&bytes, 20));
    publish(memory, a[2], |_| {
        graphics.frame_create_texture(handle(a[0]), desc, state)
    })
}

fn map_resource(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    writable(memory, a[1], 8)?;
    let address = graphics.frame_map(handle(a[0]))?;
    memory.write_u64(a[1], address)?;
    Ok(())
}

fn unmap_resource(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_unmap(handle(a[0]))
}

fn destroy_resource(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_destroy_resource(handle(a[0]), memory)
}

fn write_words(memory: &mut GuestMemory, address: u64, values: &[u64]) -> Result<(), FrameError> {
    let bytes: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    writable(memory, address, bytes.len())?;
    memory.write_bytes(address, &bytes)?;
    Ok(())
}

/// Eight `u64`s: upload, readback, default-buffer and texture bytes, their
/// peak sum, the byte budget, live resources and refused creations.
fn memory_info(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let usage = graphics.frame_memory_usage();
    write_words(
        memory,
        a[0],
        &[
            usage.upload,
            usage.readback,
            usage.default_buffers,
            usage.textures,
            usage.peak,
            crate::graphics::frame::MAX_FRAME_BYTES,
            usage.resources,
            usage.rejected,
        ],
    )
}

/// Eight `u64`s: backend (0 reference, 1 Metal), submissions, render passes,
/// draws, bytes uploaded, bytes read back, pipeline cache hits and misses.
fn execution_info(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let stats = graphics.frame_execution_stats();
    let cache = graphics.frame_pipeline_cache();
    let backend = match graphics.frame_backend_kind() {
        BackendKind::SoftwareReference => 0,
        BackendKind::MetalNative => 1,
    };
    write_words(
        memory,
        a[0],
        &[
            backend,
            stats.submissions,
            stats.passes,
            stats.draws,
            stats.bytes_uploaded,
            stats.bytes_read_back,
            cache.hits,
            cache.misses,
        ],
    )
}

fn create_view_heap(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let kind = ViewHeapType::from_d3d12(uint(a[1])).ok_or(FrameError::Invalid("heap type"))?;
    publish(memory, a[3], |_| {
        graphics.frame_create_view_heap(handle(a[0]), kind, uint(a[2]))
    })
}

fn destroy_view_heap(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_destroy_view_heap(handle(a[0]))
}

fn create_constant_buffer_view(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_create_constant_buffer_view(
        handle(a[0]),
        uint(a[1]),
        handle(a[2]),
        a[3],
        uint(a[4]),
    )
}

fn create_render_target_view(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_create_render_target_view(handle(a[0]), uint(a[1]), handle(a[2]))
}

fn flag(value: u32) -> Result<bool, FrameError> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(FrameError::Invalid("boolean")),
    }
}

/// Ten `u32`s: program, render-target format (0 none), depth-stencil format
/// (0 none), depth enable, depth write, depth function, cull mode
/// (`D3D12_CULL_MODE`, 0 none), front counter-clockwise, stencil mode and a
/// zero.
fn pipeline_desc(bytes: &[u8; 40]) -> Result<PipelineDesc, FrameError> {
    let field = |index: usize| word(bytes, index * 4);
    let program = match field(0) {
        0 => Program::Color,
        1 => Program::Textured,
        2 => Program::Shadowed,
        _ => return Err(FrameError::Invalid("program")),
    };
    let format = |code: u32| match code {
        0 => Ok(None),
        code => Format::from_dxgi(code)
            .map(Some)
            .ok_or(FrameError::Invalid("target format")),
    };
    let color_format = format(field(1))?;
    let depth = match format(field(2))? {
        Some(format) => {
            let test = flag(field(3))?;
            let compare = match field(5) {
                0 if !test => CompareFunction::Always,
                code => CompareFunction::from_d3d12(code)
                    .ok_or(FrameError::Invalid("depth function"))?,
            };
            let stencil = match field(8) {
                0 => StencilMode::Disabled,
                1 => StencilMode::Replace,
                2 => StencilMode::TestEqual,
                _ => return Err(FrameError::Invalid("stencil mode")),
            };
            Some(DepthState {
                format,
                test,
                write: flag(field(4))?,
                compare,
                stencil,
            })
        }
        None if [3, 4, 5, 8].iter().all(|&index| field(index) == 0) => None,
        None => return Err(FrameError::Invalid("depth state without a depth format")),
    };
    let cull = match field(6) {
        0 | 1 => CullMode::None,
        2 => CullMode::Front,
        3 => CullMode::Back,
        _ => return Err(FrameError::Invalid("cull mode")),
    };
    if field(9) != 0 {
        return Err(FrameError::Invalid("reserved pipeline field"));
    }
    let desc = PipelineDesc {
        program,
        color_format,
        depth,
        cull,
        front_counter_clockwise: flag(field(7))?,
    };
    desc.validate()?;
    Ok(desc)
}

fn create_pipeline(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let desc = pipeline_desc(&read(memory, a[1])?)?;
    publish(memory, a[2], |_| {
        graphics.frame_create_pipeline(handle(a[0]), desc)
    })
}

fn destroy_pipeline(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_destroy_pipeline(handle(a[0]))
}

fn create_command_list(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    publish(memory, a[1], |_| {
        graphics.frame_create_command_list(handle(a[0]))
    })
}

fn close_command_list(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_close_command_list(handle(a[0]))
}

fn reset_command_list(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_reset_command_list(handle(a[0]))
}

fn destroy_command_list(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_destroy_command_list(handle(a[0]))
}

fn resource_barrier(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(
        handle(a[0]),
        Command::Barrier {
            resource: handle(a[1]),
            before: ResourceStates(uint(a[2])),
            after: ResourceStates(uint(a[3])),
        },
    )
}

fn copy_buffer_region(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(
        handle(a[0]),
        Command::CopyBufferRegion {
            dst: handle(a[1]),
            dst_offset: a[2],
            src: handle(a[3]),
            src_offset: a[4],
            len: a[5],
        },
    )
}

/// `{u64 buffer, u64 offset, u32 rowPitch, u32 mipLevel, u64 texture}`.
fn footprint(memory: &GuestMemory, address: u64) -> Result<Footprint, FrameError> {
    let bytes: [u8; 32] = read(memory, address)?;
    Ok(Footprint {
        buffer: handle(quad(&bytes, 0)),
        offset: quad(&bytes, 8),
        row_pitch: word(&bytes, 16),
        level: word(&bytes, 20),
        texture: handle(quad(&bytes, 24)),
    })
}

fn copy_buffer_to_texture(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let footprint = footprint(memory, a[1])?;
    graphics.frame_record(handle(a[0]), Command::CopyBufferToTexture(footprint))
}

/// `(list, pFootprint, pRegion)`; the region is `{u32 x, y, width, height}`.
fn copy_buffer_to_texture_region(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let footprint = footprint(memory, a[1])?;
    let region: [u8; 16] = read(memory, a[2])?;
    graphics.frame_record(
        handle(a[0]),
        Command::CopyBufferToTextureRegion {
            footprint,
            x: word(&region, 0),
            y: word(&region, 4),
            width: word(&region, 8),
            height: word(&region, 12),
        },
    )
}

/// `(heap, slot, resource, pDesc)` where the description is
/// `{u32 format, u32 mostDetailedMip, u32 mipLevels}`.
fn create_shader_resource_view(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let bytes: [u8; 12] = read(memory, a[3])?;
    let format = match word(&bytes, 0) {
        R32_FLOAT => Format::D32Float,
        code => Format::from_dxgi(code)
            .filter(|format| !format.is_depth())
            .ok_or(FrameError::Invalid("format"))?,
    };
    graphics.frame_create_shader_resource_view(
        handle(a[0]),
        uint(a[1]),
        handle(a[2]),
        format,
        word(&bytes, 4),
        word(&bytes, 8),
    )
}

/// A `D3D12_TEXTURE_ADDRESS_MODE`.
fn address_mode(code: u32) -> Result<AddressMode, FrameError> {
    Ok(match code {
        1 => AddressMode::Wrap,
        2 => AddressMode::Mirror,
        3 => AddressMode::ClampToEdge,
        4 => AddressMode::ClampToBorder,
        5 => AddressMode::MirrorOnce,
        _ => return Err(FrameError::Invalid("address mode")),
    })
}

/// Parse a 52-byte `D3D12_SAMPLER_DESC`: point or linear filters, no
/// anisotropy, comparison, reduction or LOD bias.
fn sampler_desc(bytes: &[u8; 52]) -> Result<SamplerDesc, FrameError> {
    // `D3D12_FILTER`: bit 0 mip, bit 2 magnification, bit 4 minification.
    let filter = word(bytes, 0);
    if filter & !0x15 != 0 {
        return Err(FrameError::Invalid("filter"));
    }
    let linear = |bit: u32| {
        if filter & bit == 0 {
            FilterMode::Nearest
        } else {
            FilterMode::Linear
        }
    };
    let address_u = address_mode(word(bytes, 4))?;
    let address_v = address_mode(word(bytes, 8))?;
    // A two-dimensional texture ignores W, but it must still name a mode.
    address_mode(word(bytes, 12))?;
    if float(bytes, 16) != 0.0 || word(bytes, 20) > 1 || word(bytes, 24) > 1 {
        return Err(FrameError::Invalid("LOD bias, anisotropy or comparison"));
    }
    let colour: [f32; 4] = std::array::from_fn(|index| float(bytes, 28 + index * 4));
    let reads_border = [address_u, address_v].contains(&AddressMode::ClampToBorder);
    let border_color = if colour == [0.0; 4] || !reads_border {
        BorderColor::TransparentBlack
    } else if colour == [0.0, 0.0, 0.0, 1.0] {
        BorderColor::OpaqueBlack
    } else if colour == [1.0; 4] {
        BorderColor::OpaqueWhite
    } else {
        return Err(FrameError::Invalid("border colour"));
    };
    let (min_lod, max_lod) = (float(bytes, 44), float(bytes, 48));
    if !min_lod.is_finite() || !max_lod.is_finite() || max_lod < 0.0 || min_lod > max_lod {
        return Err(FrameError::Invalid("LOD range"));
    }
    Ok(SamplerDesc {
        min_filter: linear(0x10),
        mag_filter: linear(0x04),
        mip_filter: linear(0x01),
        address_u,
        address_v,
        // No level lies below zero, so a lower bound there changes nothing.
        min_lod: min_lod.max(0.0),
        max_lod,
        border_color,
        ..SamplerDesc::nearest_clamp()
    })
}

fn create_sampler(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let bytes: [u8; 52] = read(memory, a[2])?;
    graphics.frame_create_sampler(handle(a[0]), uint(a[1]), sampler_desc(&bytes)?)
}

fn set_shader_resource(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(
        handle(a[0]),
        Command::SetShaderResource {
            register: uint(a[1]),
            slot: uint(a[2]),
        },
    )
}

fn set_sampler(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(
        handle(a[0]),
        Command::SetSampler {
            register: uint(a[1]),
            slot: uint(a[2]),
        },
    )
}

fn copy_texture_to_buffer(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let footprint = footprint(memory, a[1])?;
    graphics.frame_record(handle(a[0]), Command::CopyTextureToBuffer(footprint))
}

/// `(list, rtvHeap, rtvSlot, dsvHeap, dsvSlot)`; a zero heap binds no target
/// of that kind.
fn set_render_targets(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let color = (a[1] != 0)
        .then(|| graphics.frame_render_target(handle(a[1]), uint(a[2])))
        .transpose()?;
    let depth = (a[3] != 0)
        .then(|| graphics.frame_depth_target(handle(a[3]), uint(a[4])))
        .transpose()?;
    graphics.frame_record(handle(a[0]), Command::SetRenderTargets { color, depth })
}

fn clear_render_target(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let target = graphics.frame_render_target(handle(a[1]), uint(a[2]))?;
    let bytes: [u8; 16] = read(memory, a[3])?;
    let color = std::array::from_fn(|index| float(&bytes, index * 4));
    graphics.frame_record(handle(a[0]), Command::ClearRenderTarget { target, color })
}

/// `(list, dsvHeap, dsvSlot, flags, depthBits, stencil)`; the flags are
/// `D3D12_CLEAR_FLAGS`.
fn clear_depth_stencil(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let target = graphics.frame_depth_target(handle(a[1]), uint(a[2]))?;
    let flags = uint(a[3]);
    if flags == 0 || flags > 3 || a[5] as u32 > 255 {
        return Err(FrameError::Invalid("clear flags or stencil"));
    }
    graphics.frame_record(
        handle(a[0]),
        Command::ClearDepthStencil {
            target,
            depth: (flags & 1 != 0).then(|| f32::from_bits(uint(a[4]))),
            stencil: (flags & 2 != 0).then(|| a[5] as u8),
        },
    )
}

fn create_depth_stencil_view(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_create_depth_stencil_view(handle(a[0]), uint(a[1]), handle(a[2]))
}

fn set_stencil_reference(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let reference = u8::try_from(uint(a[1])).map_err(|_| FrameError::Invalid("stencil"))?;
    graphics.frame_record(handle(a[0]), Command::SetStencilReference(reference))
}

/// `D3D12_VIEWPORT`: six floats.
fn set_viewport(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let bytes: [u8; 24] = read(memory, a[1])?;
    let viewport = Viewport {
        x: float(&bytes, 0),
        y: float(&bytes, 4),
        width: float(&bytes, 8),
        height: float(&bytes, 12),
        min_depth: float(&bytes, 16),
        max_depth: float(&bytes, 20),
    };
    graphics.frame_record(handle(a[0]), Command::SetViewport(viewport))
}

/// `D3D12_RECT`: four signed integers.
fn set_scissor(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let bytes: [u8; 16] = read(memory, a[1])?;
    let rect = Scissor {
        left: word(&bytes, 0) as i32,
        top: word(&bytes, 4) as i32,
        right: word(&bytes, 8) as i32,
        bottom: word(&bytes, 12) as i32,
    };
    graphics.frame_record(handle(a[0]), Command::SetScissor(rect))
}

fn set_pipeline(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(handle(a[0]), Command::SetPipeline(handle(a[1])))
}

fn set_descriptor_heaps(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(
        handle(a[0]),
        Command::SetDescriptorHeaps {
            views: handle(a[1]),
            samplers: (a[2] != 0).then(|| handle(a[2])),
        },
    )
}

fn set_constant_buffer(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(
        handle(a[0]),
        Command::SetConstantBuffer {
            parameter: uint(a[1]),
            slot: uint(a[2]),
        },
    )
}

/// `(list, slot, resource, offset, size, stride)`.
fn set_vertex_buffer(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(
        handle(a[0]),
        Command::SetVertexBuffer {
            input: uint(a[1]),
            resource: handle(a[2]),
            offset: a[3],
            len: a[4],
            stride: uint(a[5]),
        },
    )
}

/// `(list, resource, offset, size, dxgiFormat)`.
fn set_index_buffer(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let format = IndexFormat::from_dxgi(uint(a[4])).ok_or(FrameError::Invalid("index format"))?;
    graphics.frame_record(
        handle(a[0]),
        Command::SetIndexBuffer {
            resource: handle(a[1]),
            offset: a[2],
            len: a[3],
            format,
        },
    )
}

fn draw_instanced(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(
        handle(a[0]),
        Command::Draw {
            vertex_count: uint(a[1]),
            instance_count: uint(a[2]),
            start_vertex: uint(a[3]),
            start_instance: uint(a[4]),
        },
    )
}

/// `(list, indexCount, instanceCount, startIndex, baseVertex, startInstance)`.
fn draw_indexed_instanced(
    graphics: &mut GraphicsContext,
    a: &[u64],
    _memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_record(
        handle(a[0]),
        Command::DrawIndexed {
            index_count: uint(a[1]),
            instance_count: uint(a[2]),
            start_index: uint(a[3]),
            base_vertex: uint(a[4]) as i32,
            start_instance: uint(a[5]),
        },
    )
}

fn execute(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_execute(handle(a[0]), handle(a[1]), memory)
}

/// `(queue, list, fence, value)`.
fn execute_async(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    graphics.frame_execute_async(handle(a[0]), handle(a[1]), handle(a[2]), a[3], memory)
}

/// `(fence, value, timeoutMilliseconds)`; the timeout is at most ten
/// seconds.
fn wait_fence(
    graphics: &mut GraphicsContext,
    a: &[u64],
    memory: &mut GuestMemory,
) -> Result<(), FrameError> {
    let timeout = Duration::from_millis(u64::from(uint(a[2])));
    graphics.frame_wait_fence(handle(a[0]), a[1], timeout, memory)
}

/// Every export with its argument count.
const EXPORTS: [(&str, usize, Body); 43] = [
    ("XenoraFrameCreateBuffer", 4, create_buffer),
    ("XenoraFrameCreateTexture2D", 3, create_texture),
    ("XenoraFrameMap", 2, map_resource),
    ("XenoraFrameUnmap", 1, unmap_resource),
    ("XenoraFrameDestroyResource", 1, destroy_resource),
    ("XenoraFrameGetMemoryInfo", 1, memory_info),
    ("XenoraFrameGetInfo", 1, execution_info),
    ("XenoraFrameCreateDescriptorHeap", 4, create_view_heap),
    ("XenoraFrameDestroyDescriptorHeap", 1, destroy_view_heap),
    (
        "XenoraFrameCreateConstantBufferView",
        5,
        create_constant_buffer_view,
    ),
    (
        "XenoraFrameCreateRenderTargetView",
        3,
        create_render_target_view,
    ),
    (
        "XenoraFrameCreateDepthStencilView",
        3,
        create_depth_stencil_view,
    ),
    ("XenoraFrameClearDepthStencilView", 6, clear_depth_stencil),
    ("XenoraFrameSetStencilRef", 2, set_stencil_reference),
    ("XenoraFrameCreatePipelineState", 3, create_pipeline),
    ("XenoraFrameDestroyPipelineState", 1, destroy_pipeline),
    ("XenoraFrameCreateCommandList", 2, create_command_list),
    ("XenoraFrameCloseCommandList", 1, close_command_list),
    ("XenoraFrameResetCommandList", 1, reset_command_list),
    ("XenoraFrameDestroyCommandList", 1, destroy_command_list),
    ("XenoraFrameResourceBarrier", 4, resource_barrier),
    ("XenoraFrameCopyBufferRegion", 6, copy_buffer_region),
    ("XenoraFrameCopyBufferToTexture", 2, copy_buffer_to_texture),
    (
        "XenoraFrameCopyBufferToTextureRegion",
        3,
        copy_buffer_to_texture_region,
    ),
    (
        "XenoraFrameCreateShaderResourceView",
        4,
        create_shader_resource_view,
    ),
    ("XenoraFrameCreateSampler", 3, create_sampler),
    (
        "XenoraFrameSetGraphicsShaderResource",
        3,
        set_shader_resource,
    ),
    ("XenoraFrameSetGraphicsSampler", 3, set_sampler),
    ("XenoraFrameCopyTextureToBuffer", 2, copy_texture_to_buffer),
    ("XenoraFrameSetRenderTargets", 5, set_render_targets),
    ("XenoraFrameClearRenderTargetView", 4, clear_render_target),
    ("XenoraFrameSetViewport", 2, set_viewport),
    ("XenoraFrameSetScissorRect", 2, set_scissor),
    ("XenoraFrameSetPipelineState", 2, set_pipeline),
    ("XenoraFrameSetDescriptorHeaps", 3, set_descriptor_heaps),
    (
        "XenoraFrameSetGraphicsConstantBuffer",
        3,
        set_constant_buffer,
    ),
    ("XenoraFrameSetVertexBuffer", 6, set_vertex_buffer),
    ("XenoraFrameSetIndexBuffer", 5, set_index_buffer),
    ("XenoraFrameDrawInstanced", 5, draw_instanced),
    ("XenoraFrameDrawIndexedInstanced", 6, draw_indexed_instanced),
    ("XenoraFrameExecute", 2, execute),
    ("XenoraFrameExecuteAsync", 4, execute_async),
    ("XenoraFrameWaitFence", 3, wait_fence),
];

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    for (name, count, body) in EXPORTS {
        let state = Arc::clone(state);
        registry.register(MODULE, name, move |args, _cpu, memory| {
            let mut values = [0u64; 6];
            for (index, value) in values.iter_mut().take(count).enumerate() {
                *value = args.get(index, memory).map_err(ExitReason::MemoryFault)?;
            }
            let mut graphics = state
                .graphics
                .lock()
                .map_err(|_| ExitReason::MemoryFault(MemoryError::Overflow))?;
            Ok(match body(&mut graphics, &values[..count], memory) {
                Ok(()) => HResult::OK.guest_return(),
                Err(error) => hresult(&error),
            })
        });
        registry.set_status(MODULE, name, ServiceStatus::Implemented);
    }
}

#[cfg(test)]
mod tests;
