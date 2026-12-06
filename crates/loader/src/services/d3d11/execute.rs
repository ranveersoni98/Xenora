// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest resource apertures and fixed SM5 shader execution.
use super::{
    D3d11, E_FAIL, E_INVALIDARG, E_NOTIMPL, Execution, ExecutionResult, Kind, S_OK, ServicesState,
    context::{Bindings, read_resource_bytes, write_resource_bytes},
    device::{ShaderObject, StateDesc},
    resources::ResourceDesc,
};
use crate::graphics::GraphicsBackendId;
use xenora_dxbc::{
    decode::{Shader, ShaderStage},
    interp::{
        AddressMode, AlphaBlend, BlendState, Compare, CullMode, DepthAttachment, DepthFormat,
        Filter, RasterInputs, RasterState, SamplerState, Texture, execute_compute_bound,
        render_bound,
    },
    msl::{compute_msl_bound, graphics_msl_bound},
};

fn shader(d: &D3d11, id: u64, stage: ShaderStage) -> Result<&ShaderObject, u64> {
    match d.live(id).map(|o| &o.kind) {
        Some(Kind::Shader(shader)) if shader.shader.stage == stage => Ok(shader),
        _ => Err(E_INVALIDARG),
    }
}

fn declares(shader: &Shader, opcode: u16) -> bool {
    shader.instructions.iter().any(|i| i.opcode == opcode)
}

pub(super) fn constant_words(shader: &Shader) -> Result<usize, u64> {
    if let Some(declaration) = shader.instructions.iter().find(|i| i.opcode == 89) {
        let size = declaration
            .operands
            .first()
            .and_then(|op| op.indices.get(1))
            .and_then(|index| index.immediate)
            .ok_or(E_INVALIDARG)?;
        usize::try_from(size.checked_mul(4).ok_or(E_INVALIDARG)?).map_err(|_| E_INVALIDARG)
    } else {
        Ok(0)
    }
}

fn backend(
    d: &D3d11,
    state: &ServicesState,
    request: Execution<'_>,
) -> Result<Option<ExecutionResult>, u64> {
    let native = state
        .graphics
        .lock()
        .expect("graphics state")
        .current_backend_id()
        == GraphicsBackendId::MetalNative;
    if !native {
        return Ok(None);
    }
    let execute = d.backend.as_ref().ok_or(E_NOTIMPL)?;
    execute(request).map(Some).map_err(|error| {
        eprintln!("D3D11 native Metal execution failed: {error}");
        E_FAIL
    })
}

fn words(bytes: &[u8]) -> Result<Vec<u32>, u64> {
    if !bytes.len().is_multiple_of(4) {
        return Err(E_INVALIDARG);
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes)
        .collect())
}

fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn view(d: &D3d11, id: u64) -> Result<&super::View, u64> {
    match d.live(id).map(|o| &o.kind) {
        Some(Kind::View(view)) => Ok(view),
        _ => Err(E_INVALIDARG),
    }
}

fn subrange(d: &D3d11, id: u64, bytes: &[u8]) -> Result<std::ops::Range<usize>, u64> {
    let binding = view(d, id)?;
    let ResourceDesc::Buffer(desc) = d.resource(binding.resource)?.desc else {
        return Err(E_INVALIDARG);
    };
    let stride = if desc.structure_byte_stride != 0 {
        desc.structure_byte_stride
    } else {
        4
    };
    let start = u64::from(binding.desc.first_element) * u64::from(stride);
    let size = u64::from(binding.desc.num_elements) * u64::from(stride);
    let end = start.checked_add(size).ok_or(E_INVALIDARG)?;
    let start = usize::try_from(start).map_err(|_| E_INVALIDARG)?;
    let end = usize::try_from(end).map_err(|_| E_INVALIDARG)?;
    if end > bytes.len() {
        return Err(E_INVALIDARG);
    }
    Ok(start..end)
}

fn only_slot_zero(slots: &[u64]) -> bool {
    slots
        .get(1..)
        .is_some_and(|slots| slots.iter().all(|&id| id == 0))
}

fn constants(
    d: &D3d11,
    state: &ServicesState,
    shader: &Shader,
    address: u64,
) -> Result<Vec<u32>, u64> {
    let count = constant_words(shader)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let data = read_resource_bytes(d, state, address)?;
    let data = data
        .get(..count.checked_mul(4).ok_or(E_INVALIDARG)?)
        .ok_or(E_INVALIDARG)?;
    words(data)
}

pub(super) fn dispatch(
    d: &mut D3d11,
    state: &ServicesState,
    context: u64,
    groups: [u32; 3],
) -> Result<u64, u64> {
    if groups.contains(&0) {
        return Ok(S_OK);
    }
    let bindings = d.context(context)?;
    if groups[1..] != [1, 1]
        || groups[0] > 65535
        || !only_slot_zero(&bindings.cs.constants)
        || !only_slot_zero(&bindings.cs.resources)
        || !only_slot_zero(&bindings.uavs)
        || bindings.cs.samplers.iter().any(|&id| id != 0)
    {
        return Err(E_NOTIMPL);
    }
    let cs = &shader(d, bindings.cs.shader, ShaderStage::Compute)?.shader;
    let group = cs.thread_group_size().ok_or(E_INVALIDARG)?;
    if group[1..] != [1, 1] || group[0] == 0 {
        return Err(E_NOTIMPL);
    }
    let uav = view(d, bindings.uavs[0])?;
    let ResourceDesc::Buffer(output_desc) = d.resource(uav.resource)?.desc else {
        return Err(E_INVALIDARG);
    };
    let raw = declares(cs, 157)
        && uav.desc.format == 39
        && uav.desc.flags == 1
        && output_desc.misc_flags == 0x20;
    let structured = declares(cs, 158)
        && uav.desc.format == 0
        && uav.desc.flags == 0
        && output_desc.misc_flags == 0x40
        && output_desc.structure_byte_stride == 4;
    if !raw && !structured {
        return Err(E_INVALIDARG);
    }
    let output_resource = uav.resource;
    let mut output = read_resource_bytes(d, state, output_resource)?;
    let output_range = subrange(d, bindings.uavs[0], &output)?;
    let initial = words(&output[output_range.clone()])?;
    let input = if declares(cs, 162) {
        let srv = view(d, bindings.cs.resources[0])?;
        let ResourceDesc::Buffer(desc) = d.resource(srv.resource)?.desc else {
            return Err(E_INVALIDARG);
        };
        if desc.structure_byte_stride != 4 || srv.desc.format != 0 || srv.desc.flags != 0 {
            return Err(E_INVALIDARG);
        }
        let bytes = read_resource_bytes(d, state, srv.resource)?;
        let range = subrange(d, bindings.cs.resources[0], &bytes)?;
        words(&bytes[range])?
    } else {
        Vec::new()
    };
    let cb = constants(d, state, cs, bindings.cs.constants[0])?;
    let expected =
        execute_compute_bound(cs, &cb, &input, &initial, groups).map_err(|_| E_INVALIDARG)?;
    let source = compute_msl_bound(cs, cb.len(), input.len(), initial.len(), groups)
        .map_err(|_| E_INVALIDARG)?;
    let actual = match backend(
        d,
        state,
        Execution::Compute {
            source: &source,
            constants: &cb,
            structured: &input,
            initial_uav: &initial,
            group_width: group[0] as usize,
            groups: groups[0] as usize,
        },
    )? {
        None => expected,
        Some(ExecutionResult::Compute(result)) if result == expected => result,
        Some(_) => {
            eprintln!("D3D11 Metal compute disagreed with the CPU reference");
            return Err(E_FAIL);
        }
    };
    output[output_range].copy_from_slice(&bytes(&actual));
    write_resource_bytes(d, state, output_resource, &output)?;
    Ok(S_OK)
}

fn state_desc(d: &D3d11, address: u64) -> Result<&StateDesc, u64> {
    match d.live(address).map(|object| &object.kind) {
        Some(Kind::State(desc)) => Ok(desc),
        _ => Err(E_INVALIDARG),
    }
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("descriptor DWORD"),
    )
}

fn address_mode(mode: u32) -> Result<AddressMode, u64> {
    match mode {
        1 => Ok(AddressMode::Wrap),
        3 => Ok(AddressMode::Clamp),
        _ => Err(E_NOTIMPL),
    }
}

fn sampler_state(d: &D3d11, id: u64) -> Result<SamplerState, u64> {
    if id == 0 {
        // The default sampler is linear and clamp-addressed.
        return Ok(SamplerState {
            filter: Filter::Linear,
            address_u: AddressMode::Clamp,
            address_v: AddressMode::Clamp,
        });
    }
    let StateDesc::Sampler(desc) = state_desc(d, id)? else {
        return Err(E_INVALIDARG);
    };
    let filter = match word(desc, 0) {
        0 | 1 => Filter::Point,
        0x14 | 0x15 => Filter::Linear,
        _ => return Err(E_NOTIMPL),
    };
    // There is one mip level. Other LODs and bias cannot change it;
    // only a range admitting level zero is supported.
    if f32::from_bits(word(desc, 44)) > 0.0 || f32::from_bits(word(desc, 48)) < 0.0 {
        return Err(E_NOTIMPL);
    }
    Ok(SamplerState {
        filter,
        address_u: address_mode(word(desc, 4))?,
        address_v: address_mode(word(desc, 8))?,
    })
}

fn sampled_texture(d: &D3d11, state: &ServicesState, resource_view: u64) -> Result<Texture, u64> {
    let view = view(d, resource_view)?;
    let ResourceDesc::Texture2d(desc) = d.resource(view.resource)?.desc else {
        return Err(E_INVALIDARG);
    };
    if !matches!(desc.format, 28 | 87) {
        return Err(E_NOTIMPL);
    }
    let mut bytes = read_resource_bytes(d, state, view.resource)?;
    if desc.format == 87 {
        for pixel in bytes.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
    }
    Ok(Texture {
        width: desc.width as usize,
        height: desc.height as usize,
        rgba8: bytes,
    })
}

fn compare(value: u32) -> Result<Compare, u64> {
    match value {
        1 => Ok(Compare::Never),
        2 => Ok(Compare::Less),
        3 => Ok(Compare::Equal),
        4 => Ok(Compare::LessEqual),
        5 => Ok(Compare::Greater),
        6 => Ok(Compare::NotEqual),
        7 => Ok(Compare::GreaterEqual),
        8 => Ok(Compare::Always),
        _ => Err(E_INVALIDARG),
    }
}

fn raster_state(d: &D3d11, b: &Bindings) -> Result<RasterState, u64> {
    let [viewport] = b.viewports.as_slice() else {
        return Err(E_NOTIMPL);
    };
    let (cull, front_counter_clockwise, scissor) = if b.rasterizer == 0 {
        (CullMode::Back, false, None)
    } else {
        let StateDesc::Rasterizer(desc) = state_desc(d, b.rasterizer)? else {
            return Err(E_INVALIDARG);
        };
        if word(desc, 0) != 3
            || word(desc, 12) != 0
            || word(desc, 16) != 0
            || word(desc, 20) != 0
            || word(desc, 24) != 1
            || word(desc, 32) != 0
            || word(desc, 36) != 0
        {
            return Err(E_NOTIMPL);
        }
        let cull = match word(desc, 4) {
            1 => CullMode::None,
            2 => CullMode::Front,
            3 => CullMode::Back,
            _ => return Err(E_INVALIDARG),
        };
        let scissor = if word(desc, 28) != 0 {
            let [scissor] = b.scissors.as_slice() else {
                return Err(E_NOTIMPL);
            };
            Some(*scissor)
        } else {
            None
        };
        (cull, word(desc, 8) != 0, scissor)
    };
    let (depth_compare, depth_write) = if b.depth_target == 0 {
        (None, false)
    } else if b.depth_stencil == 0 {
        (Some(Compare::Less), true)
    } else {
        let StateDesc::DepthStencil(desc) = state_desc(d, b.depth_stencil)? else {
            return Err(E_INVALIDARG);
        };
        if word(desc, 12) != 0 {
            return Err(E_NOTIMPL);
        }
        if word(desc, 0) == 0 {
            (None, false)
        } else {
            (Some(compare(word(desc, 8))?), word(desc, 4) != 0)
        }
    };
    let blend = if b.blend == 0 {
        BlendState {
            enabled: false,
            write_mask: 15,
            alpha: AlphaBlend::OneZero,
        }
    } else {
        let StateDesc::Blend(desc) = state_desc(d, b.blend)? else {
            return Err(E_INVALIDARG);
        };
        if word(desc, 0) != 0 || word(desc, 4) != 0 {
            return Err(E_NOTIMPL);
        }
        let enabled = word(desc, 8) != 0;
        let alpha = if enabled {
            if word(desc, 12) != 5
                || word(desc, 16) != 6
                || word(desc, 20) != 1
                || word(desc, 32) != 1
            {
                return Err(E_NOTIMPL);
            }
            match (word(desc, 24), word(desc, 28)) {
                (2, 1) => AlphaBlend::OneZero,
                (5, 6) => AlphaBlend::SrcAlphaInvSrcAlpha,
                _ => return Err(E_NOTIMPL),
            }
        } else {
            AlphaBlend::OneZero
        };
        BlendState {
            enabled,
            write_mask: desc[36],
            alpha,
        }
    };
    Ok(RasterState {
        viewport: *viewport,
        scissor,
        cull,
        front_counter_clockwise,
        depth_compare,
        depth_write,
        blend,
        sampler: sampler_state(d, b.ps.samplers[0])?,
        stencil: None,
    })
}

fn vertex_indices(
    d: &D3d11,
    state: &ServicesState,
    b: &Bindings,
    count: u32,
    start: u32,
    base: i32,
    indexed: bool,
) -> Result<Vec<usize>, u64> {
    if !indexed {
        return (0..count)
            .map(|index| {
                start
                    .checked_add(index)
                    .map(|v| v as usize)
                    .ok_or(E_INVALIDARG)
            })
            .collect();
    }
    let indices = read_resource_bytes(d, state, b.index_buffer.buffer)?;
    let size = match b.index_buffer.format {
        57 => 2usize,
        42 => 4usize,
        _ => return Err(E_INVALIDARG),
    };
    (0..count)
        .map(|index| {
            let offset = (start as usize)
                .checked_add(index as usize)
                .and_then(|n| n.checked_mul(size))
                .and_then(|n| n.checked_add(b.index_buffer.offset as usize))
                .ok_or(E_INVALIDARG)?;
            let bytes = indices
                .get(offset..offset.checked_add(size).ok_or(E_INVALIDARG)?)
                .ok_or(E_INVALIDARG)?;
            let value = if size == 2 {
                u32::from(u16::from_le_bytes(bytes.try_into().expect("index")))
            } else {
                u32::from_le_bytes(bytes.try_into().expect("index"))
            };
            usize::try_from(i64::from(value) + i64::from(base)).map_err(|_| E_INVALIDARG)
        })
        .collect()
}

fn vertex_value(bytes: &[u8], format: u32) -> Result<[f32; 4], u64> {
    let mut out = [0., 0., 0., 1.];
    let count = match format {
        2 => 4,
        6 => 3,
        16 => 2,
        41 => 1,
        28 => {
            for (value, byte) in out.iter_mut().zip(bytes.get(..4).ok_or(E_INVALIDARG)?) {
                *value = f32::from(*byte) / 255.;
            }
            return Ok(out);
        }
        42 => {
            out[0] = f32::from_bits(u32::from_le_bytes(
                bytes
                    .get(..4)
                    .ok_or(E_INVALIDARG)?
                    .try_into()
                    .expect("uint"),
            ));
            out[3] = f32::from_bits(1);
            return Ok(out);
        }
        _ => return Err(E_NOTIMPL),
    };
    let src = bytes.get(..count * 4).ok_or(E_INVALIDARG)?;
    for (value, chunk) in out.iter_mut().zip(src.as_chunks::<4>().0.iter().copied()) {
        *value = f32::from_bits(u32::from_le_bytes(chunk));
    }
    Ok(out)
}

type VertexStreams = (Vec<[f32; 4]>, Vec<[f32; 4]>);

fn gather_vertices(
    d: &D3d11,
    state: &ServicesState,
    b: &Bindings,
    vs: &ShaderObject,
    ids: &[usize],
) -> Result<VertexStreams, u64> {
    let Some(Kind::InputLayout(layout)) = d.live(b.layout).map(|o| &o.kind) else {
        return Err(E_INVALIDARG);
    };
    if layout.signature != vs.signature {
        return Err(E_INVALIDARG);
    }
    if layout.elements.len() != vs.signature.len() || layout.elements.len() > 2 {
        return Err(E_NOTIMPL);
    }
    let mut streams = [
        vec![[0., 0., 0., 1.]; ids.len()],
        vec![[0., 0., 0., 1.]; ids.len()],
    ];
    for element in &layout.elements {
        let sig = vs
            .signature
            .iter()
            .find(|sig| {
                sig.register == element.register
                    && sig.semantic_index == element.semantic_index
                    && sig.name.eq_ignore_ascii_case(&element.semantic)
            })
            .ok_or(E_INVALIDARG)?;
        let stream = streams.get_mut(sig.register as usize).ok_or(E_NOTIMPL)?;
        let binding = b
            .vertex_buffers
            .get(element.input_slot as usize)
            .ok_or(E_INVALIDARG)?;
        let data = read_resource_bytes(d, state, binding.buffer)?;
        let width = match element.format {
            2 => 16,
            6 => 12,
            16 => 8,
            28 | 41 | 42 => 4,
            _ => return Err(E_NOTIMPL),
        };
        if binding.stride != 0
            && binding.stride
                < element
                    .aligned_byte_offset
                    .checked_add(width)
                    .ok_or(E_INVALIDARG)?
        {
            return Err(E_INVALIDARG);
        }
        for (out, id) in stream.iter_mut().zip(ids) {
            let offset = id
                .checked_mul(binding.stride as usize)
                .and_then(|n| n.checked_add(binding.offset as usize))
                .and_then(|n| n.checked_add(element.aligned_byte_offset as usize))
                .ok_or(E_INVALIDARG)?;
            *out = vertex_value(data.get(offset..).ok_or(E_INVALIDARG)?, element.format)?;
        }
    }
    let [positions, auxiliary] = streams;
    Ok((positions, auxiliary))
}

fn validate_link(vertex: &ShaderObject, pixel: &ShaderObject) -> Result<(), u64> {
    // The admitted DXBC stages link vertex o1 to pixel v0. Validate the
    // actual signature metadata before submitting the same pair to CPU/Metal.
    if !vertex.outputs.iter().any(|output| {
        output.register == 0
            && output.system_value == 1
            && output.component_type == 3
            && output.mask == 15
    }) {
        return Err(E_INVALIDARG);
    }
    if pixel.signature.len() > 1 {
        return Err(E_NOTIMPL);
    }
    if let Some(input) = pixel.signature.first()
        && (input.register != 0
            || input.system_value != 0
            || !vertex.outputs.iter().any(|output| {
                output.register == 1
                    && output.system_value == 0
                    && output.semantic_index == input.semantic_index
                    && output.name.eq_ignore_ascii_case(&input.name)
                    && output.component_type == input.component_type
                    && output.mask & input.mask == input.mask
            }))
    {
        return Err(E_INVALIDARG);
    }
    if pixel.outputs.len() != 1
        || pixel.outputs[0].register != 0
        || pixel.outputs[0].system_value != 64
    {
        return Err(E_INVALIDARG);
    }
    Ok(())
}

pub(super) fn draw(
    d: &mut D3d11,
    state: &ServicesState,
    context: u64,
    count: u32,
    start: u32,
    base_vertex: i32,
    indexed: bool,
) -> Result<u64, u64> {
    let b = d.context(context)?;
    if count == 0 {
        return Ok(S_OK);
    }
    if count > 1023
        || !count.is_multiple_of(3)
        || b.topology != 4
        || !only_slot_zero(&b.render_targets)
        || !only_slot_zero(&b.vs.constants)
        || !only_slot_zero(&b.ps.resources)
        || !only_slot_zero(&b.ps.samplers)
        || b.vs.resources.iter().any(|&id| id != 0)
        || b.ps.constants.iter().any(|&id| id != 0)
        || b.vs.samplers.iter().any(|&id| id != 0)
    {
        return Err(E_NOTIMPL);
    }
    if b.sample_mask & 1 == 0 {
        return Ok(S_OK);
    }
    let raster = raster_state(d, b)?;
    let target = view(d, b.render_targets[0])?.resource;
    let ResourceDesc::Texture2d(desc) = d.resource(target)?.desc else {
        return Err(E_INVALIDARG);
    };
    if !matches!(desc.format, 28 | 87) || desc.width > 512 || desc.height > 512 {
        return Err(E_NOTIMPL);
    }
    let mut color = read_resource_bytes(d, state, target)?;
    if desc.format == 87 {
        for pixel in color.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
    }
    let depth = if b.depth_target != 0 {
        let resource = view(d, b.depth_target)?.resource;
        let ResourceDesc::Texture2d(depth) = d.resource(resource)?.desc else {
            return Err(E_INVALIDARG);
        };
        if depth.width != desc.width || depth.height != desc.height {
            return Err(E_INVALIDARG);
        }
        let format = match depth.format {
            40 => DepthFormat::D32Float,
            45 => DepthFormat::D24UnormS8,
            _ => return Err(E_INVALIDARG),
        };
        Some((
            resource,
            format,
            words(&read_resource_bytes(d, state, resource)?)?,
        ))
    } else {
        None
    };
    let vs = shader(d, b.vs.shader, ShaderStage::Vertex)?;
    let ps_object = shader(d, b.ps.shader, ShaderStage::Pixel)?;
    validate_link(vs, ps_object)?;
    let ps = &ps_object.shader;
    let ids = vertex_indices(d, state, b, count, start, base_vertex, indexed)?;
    let (positions, auxiliary) = gather_vertices(d, state, b, vs, &ids)?;
    let cb = constants(d, state, &vs.shader, b.vs.constants[0])?;
    let texture = if declares(ps, 88) {
        Some(sampled_texture(d, state, b.ps.resources[0])?)
    } else {
        None
    };
    let inputs = RasterInputs {
        vertices: &positions,
        auxiliary: &auxiliary,
        vertex_cbv: &cb,
        extent: [desc.width as usize, desc.height as usize],
        color: &color,
        depth: depth.as_ref().map(|(_, format, words)| DepthAttachment {
            format: *format,
            words,
        }),
        texture: texture.as_ref(),
    };
    let expected = render_bound(&vs.shader, ps, &inputs, &raster).map_err(|error| {
        eprintln!("D3D11 raster refused: {error}");
        E_INVALIDARG
    })?;
    let source = graphics_msl_bound(&vs.shader, ps).map_err(|_| E_INVALIDARG)?;
    let mut result = match backend(
        d,
        state,
        Execution::Draw {
            source: &source,
            inputs: &inputs,
            state: &raster,
            instances: 1,
        },
    )? {
        None => expected,
        Some(ExecutionResult::Draw(result)) if result == expected => result,
        Some(ExecutionResult::Draw(result)) => {
            let color_diff = result
                .color
                .iter()
                .zip(&expected.color)
                .position(|(a, b)| a != b);
            let depth_diff = result
                .depth
                .as_ref()
                .zip(expected.depth.as_ref())
                .and_then(|(a, b)| a.iter().zip(b).position(|(a, b)| a != b));
            eprintln!(
                "D3D11 Metal raster disagreed with CPU reference (first color byte {color_diff:?}, depth word {depth_diff:?})"
            );
            return Err(E_FAIL);
        }
        Some(_) => return Err(E_FAIL),
    };
    if desc.format == 87 {
        for pixel in result.color.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
    }
    write_resource_bytes(d, state, target, &result.color)?;
    if let Some((resource, _, _)) = depth {
        let result = result.depth.ok_or(E_FAIL)?;
        write_resource_bytes(d, state, resource, &bytes(&result))?;
    }
    Ok(S_OK)
}
