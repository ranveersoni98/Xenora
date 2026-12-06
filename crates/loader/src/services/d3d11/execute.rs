// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest resource apertures and fixed SM5 shader execution.
use super::{
    D3d11, E_FAIL, E_INVALIDARG, E_NOTIMPL, Execution, ExecutionResult, Kind, S_OK, ServicesState,
    context::{
        Bindings, StageBindings, color_format, raster_target, read_resource_bytes, read_target,
        write_resource_bytes, write_target,
    },
    device::{MAX_INPUT_ELEMENTS, ShaderObject, StateDesc, vertex_format, vertex_value},
    resources::ResourceDesc,
};
use crate::graphics::GraphicsBackendId;
use xenora_dxbc::{
    decode::{Shader, ShaderStage},
    dimensional_texture::{DimensionalTexture, FormattedTexture},
    interp::{
        AddressMode, AlphaBlend, BlendState, BorderColor, Compare, CullMode, DepthAttachment,
        DepthFormat, DepthSampleTexture, Filter, FormattedColor, GraphicsBufferBindings,
        GraphicsSampler, GraphicsSampling, GraphicsStageSampling, GraphicsTexture,
        GraphicsUavBindings, MrtRasterResult, RasterBias, RasterInputs, RasterPassOptions,
        RasterSampling, RasterState, SamplerLod, SamplerState, StencilFace, StencilOp,
        StencilState, Texture, execute_compute_bound, pixel_writes_depth, render_bound,
        render_bound_extended_uavs, vertex_uses_system_ids,
    },
    msl::{compute_msl_bound, graphics_msl_bound_with_stage_uavs},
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

fn declaration_for(
    shader: &Shader,
    opcode: u16,
    slot: usize,
) -> Option<&xenora_dxbc::decode::Instruction> {
    shader.instructions.iter().find(|instruction| {
        instruction.opcode == opcode
            && instruction
                .operands
                .first()
                .and_then(|operand| operand.indices.first())
                .and_then(|index| index.immediate)
                == Some(slot as u64)
    })
}

pub(super) fn declares_slot(shader: &Shader, opcode: u16, slot: usize) -> bool {
    declaration_for(shader, opcode, slot).is_some()
}

pub(super) fn typed_buffer_declaration(
    shader: &Shader,
    slot: usize,
) -> Option<&xenora_dxbc::decode::Instruction> {
    declaration_for(shader, 88, slot).filter(|decl| (decl.controls >> 11) & 31 == 1)
}

fn declares_buffer_srv(shader: &Shader, slot: usize) -> bool {
    declares_slot(shader, 161, slot)
        || declares_slot(shader, 162, slot)
        || typed_buffer_declaration(shader, slot).is_some()
}

pub(super) fn declared_stride(shader: &Shader, opcode: u16, slot: usize) -> Option<u32> {
    let declaration = declaration_for(shader, opcode, slot)?;
    declaration.data.first().copied()
}

pub(super) fn uses_sampled_resources(shader: &Shader) -> bool {
    shader.instructions.iter().any(|instruction| {
        instruction.opcode == 90
            || instruction.opcode == 88 && (instruction.controls >> 11) & 31 != 1
    })
}

pub(super) fn uses_compute_slots(shader: &Shader) -> bool {
    uses_sampled_resources(shader)
        || declares(shader, 161)
        || (0..8).any(|slot| typed_buffer_declaration(shader, slot).is_some())
        || shader
            .instructions
            .iter()
            .any(|ins| matches!(ins.opcode, 178 | 179) || (ins.opcode == 158 && ins.controls != 0))
        || [89, 157, 158, 162]
            .iter()
            .any(|&opcode| (1..8).any(|slot| declares_slot(shader, opcode, slot)))
}

pub(super) fn constant_words_for(shader: &Shader, slot: usize) -> Result<usize, u64> {
    if let Some(declaration) = shader.instructions.iter().find(|instruction| {
        instruction.opcode == 89
            && instruction
                .operands
                .first()
                .and_then(|op| op.indices.first())
                .and_then(|idx| idx.immediate)
                == Some(slot as u64)
    }) {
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

pub(super) fn constant_words(shader: &Shader) -> Result<usize, u64> {
    constant_words_for(shader, 0)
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

fn bound_buffer_srv(
    d: &D3d11,
    state: &ServicesState,
    shader: &Shader,
    slot: usize,
    view_id: u64,
) -> Result<Vec<u32>, u64> {
    if let Some(declaration) = typed_buffer_declaration(shader, slot) {
        let srv = view(d, view_id)?;
        let resource = d.resource(srv.resource)?;
        let backing = read_resource_bytes(d, state, srv.resource)?;
        let return_types = declaration.data.first().copied().ok_or(E_INVALIDARG)?;
        return resource.typed_buffer_words(&backing, srv.desc, return_types);
    }
    let srv = view(d, view_id)?;
    let ResourceDesc::Buffer(desc) = d.resource(srv.resource)?.desc else {
        return Err(E_INVALIDARG);
    };
    let compatible = if declares_slot(shader, 162, slot) {
        Some(desc.structure_byte_stride) == declared_stride(shader, 162, slot)
            && srv.desc.format == 0
            && srv.desc.flags == 0
    } else {
        desc.misc_flags & 0x20 != 0
            && srv.desc.format == 39
            && srv.desc.flags == 1
            && srv.desc.dimension == 11
    };
    if !compatible {
        return Err(E_INVALIDARG);
    }
    let backing = read_resource_bytes(d, state, srv.resource)?;
    let range = subrange(d, view_id, &backing)?;
    if range.len() > 65536 * 4 {
        return Err(E_INVALIDARG);
    }
    words(&backing[range])
}

struct PixelUavSnapshot {
    resource: u64,
    backing: Vec<u8>,
    range: std::ops::Range<usize>,
}

#[derive(Default)]
struct PixelUavSnapshots {
    initial: [Vec<u32>; 8],
    outputs: [Option<PixelUavSnapshot>; 8],
}

impl PixelUavSnapshots {
    fn read(
        d: &D3d11,
        state: &ServicesState,
        pixel: &Shader,
        bindings: &Bindings,
    ) -> Result<Self, u64> {
        let mut snapshots = Self::default();
        for slot in 0..8 {
            if !declares_slot(pixel, 157, slot) && !declares_slot(pixel, 158, slot) {
                continue;
            }
            let id = bindings.om_uavs[slot];
            let uav = view(d, id)?;
            let ResourceDesc::Buffer(desc) = d.resource(uav.resource)?.desc else {
                return Err(E_INVALIDARG);
            };
            let raw = declares_slot(pixel, 157, slot)
                && desc.misc_flags & 0x20 != 0
                && uav.desc.format == 39
                && uav.desc.flags == 1;
            let structured = declares_slot(pixel, 158, slot)
                && desc.misc_flags & 0x40 != 0
                && uav.desc.format == 0
                && uav.desc.flags == 0
                && Some(desc.structure_byte_stride) == declared_stride(pixel, 158, slot);
            if (!raw && !structured) || desc.usage == 1 {
                return Err(E_INVALIDARG);
            }
            // D3D11 hazard tracking treats an entire buffer as one
            // subresource. Refuse any duplicate resource before drawing.
            if snapshots
                .outputs
                .iter()
                .flatten()
                .any(|output| output.resource == uav.resource)
            {
                return Err(E_INVALIDARG);
            }
            let backing = read_resource_bytes(d, state, uav.resource)?;
            let range = subrange(d, id, &backing)?;
            if range.len() > 65536 * 4 {
                return Err(E_INVALIDARG);
            }
            snapshots.initial[slot] = words(&backing[range.clone()])?;
            snapshots.outputs[slot] = Some(PixelUavSnapshot {
                resource: uav.resource,
                backing,
                range,
            });
        }
        Ok(snapshots)
    }

    fn bindings(&self) -> GraphicsUavBindings<'_> {
        GraphicsUavBindings {
            pixel: std::array::from_fn(|slot| self.initial[slot].as_slice()),
        }
    }

    // Validate every output length and prepare all complete backing
    // snapshots before any observable guest write.
    fn merge(&mut self, output: [Vec<u32>; 8]) -> Result<(), u64> {
        for (slot, (snapshot, data)) in self.outputs.iter_mut().zip(output).enumerate() {
            if data.len() != self.initial[slot].len() {
                return Err(E_FAIL);
            }
            if let Some(snapshot) = snapshot {
                snapshot.backing[snapshot.range.clone()].copy_from_slice(&bytes(&data));
            }
        }
        Ok(())
    }

    fn write(self, d: &mut D3d11, state: &ServicesState) -> Result<(), u64> {
        for snapshot in self.outputs.into_iter().flatten() {
            write_resource_bytes(d, state, snapshot.resource, &snapshot.backing)?;
        }
        Ok(())
    }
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
    range: Option<(u32, u32)>,
) -> Result<Vec<u32>, u64> {
    constant_data(d, state, constant_words(shader)?, address, range)
}

fn constant_data(
    d: &D3d11,
    state: &ServicesState,
    count: usize,
    address: u64,
    range: Option<(u32, u32)>,
) -> Result<Vec<u32>, u64> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let data = read_resource_bytes(d, state, address)?;
    if let Some((first, available)) = range {
        let mut result = vec![0; count];
        for (index, dest) in result.iter_mut().enumerate().take(available as usize * 4) {
            let offset = (first as usize)
                .checked_mul(16)
                .and_then(|v| v.checked_add(index * 4))
                .ok_or(E_INVALIDARG)?;
            if let Some(bytes) = data.get(offset..offset + 4) {
                *dest = u32::from_le_bytes(bytes.try_into().expect("constant word"));
            }
        }
        return Ok(result);
    }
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
    let cs = &shader(d, bindings.cs.shader, ShaderStage::Compute)?.shader;
    if uses_compute_slots(cs) {
        return dispatch_slots(d, state, context, groups);
    }
    if groups.iter().any(|&count| count > 65535)
        || !only_slot_zero(&bindings.cs.constants)
        || !only_slot_zero(&bindings.cs.resources)
        || !only_slot_zero(&bindings.uavs)
        || bindings.cs.samplers.iter().any(|&id| id != 0)
    {
        return Err(E_NOTIMPL);
    }
    let group = cs.thread_group_size().ok_or(E_INVALIDARG)?;
    if group.contains(&0) {
        return Err(E_NOTIMPL);
    }
    let uav = view(d, bindings.uavs[0])?;
    let ResourceDesc::Buffer(output_desc) = d.resource(uav.resource)?.desc else {
        return Err(E_INVALIDARG);
    };
    let raw = declares(cs, 157)
        && uav.desc.format == 39
        && uav.desc.flags == 1
        && output_desc.misc_flags & 0x20 != 0;
    let structured = declares(cs, 158)
        && uav.desc.format == 0
        && matches!(uav.desc.flags, 0 | 2 | 4)
        && output_desc.misc_flags & 0x40 != 0
        && Some(output_desc.structure_byte_stride) == declared_stride(cs, 158, 0);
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
        if Some(desc.structure_byte_stride) != declared_stride(cs, 162, 0)
            || srv.desc.format != 0
            || srv.desc.flags != 0
        {
            return Err(E_INVALIDARG);
        }
        let bytes = read_resource_bytes(d, state, srv.resource)?;
        let range = subrange(d, bindings.cs.resources[0], &bytes)?;
        words(&bytes[range])?
    } else {
        Vec::new()
    };
    let cb = constants(
        d,
        state,
        cs,
        bindings.cs.constants[0],
        bindings.cs.constant_ranges[0],
    )?;
    let expected =
        execute_compute_bound(cs, &cb, &input, &initial, groups).map_err(|_| E_INVALIDARG)?;
    let source = compute_msl_bound(cs, cb.len(), input.len(), initial.len(), groups)
        .map_err(|_| E_INVALIDARG)?;
    let actual = match backend(
        d,
        state,
        if group[1..] == [1, 1] && groups[1..] == [1, 1] {
            Execution::Compute {
                source: &source,
                constants: &cb,
                structured: &input,
                initial_uav: &initial,
                group_width: group[0] as usize,
                groups: groups[0] as usize,
            }
        } else {
            Execution::Compute3d {
                source: &source,
                constants: &cb,
                structured: &input,
                initial_uav: &initial,
                group: group.map(|n| n as usize),
                groups: groups.map(|n| n as usize),
            }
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
    record_compute_statistics(d, context, group, groups)?;
    Ok(S_OK)
}

fn dispatch_slots(
    d: &mut D3d11,
    state: &ServicesState,
    context: u64,
    groups: [u32; 3],
) -> Result<u64, u64> {
    let bindings = d.context(context)?;
    let cs = &shader(d, bindings.cs.shader, ShaderStage::Compute)?.shader;
    let sampled = uses_sampled_resources(cs);
    if groups.iter().any(|&n| n > 65535)
        || !sampled && bindings.cs.samplers.iter().any(|&id| id != 0)
    {
        return Err(E_NOTIMPL);
    }
    let group = cs.thread_group_size().ok_or(E_INVALIDARG)?;
    let counter_mask = xenora_dxbc::interp::compute_counter_mask(cs).map_err(|_| E_INVALIDARG)?;
    if sampled && counter_mask != 0 {
        return Err(E_NOTIMPL);
    }
    let sampled_textures = if sampled {
        Some(bound_stage_textures(d, state, cs, &bindings.cs, &mut 0)?)
    } else {
        None
    };
    let sampling = sampled_textures
        .as_ref()
        .map(|textures| {
            stage_graphics_sampling(textures, bound_stage_samplers(d, cs, &bindings.cs)?)
        })
        .transpose()?;
    let counter_views = bindings.uavs;
    let mut constants: [Vec<u32>; 8] = std::array::from_fn(|_| Vec::new());
    let mut structured: [Vec<u32>; 8] = std::array::from_fn(|_| Vec::new());
    let mut initial_uavs: [Vec<u32>; 8] = std::array::from_fn(|_| Vec::new());
    let mut outputs = std::array::from_fn::<_, 8, _>(|_| None);
    for slot in 0..8 {
        constants[slot] = constant_data(
            d,
            state,
            constant_words_for(cs, slot)?,
            bindings.cs.constants[slot],
            bindings.cs.constant_ranges[slot],
        )?;
        if declares_buffer_srv(cs, slot) {
            structured[slot] = bound_buffer_srv(d, state, cs, slot, bindings.cs.resources[slot])?;
        }
        if declares_slot(cs, 157, slot) || declares_slot(cs, 158, slot) {
            let uav = view(d, bindings.uavs[slot])?;
            let ResourceDesc::Buffer(desc) = d.resource(uav.resource)?.desc else {
                return Err(E_INVALIDARG);
            };
            let raw = declares_slot(cs, 157, slot)
                && uav.desc.format == 39
                && uav.desc.flags == 1
                && desc.misc_flags & 0x20 != 0;
            let structured_uav = declares_slot(cs, 158, slot)
                && uav.desc.format == 0
                && matches!(uav.desc.flags, 0 | 2 | 4)
                && desc.misc_flags & 0x40 != 0
                && Some(desc.structure_byte_stride) == declared_stride(cs, 158, slot);
            if !raw && !structured_uav {
                return Err(E_INVALIDARG);
            }
            let backing = read_resource_bytes(d, state, uav.resource)?;
            let range = subrange(d, bindings.uavs[slot], &backing)?;
            initial_uavs[slot] = words(&backing[range.clone()])?;
            if counter_mask & (1 << slot) != 0 {
                if uav.desc.flags != 4 {
                    return Err(E_INVALIDARG);
                }
                initial_uavs[slot].push(uav.counter.ok_or(E_INVALIDARG)?);
            }
            outputs[slot] = Some((uav.resource, backing, range));
        }
    }
    let constants = std::array::from_fn(|slot| constants[slot].as_slice());
    let structured = std::array::from_fn(|slot| structured[slot].as_slice());
    let initial_uavs = std::array::from_fn(|slot| initial_uavs[slot].as_slice());
    let expected = if let Some(sampling) = &sampling {
        xenora_dxbc::interp::execute_compute_slots_sampled(
            cs,
            constants,
            structured,
            initial_uavs,
            groups,
            sampling,
        )
    } else if counter_mask == 0 {
        xenora_dxbc::interp::execute_compute_slots(cs, constants, structured, initial_uavs, groups)
    } else {
        xenora_dxbc::interp::execute_compute_counter_slots(
            cs,
            constants,
            structured,
            initial_uavs,
            groups,
        )
    }
    .map_err(|error| {
        eprintln!("D3D11 multi-slot compute refused: {error}");
        E_INVALIDARG
    })?;
    let constant_words = constants.map(<[u32]>::len);
    let structured_words = structured.map(<[u32]>::len);
    let uav_words = initial_uavs.map(<[u32]>::len);
    let source = if let Some(sampling) = &sampling {
        let lod = sampling
            .samplers
            .map(|sampler| sampler.map_or_else(SamplerLod::default, |sampler| sampler.lod));
        xenora_dxbc::msl::compute_msl_slots_sampled(
            cs,
            constant_words,
            structured_words,
            uav_words,
            groups,
            &lod,
        )
    } else if counter_mask == 0 {
        xenora_dxbc::msl::compute_msl_slots(cs, constant_words, structured_words, uav_words, groups)
    } else {
        xenora_dxbc::msl::compute_msl_counter_slots(
            cs,
            constant_words,
            structured_words,
            uav_words,
            groups,
        )
    }
    .map_err(|_| E_INVALIDARG)?;
    let request = if let Some(sampling) = &sampling {
        Execution::ComputeSampled {
            source: &source,
            constants: &constants,
            structured: &structured,
            initial_uavs: &initial_uavs,
            group: group.map(|n| n as usize),
            groups: groups.map(|n| n as usize),
            sampling,
        }
    } else {
        Execution::ComputeSlots {
            source: &source,
            constants: &constants,
            structured: &structured,
            initial_uavs: &initial_uavs,
            group: group.map(|n| n as usize),
            groups: groups.map(|n| n as usize),
        }
    };
    let actual = match backend(d, state, request)? {
        None => expected,
        Some(ExecutionResult::ComputeSlots(actual)) if actual == expected => actual,
        Some(_) => return Err(E_FAIL),
    };
    let mut updated_counters = [None; 8];
    for (slot, (output, mut result)) in outputs.into_iter().zip(actual).enumerate() {
        if let Some((resource, mut backing, range)) = output {
            if counter_mask & (1 << slot) != 0 {
                updated_counters[slot] = result.pop();
            }
            backing[range].copy_from_slice(&bytes(&result));
            write_resource_bytes(d, state, resource, &backing)?;
        }
    }
    for (slot, count) in updated_counters.into_iter().enumerate() {
        if let Some(count) = count {
            let Some(Kind::View(view)) = d
                .live_mut(counter_views[slot])
                .map(|object| &mut object.kind)
            else {
                return Err(E_INVALIDARG);
            };
            view.counter = Some(count);
        }
    }
    record_compute_statistics(d, context, group, groups)?;
    Ok(S_OK)
}

fn record_compute_statistics(
    d: &mut D3d11,
    context: u64,
    group: [u32; 3],
    groups: [u32; 3],
) -> Result<(), u64> {
    let invocations = group
        .into_iter()
        .chain(groups)
        .try_fold(1u64, |total, n| total.checked_mul(u64::from(n)))
        .ok_or(E_INVALIDARG)?;
    let mut counters = [0; 11];
    counters[10] = invocations;
    super::queries::add_pipeline(d, context, counters)
}

pub(super) fn generate_mips(d: &mut D3d11, state: &ServicesState, id: u64) -> Result<u64, u64> {
    let srv = view(d, id)?;
    let resource_id = srv.resource;
    let view_desc = srv.desc;
    let resource = d.resource(resource_id)?;
    let ResourceDesc::Texture2d(texture) = resource.desc else {
        return Err(E_INVALIDARG);
    };
    let mut staging = super::resources::Resource {
        desc: resource.desc,
        bytes: read_resource_bytes(d, state, resource_id)?,
        mapped: resource.mapped.clone(),
    };
    staging.generate_mips(view_desc)?;
    let format = color_format(view_desc.format)?;
    let levels = view_desc.num_elements as usize;
    if levels > 1 {
        let slice_end = view_desc
            .first_slice
            .checked_add(view_desc.slice_count)
            .ok_or(E_INVALIDARG)?;
        for slice in view_desc.first_slice..slice_end {
            let first_subresource = slice
                .checked_mul(texture.mip_levels)
                .and_then(|index| index.checked_add(view_desc.first_element))
                .ok_or(E_INVALIDARG)?;
            let base_layout = staging.subresource(first_subresource)?;
            let mut expected = Vec::with_capacity(levels);
            for mip in 0..levels {
                let layout = staging.subresource(
                    first_subresource
                        .checked_add(mip as u32)
                        .ok_or(E_INVALIDARG)?,
                )?;
                let mut bytes = staging.bytes[layout.offset..layout.offset + layout.len].to_vec();
                if view_desc.format == 87 {
                    for pixel in bytes.as_chunks_mut::<4>().0 {
                        pixel.swap(0, 2);
                    }
                }
                expected.push(bytes);
            }
            match backend(
                d,
                state,
                Execution::GenerateMips {
                    format,
                    width: base_layout.width as usize,
                    height: base_layout.height as usize,
                    base: &expected[0],
                    levels,
                },
            )? {
                None => {}
                Some(ExecutionResult::MipChain(actual)) if actual == expected => {}
                Some(_) => {
                    eprintln!("D3D11 native mip generation disagreed with CPU reference");
                    return Err(E_FAIL);
                }
            }
        }
    }
    write_resource_bytes(d, state, resource_id, &staging.bytes)?;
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

fn address_mode(desc: &[u8], offset: usize) -> Result<AddressMode, u64> {
    match word(desc, offset) {
        1 => Ok(AddressMode::Wrap),
        2 => Ok(AddressMode::Mirror),
        3 => Ok(AddressMode::Clamp),
        4 => {
            let color = [28, 32, 36, 40].map(|offset| f32::from_bits(word(desc, offset)));
            let border = if color == [0.0; 4] {
                BorderColor::TransparentBlack
            } else if color == [0.0, 0.0, 0.0, 1.0] {
                BorderColor::OpaqueBlack
            } else if color == [1.0; 4] {
                BorderColor::OpaqueWhite
            } else {
                return Err(E_NOTIMPL);
            };
            Ok(AddressMode::Border(border))
        }
        5 => Ok(AddressMode::MirrorOnce),
        _ => Err(E_INVALIDARG),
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
    let filter = match word(desc, 0) & !0x80 {
        0 | 1 => Filter::Point,
        0x14 | 0x15 => Filter::Linear,
        _ => return Err(E_NOTIMPL),
    };
    Ok(SamplerState {
        filter,
        address_u: address_mode(desc, 4)?,
        address_v: address_mode(desc, 8)?,
    })
}

fn sampler_lod(d: &D3d11, id: u64) -> Result<SamplerLod, u64> {
    if id == 0 {
        return Ok(SamplerLod::default());
    }
    let StateDesc::Sampler(desc) = state_desc(d, id)? else {
        return Err(E_INVALIDARG);
    };
    // The admitted min/mag filters are identical. Negative LODs and
    // infinities can be normalized to the available nonnegative mip range.
    let clamp = |offset| f32::from_bits(word(desc, offset)).clamp(0.0, f32::MAX);
    Ok(SamplerLod {
        bias: f32::from_bits(word(desc, 16)),
        minimum: clamp(44),
        maximum: clamp(48),
    })
}

fn sampled_textures(
    d: &D3d11,
    state: &ServicesState,
    resource_view: u64,
) -> Result<Vec<Texture>, u64> {
    let view = view(d, resource_view)?;
    if view.desc.dimension != 4 {
        return Err(E_INVALIDARG);
    }
    let resource = d.resource(view.resource)?;
    let bytes = read_resource_bytes(d, state, view.resource)?;
    let end = view
        .desc
        .first_element
        .checked_add(view.desc.num_elements)
        .ok_or(E_INVALIDARG)?;
    let mut levels = Vec::with_capacity(view.desc.num_elements as usize);
    let mut decoded_bytes = 0usize;
    for mip in view.desc.first_element..end {
        let layout = resource.subresource(mip)?;
        decoded_bytes = decoded_bytes
            .checked_add(layout.width as usize * layout.height as usize * 4)
            .ok_or(E_INVALIDARG)?;
        if decoded_bytes > super::resources::MAX_RESOURCE_BYTES {
            return Err(super::E_OUTOFMEMORY);
        }
        let (width, height, rgba8) = resource.sampled_rgba8(&bytes, mip)?;
        levels.push(Texture {
            width,
            height,
            rgba8,
        });
    }
    Ok(levels)
}

fn mip_filter(d: &D3d11, id: u64, mip_count: usize) -> Result<Filter, u64> {
    if id == 0 {
        return Ok(Filter::Linear);
    }
    let StateDesc::Sampler(desc) = state_desc(d, id)? else {
        return Err(E_INVALIDARG);
    };
    if mip_count > 1
        && (f32::from_bits(word(desc, 16)) != 0.0
            || f32::from_bits(word(desc, 48)) < (mip_count - 1) as f32)
    {
        return Err(E_NOTIMPL);
    }
    Ok(if word(desc, 0) & 1 == 0 {
        Filter::Point
    } else {
        Filter::Linear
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

fn graphics_uses_slots(shader: &Shader) -> bool {
    shader
        .instructions
        .iter()
        .any(|instruction| match instruction.opcode {
            88 | 90 => {
                let slot = instruction
                    .operands
                    .first()
                    .and_then(|operand| operand.indices.first())
                    .and_then(|index| index.immediate);
                slot.is_some_and(|slot| slot > 0)
                    || instruction.opcode == 88 && (instruction.controls >> 11) & 0xf != 3
            }
            61 | 73 | 74 | 109 => true,
            _ => false,
        })
}

enum BoundGraphicsTexture {
    Rgba8(Vec<Texture>),
    Depth {
        width: usize,
        height: usize,
        words: Vec<u32>,
    },
    Dimensional(DimensionalTexture),
    Formatted(FormattedTexture),
}

fn sampled_depth(
    d: &D3d11,
    state: &ServicesState,
    id: u64,
) -> Result<(usize, usize, Vec<u32>), u64> {
    let srv = view(d, id)?;
    let resource = d.resource(srv.resource)?;
    let ResourceDesc::Texture2d(desc) = resource.desc else {
        return Err(E_INVALIDARG);
    };
    if srv.desc.format != 41
        || srv.desc.num_elements != 1
        || srv.desc.dimension != 4
        || desc.array_size != 1
        || srv.desc.first_slice != 0
        || srv.desc.slice_count != 1
        || !matches!(desc.format, 39 | 41)
    {
        return Err(E_INVALIDARG);
    }
    let layout = resource.subresource(srv.desc.first_element)?;
    let data = read_resource_bytes(d, state, srv.resource)?;
    let data = words(&data[layout.offset..layout.offset + layout.len])?;
    Ok((layout.width as usize, layout.height as usize, data))
}

fn bound_stage_textures(
    d: &D3d11,
    state: &ServicesState,
    shader: &Shader,
    b: &StageBindings,
    decoded_bytes: &mut usize,
) -> Result<[Option<BoundGraphicsTexture>; 8], u64> {
    let mut textures = std::array::from_fn(|_| None);
    for (slot, destination) in textures.iter_mut().enumerate() {
        let Some(declaration) = declaration_for(shader, 88, slot) else {
            continue;
        };
        if (declaration.controls >> 11) & 31 == 1 {
            continue;
        }
        let srv = view(d, b.resources[slot])?;
        let comparison = shader.instructions.iter().any(|instruction| {
            matches!(instruction.opcode, 70 | 71)
                && instruction
                    .operands
                    .get(2)
                    .and_then(|operand| operand.indices.first())
                    .and_then(|index| index.immediate)
                    == Some(slot as u64)
        });
        let texture = if comparison {
            let (width, height, words) = sampled_depth(d, state, b.resources[slot])?;
            BoundGraphicsTexture::Depth {
                width,
                height,
                words,
            }
        } else if matches!(
            srv.desc.format,
            61 | 41 | 10 | 26 | 95 | 96 | 81 | 84 | 72 | 75 | 78 | 99
        ) {
            let resource = d.resource(srv.resource)?;
            let bytes = read_resource_bytes(d, state, srv.resource)?;
            BoundGraphicsTexture::Formatted(resource.sampled_formatted(&bytes, srv.desc)?)
        } else if srv.desc.dimension == 4 {
            BoundGraphicsTexture::Rgba8(sampled_textures(d, state, b.resources[slot])?)
        } else {
            let resource = d.resource(srv.resource)?;
            let bytes = read_resource_bytes(d, state, srv.resource)?;
            BoundGraphicsTexture::Dimensional(resource.sampled_dimensional(&bytes, srv.desc)?)
        };
        let size = match &texture {
            BoundGraphicsTexture::Rgba8(levels) => {
                levels.iter().map(|level| level.rgba8.len()).sum::<usize>()
            }
            BoundGraphicsTexture::Depth { words, .. } => words.len() * 4,
            BoundGraphicsTexture::Formatted(texture) => texture
                .levels
                .iter()
                .map(|level| level.bytes.len())
                .sum::<usize>(),
            BoundGraphicsTexture::Dimensional(texture) => texture
                .levels
                .iter()
                .map(|level| level.rgba8.len())
                .sum::<usize>(),
        };
        *decoded_bytes = decoded_bytes
            .checked_add(size)
            .ok_or(super::E_OUTOFMEMORY)?;
        if *decoded_bytes > super::MAX_RESOURCE_TOTAL {
            return Err(super::E_OUTOFMEMORY);
        }
        *destination = Some(texture);
    }
    Ok(textures)
}

fn bound_stage_samplers(
    d: &D3d11,
    shader: &Shader,
    b: &StageBindings,
) -> Result<[Option<GraphicsSampler>; 8], u64> {
    let mut samplers = [None; 8];
    for (slot, destination) in samplers.iter_mut().enumerate() {
        let declaration = shader.instructions.iter().find(|instruction| {
            instruction.opcode == 90
                && instruction
                    .operands
                    .first()
                    .and_then(|operand| operand.indices.first())
                    .and_then(|index| index.immediate)
                    == Some(slot as u64)
        });
        let Some(declaration) = declaration else {
            continue;
        };
        let id = b.samplers[slot];
        let comparison = declaration.controls == 0x800;
        let (compare_func, address_w) = if id == 0 {
            if comparison {
                return Err(E_INVALIDARG);
            }
            (None, AddressMode::Clamp)
        } else {
            let StateDesc::Sampler(desc) = state_desc(d, id)? else {
                return Err(E_INVALIDARG);
            };
            if (word(desc, 0) & 0x180) != if comparison { 0x80 } else { 0 } {
                return Err(E_INVALIDARG);
            }
            (
                if comparison {
                    Some(compare(word(desc, 24))?)
                } else {
                    None
                },
                address_mode(desc, 12)?,
            )
        };
        *destination = Some(GraphicsSampler {
            state: sampler_state(d, id)?,
            mip_filter: mip_filter(d, id, 1)?,
            compare: compare_func,
            address_w,
            lod: sampler_lod(d, id)?,
        });
    }
    Ok(samplers)
}

fn bound_graphics_buffers(
    d: &D3d11,
    state: &ServicesState,
    shader: &Shader,
    stage: &StageBindings,
) -> Result<[Vec<u32>; 8], u64> {
    let mut buffers: [Vec<u32>; 8] = std::array::from_fn(|_| Vec::new());
    for (slot, words) in buffers.iter_mut().enumerate() {
        if declares_buffer_srv(shader, slot) {
            *words = bound_buffer_srv(d, state, shader, slot, stage.resources[slot])?;
        }
    }
    Ok(buffers)
}

fn bound_graphics_constants(
    d: &D3d11,
    state: &ServicesState,
    shader: &Shader,
    bindings: &StageBindings,
) -> Result<[Vec<u32>; 8], u64> {
    let mut buffers: [Vec<u32>; 8] = std::array::from_fn(|_| Vec::new());
    for (slot, bytes) in buffers.iter_mut().enumerate() {
        *bytes = constant_data(
            d,
            state,
            constant_words_for(shader, slot)?,
            bindings.constants[slot],
            bindings.constant_ranges[slot],
        )?;
    }
    Ok(buffers)
}

fn stage_graphics_sampling<'a>(
    textures: &'a [Option<BoundGraphicsTexture>; 8],
    samplers: [Option<GraphicsSampler>; 8],
) -> Result<GraphicsStageSampling<'a>, u64> {
    let mut slots = [None; 8];
    for (slot, texture) in textures.iter().enumerate() {
        slots[slot] = match texture {
            None => None,
            Some(BoundGraphicsTexture::Rgba8(levels)) => {
                let (base, mip_levels) = levels.split_first().ok_or(E_INVALIDARG)?;
                Some(GraphicsTexture::Rgba8 { base, mip_levels })
            }
            Some(BoundGraphicsTexture::Depth {
                width,
                height,
                words,
            }) => Some(GraphicsTexture::Depth32(DepthSampleTexture {
                width: *width,
                height: *height,
                words,
            })),
            Some(BoundGraphicsTexture::Formatted(texture)) => {
                Some(GraphicsTexture::Formatted(texture))
            }
            Some(BoundGraphicsTexture::Dimensional(texture)) => {
                Some(GraphicsTexture::Dimensional(texture))
            }
        };
    }
    Ok(GraphicsStageSampling {
        textures: slots,
        samplers,
    })
}

fn raster_state(d: &D3d11, b: &Bindings, use_slots: bool) -> Result<(RasterState, bool), u64> {
    let [viewport] = b.viewports.as_slice() else {
        return Err(E_NOTIMPL);
    };
    let (cull, wireframe, front_counter_clockwise, scissor) = if b.rasterizer == 0 {
        (CullMode::Back, false, false, None)
    } else {
        let StateDesc::Rasterizer(desc) = state_desc(d, b.rasterizer)? else {
            return Err(E_INVALIDARG);
        };
        let wireframe = word(desc, 0) == 2;
        // D3D11.3 §15.14: the two line-mode flags have no effect on solid
        // single-sample triangles. Wireframe currently admits aliased lines.
        if word(desc, 24) != 1 || (wireframe && (word(desc, 32) != 0 || word(desc, 36) != 0)) {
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
        (cull, wireframe, word(desc, 8) != 0, scissor)
    };
    let (depth_compare, depth_write) = if b.depth_target == 0 {
        (None, false)
    } else if b.depth_stencil == 0 {
        (Some(Compare::Less), true)
    } else {
        let StateDesc::DepthStencil(desc) = state_desc(d, b.depth_stencil)? else {
            return Err(E_INVALIDARG);
        };
        if word(desc, 0) == 0 {
            (None, false)
        } else {
            (Some(compare(word(desc, 8))?), word(desc, 4) != 0)
        }
    };
    let blend = blend_state(d, b, 0)?;
    Ok((
        RasterState {
            viewport: *viewport,
            scissor,
            cull,
            front_counter_clockwise,
            depth_compare,
            depth_write,
            blend,
            sampler: sampler_state(d, if use_slots { 0 } else { b.ps.samplers[0] })?,
        },
        wireframe,
    ))
}

fn blend_state(d: &D3d11, b: &Bindings, slot: usize) -> Result<BlendState, u64> {
    Ok(if b.blend == 0 {
        BlendState {
            enabled: false,
            write_mask: 15,
            alpha: AlphaBlend::OneZero,
        }
    } else {
        let desc = state_desc(d, b.blend)?.blend_bytes().ok_or(E_INVALIDARG)?;
        if word(desc, 0) != 0 {
            return Err(E_NOTIMPL);
        }
        let offset = if word(desc, 4) != 0 { 8 + slot * 32 } else { 8 };
        let desc = &desc[offset..offset + 32];
        let enabled = word(desc, 0) != 0;
        let alpha = if enabled {
            if word(desc, 4) != 5
                || word(desc, 8) != 6
                || word(desc, 12) != 1
                || word(desc, 24) != 1
            {
                return Err(E_NOTIMPL);
            }
            match (word(desc, 16), word(desc, 20)) {
                (2, 1) => AlphaBlend::OneZero,
                (5, 6) => AlphaBlend::SrcAlphaInvSrcAlpha,
                _ => return Err(E_NOTIMPL),
            }
        } else {
            AlphaBlend::OneZero
        };
        BlendState {
            enabled,
            write_mask: desc[28],
            alpha,
        }
    })
}

fn raster_bias(d: &D3d11, b: &Bindings) -> Result<Option<RasterBias>, u64> {
    if b.rasterizer == 0 || b.depth_target == 0 {
        return Ok(None);
    }
    let StateDesc::Rasterizer(desc) = state_desc(d, b.rasterizer)? else {
        return Err(E_INVALIDARG);
    };
    let bias = RasterBias {
        constant: word(desc, 12) as i32,
        clamp: f32::from_bits(word(desc, 16)),
        slope_scaled: f32::from_bits(word(desc, 20)),
    };
    Ok((bias.constant != 0 || bias.slope_scaled != 0.0).then_some(bias))
}

fn stencil_state(d: &D3d11, b: &Bindings) -> Result<Option<StencilState>, u64> {
    if b.depth_stencil == 0 || b.depth_target == 0 {
        return Ok(None);
    }
    let StateDesc::DepthStencil(desc) = state_desc(d, b.depth_stencil)? else {
        return Err(E_INVALIDARG);
    };
    if word(desc, 12) == 0 {
        return Ok(None);
    }
    fn operation(value: u32) -> Result<StencilOp, u64> {
        Ok(match value {
            1 => StencilOp::Keep,
            2 => StencilOp::Zero,
            3 => StencilOp::Replace,
            4 => StencilOp::IncrementSaturate,
            5 => StencilOp::DecrementSaturate,
            6 => StencilOp::Invert,
            7 => StencilOp::Increment,
            8 => StencilOp::Decrement,
            _ => return Err(E_INVALIDARG),
        })
    }
    fn face(desc: &[u8], offset: usize) -> Result<StencilFace, u64> {
        Ok(StencilFace {
            fail: operation(word(desc, offset))?,
            depth_fail: operation(word(desc, offset + 4))?,
            pass: operation(word(desc, offset + 8))?,
            compare: compare(word(desc, offset + 12))?,
        })
    }
    Ok(Some(StencilState {
        reference: b.stencil_ref as u8,
        read_mask: desc[16],
        write_mask: desc[17],
        front: face(desc, 20)?,
        back: face(desc, 36)?,
    }))
}

// D3D11.3 Functional Specification §§8.4.2, 8.6.2, 8.16, 8.18:
// fetched addresses include draw base offsets, but shader-visible IDs do not.
// https://microsoft.github.io/DirectX-Specs/d3d/archive/D3D11_3_FunctionalSpec.htm
struct VertexIndex {
    fetch: usize,
    system: u32,
}

fn vertex_indices(
    d: &D3d11,
    state: &ServicesState,
    b: &Bindings,
    count: u32,
    start: u32,
    base: i32,
    indexed: bool,
) -> Result<Vec<VertexIndex>, u64> {
    if !indexed {
        return (0..count)
            .map(|index| {
                start
                    .checked_add(index)
                    .map(|v| VertexIndex {
                        fetch: v as usize,
                        system: index,
                    })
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
            if (size == 2 && value == u16::MAX.into()) || value == u32::MAX {
                return Err(E_NOTIMPL); // strip-cut restart is outside triangle-list profile
            }
            let fetch =
                usize::try_from(i64::from(value) + i64::from(base)).map_err(|_| E_INVALIDARG)?;
            Ok(VertexIndex {
                fetch,
                system: value,
            })
        })
        .collect()
}

fn write_vertex_components(register: &mut [f32; 4], value: [f32; 4], mask: u8) {
    for ((_, channel), source) in register
        .iter_mut()
        .enumerate()
        .filter(|(index, _)| mask & (1 << index) != 0)
        .zip(value)
    {
        *channel = source;
    }
}

type VertexStreams = [Vec<[f32; 4]>; 8];

fn gather_vertices(
    d: &D3d11,
    state: &ServicesState,
    b: &Bindings,
    vs: &ShaderObject,
    ids: &[VertexIndex],
    instance: usize,
    start_instance: usize,
) -> Result<VertexStreams, u64> {
    let user_count = vs
        .signature
        .iter()
        .filter(|parameter| !matches!(parameter.system_value, 6 | 8))
        .count();
    let mut streams = std::array::from_fn(|_| vec![[0., 0., 0., 1.]; ids.len()]);
    if b.layout == 0 && user_count == 0 {
        return Ok(streams);
    }
    let Some(Kind::InputLayout(layout)) = d.live(b.layout).map(|o| &o.kind) else {
        return Err(E_INVALIDARG);
    };
    if layout.signature != vs.signature {
        return Err(E_INVALIDARG);
    }
    if layout.elements.len() != user_count || layout.elements.len() > MAX_INPUT_ELEMENTS as usize {
        return Err(E_NOTIMPL);
    }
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
        let (_, _, width, _) = vertex_format(element.format).ok_or(E_NOTIMPL)?;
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
            let index = match element.instance_step_rate {
                None => id.fetch,
                Some(0) => start_instance,
                Some(rate) => start_instance
                    .checked_add(instance / rate as usize)
                    .ok_or(E_INVALIDARG)?,
            };
            let offset = index
                .checked_mul(binding.stride as usize)
                .and_then(|n| n.checked_add(binding.offset as usize))
                .and_then(|n| n.checked_add(element.aligned_byte_offset as usize))
                .ok_or(E_INVALIDARG)?;
            let value = vertex_value(data.get(offset..).ok_or(E_INVALIDARG)?, element.format)?;
            write_vertex_components(out, value, element.component_mask);
        }
    }
    Ok(streams)
}

fn validate_link(vertex: &ShaderObject, pixel: &ShaderObject) -> Result<(), u64> {
    // Vertex o0 is position; o1..o8 link to pixel v0..v7. Verify the
    // actual signature metadata before submitting the same pair to CPU/Metal.
    if !vertex.outputs.iter().any(|output| {
        output.register == 0
            && output.system_value == 1
            && output.component_type == 3
            && output.mask == 15
    }) {
        return Err(E_INVALIDARG);
    }
    let user_inputs: Vec<_> = pixel
        .signature
        .iter()
        .filter(|input| input.system_value == 0)
        .collect();
    if user_inputs.len() > 8
        || pixel.signature.iter().any(|input| {
            input.system_value != 0
                && (input.system_value != 9
                    || input.register > 8
                    || input.mask != 1
                    || input.component_type != 1)
        })
    {
        return Err(E_NOTIMPL);
    }
    if user_inputs.iter().any(|input| {
        input.register >= 8
            || !vertex.outputs.iter().any(|output| {
                output.register == input.register + 1
                    && output.system_value == 0
                    && output.semantic_index == input.semantic_index
                    && output.name.eq_ignore_ascii_case(&input.name)
                    && output.component_type == input.component_type
                    && output.mask & input.mask == input.mask
            })
    }) {
        return Err(E_INVALIDARG);
    }
    let declared_front = pixel
        .shader
        .instructions
        .iter()
        .find(|ins| matches!(ins.opcode, 99 | 100))
        .and_then(|ins| ins.operands.first())
        .and_then(|operand| operand.indices.first())
        .and_then(|index| index.immediate);
    let face_inputs: Vec<_> = pixel
        .signature
        .iter()
        .filter(|input| input.system_value == 9)
        .collect();
    if face_inputs.len() != usize::from(declared_front.is_some())
        || face_inputs
            .first()
            .is_some_and(|input| Some(u64::from(input.register)) != declared_front)
    {
        return Err(E_INVALIDARG);
    }
    let color_outputs: Vec<_> = pixel
        .outputs
        .iter()
        .filter(|output| output.system_value == 64)
        .collect();
    let depth_output = pixel
        .outputs
        .iter()
        .filter(|output| output.system_value == 65)
        .count();
    let writes_depth = pixel_writes_depth(&pixel.shader).map_err(|_| E_INVALIDARG)?;
    if color_outputs.len() > 4
        || depth_output != usize::from(writes_depth)
        || color_outputs.len() + depth_output != pixel.outputs.len()
        || color_outputs.iter().enumerate().any(|(slot, output)| {
            output.register != slot as u32 || output.semantic_index != slot as u32
        })
    {
        return Err(E_INVALIDARG);
    }
    Ok(())
}

fn vertex_layout_factorable(
    positions: &[[f32; 4]],
    auxiliary: &[[f32; 4]],
    extra: &[[[f32; 4]; 6]],
    vertices_per_instance: usize,
) -> bool {
    let count = positions.len();
    if vertices_per_instance == 0
        || !count.is_multiple_of(vertices_per_instance)
        || auxiliary.len() != count
        || !extra.is_empty() && extra.len() != count
    {
        return false;
    }
    (0..8).all(|register| {
        let words = |row: usize| {
            match register {
                0 => positions[row],
                1 => auxiliary[row],
                _ if extra.is_empty() => [0.; 4],
                _ => extra[row][register - 2],
            }
            .map(f32::to_bits)
        };
        (0..count).all(|row| words(row) == words(row % vertices_per_instance))
            || (0..count)
                .all(|row| words(row) == words(row / vertices_per_instance * vertices_per_instance))
    })
}

#[allow(clippy::too_many_arguments)]
fn graphics_source(
    vertex: &Shader,
    pixel: &Shader,
    count: u32,
    instances: u32,
    sampling: Option<&GraphicsSampling<'_>>,
    vertex_sampling: Option<&GraphicsStageSampling<'_>>,
    buffers: &GraphicsBufferBindings<'_>,
    uavs: &GraphicsUavBindings<'_>,
    native_layout: bool,
) -> Result<String, u64> {
    let lod = sampling.map_or([SamplerLod::default(); 8], |sampling| {
        sampling
            .samplers
            .map(|sampler| sampler.map_or_else(SamplerLod::default, |sampler| sampler.lod))
    });
    let vertex_lod = vertex_sampling.map_or([SamplerLod::default(); 8], |sampling| {
        sampling
            .samplers
            .map(|sampler| sampler.map_or_else(SamplerLod::default, |sampler| sampler.lod))
    });
    graphics_msl_bound_with_stage_uavs(
        vertex,
        pixel,
        (instances > 1).then_some(count as usize),
        &vertex_lod,
        &lod,
        native_layout,
        buffers.vertex.map(<[u32]>::len),
        buffers.pixel.map(<[u32]>::len),
        uavs.pixel.map(<[u32]>::len),
    )
    .map_err(|_| E_INVALIDARG)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw(
    d: &mut D3d11,
    state: &ServicesState,
    context: u64,
    count: u32,
    start: u32,
    base_vertex: i32,
    indexed: bool,
    start_instance: u32,
    instances: u32,
) -> Result<u64, u64> {
    let b = d.context(context)?;
    if count == 0 {
        return Ok(S_OK);
    }
    let vs = shader(d, b.vs.shader, ShaderStage::Vertex)?;
    let ps_object = shader(d, b.ps.shader, ShaderStage::Pixel)?;
    let ps = &ps_object.shader;
    let mut formatted = false;
    for id in b.render_targets.iter().copied().filter(|&id| id != 0) {
        let format = view(d, id)?.desc.format;
        color_format(format)?;
        formatted |= !matches!(format, 28 | 87);
    }
    let extended_texture =
        if declaration_for(ps, 88, 0).is_some_and(|decl| (decl.controls >> 11) & 31 != 1) {
            let srv = view(d, b.ps.resources[0])?;
            (matches!(
                srv.desc.format,
                61 | 41 | 10 | 26 | 95 | 96 | 81 | 84 | 72 | 75 | 78 | 99
            ) && !declares(ps, 70)
                && !declares(ps, 71))
                || srv.desc.num_elements > 1 && declares(ps, 69)
        } else {
            false
        };
    let extended_constants = (1..8).any(|slot| declares_slot(&vs.shader, 89, slot))
        || (0..8).any(|slot| declares_slot(ps, 89, slot));
    let extended_inputs = vs
        .signature
        .iter()
        .any(|parameter| parameter.system_value == 0 && parameter.register >= 2);
    let extended_lod =
        b.ps.samplers
            .iter()
            .copied()
            .try_fold(false, |extended, id| {
                Ok::<_, u64>(extended || sampler_lod(d, id)? != SamplerLod::default())
            })?;
    let vertex_uses_sampling = uses_sampled_resources(&vs.shader);
    let uses_buffers = [&vs.shader, ps]
        .iter()
        .any(|shader| (0..8).any(|slot| declares_buffer_srv(shader, slot)));
    let uses_uavs = declares(ps, 157) || declares(ps, 158);
    let use_slots = uses_uavs
        || uses_buffers
        || vertex_uses_sampling
        || graphics_uses_slots(ps)
        || formatted
        || extended_texture
        || extended_constants
        || extended_inputs
        || extended_lod;
    if count > 1023
        || !count.is_multiple_of(3)
        || b.topology != 4
        || (!extended_constants
            && (!only_slot_zero(&b.vs.constants) || b.ps.constants.iter().any(|&id| id != 0)))
        || (!use_slots && (!only_slot_zero(&b.ps.resources) || !only_slot_zero(&b.ps.samplers)))
    {
        return Err(E_NOTIMPL);
    }
    if b.sample_mask & 1 == 0 {
        return Ok(S_OK);
    }
    let (raster, wireframe) = raster_state(d, b, use_slots)?;
    validate_link(vs, ps_object)?;
    let writes_depth = pixel_writes_depth(ps).map_err(|_| E_INVALIDARG)?;
    let color_output_count = ps_object
        .outputs
        .iter()
        .filter(|output| output.system_value == 64)
        .count();
    let stencil = stencil_state(d, b)?;
    let bias = raster_bias(d, b)?;
    let target_count = b
        .render_targets
        .iter()
        .rposition(|&id| id != 0)
        .map_or(0, |slot| slot + 1);
    if target_count > 4 || b.render_targets[..target_count].contains(&0) {
        return Err(E_NOTIMPL);
    }
    if uses_uavs
        && (0..target_count)
            .any(|slot| declares_slot(ps, 157, slot) || declares_slot(ps, 158, slot))
    {
        return Err(E_INVALIDARG);
    }
    let mut extras = Vec::new();
    let mut blends = Vec::new();
    let target = if target_count == 0 {
        None
    } else {
        Some(raster_target(d, b.render_targets[0])?)
    };
    let depth_target = if b.depth_target == 0 {
        None
    } else {
        Some(raster_target(d, b.depth_target)?)
    };
    let extent = target.or(depth_target).ok_or(E_INVALIDARG)?.layout;
    if extent.width > 2048 || extent.height > 2048 {
        return Err(E_NOTIMPL);
    }

    for slot in 1..target_count {
        let other = raster_target(d, b.render_targets[slot])?;
        if other.layout.width != extent.width || other.layout.height != extent.height {
            return Err(E_INVALIDARG);
        }
        let mut color = read_target(d, state, other)?;
        if other.format == 87 {
            for pixel in color.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        extras.push((other, color));
        blends.push(blend_state(d, b, slot)?);
    }
    let mut color = if let Some(target) = target {
        read_target(d, state, target)?
    } else if color_output_count == 0 {
        Vec::new()
    } else {
        // A color-output shader can run with no guest RTV. Its color
        // writes are unobservable; only the admitted depth target is kept.
        vec![0; extent.width as usize * extent.height as usize * 4]
    };
    if target.is_some_and(|target| target.format == 87) {
        for pixel in color.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
    }
    let depth = if let Some(depth) = depth_target {
        if depth.layout.width != extent.width || depth.layout.height != extent.height {
            return Err(E_INVALIDARG);
        }
        let format = match depth.format {
            40 => DepthFormat::D32Float,
            45 => DepthFormat::D24UnormS8,
            _ => return Err(E_INVALIDARG),
        };
        Some((depth, format, words(&read_target(d, state, depth)?)?))
    } else {
        None
    };
    let ids = vertex_indices(d, state, b, count, start, base_vertex, indexed)?;
    let uses_ids = vertex_uses_system_ids(&vs.shader).map_err(|_| E_INVALIDARG)?;
    // Expand the bounded instance stream before submitting a single native
    // and reference draw. A bad instance fetch cannot partially write an
    // earlier instance's attachments or increment the active queries.
    let total_vertices = (count as usize)
        .checked_mul(instances as usize)
        .ok_or(E_INVALIDARG)?;
    let mut positions = Vec::with_capacity(total_vertices);
    let mut auxiliary = Vec::with_capacity(total_vertices);
    let mut extra_vertex_registers = Vec::new();
    let mut system_ids = if uses_ids {
        Some(Vec::with_capacity(total_vertices))
    } else {
        None
    };
    for instance in 0..instances {
        let [vertices, attrs, v2, v3, v4, v5, v6, v7] = gather_vertices(
            d,
            state,
            b,
            vs,
            &ids,
            instance as usize,
            start_instance as usize,
        )?;
        positions.extend(vertices);
        auxiliary.extend(attrs);
        if extended_inputs {
            for index in 0..ids.len() {
                extra_vertex_registers.push([
                    v2[index], v3[index], v4[index], v5[index], v6[index], v7[index],
                ]);
            }
        }
        if let Some(metadata) = &mut system_ids {
            metadata.extend(ids.iter().map(|index| [index.system, instance]));
        }
    }
    let cb = if extended_constants {
        Vec::new()
    } else {
        constants(
            d,
            state,
            &vs.shader,
            b.vs.constants[0],
            b.vs.constant_ranges[0],
        )?
    };
    let vertex_constants = if extended_constants {
        bound_graphics_constants(d, state, &vs.shader, &b.vs)?
    } else {
        std::array::from_fn(|_| Vec::new())
    };
    let pixel_constants = if extended_constants {
        bound_graphics_constants(d, state, ps, &b.ps)?
    } else {
        std::array::from_fn(|_| Vec::new())
    };
    let mut decoded_bytes = 0;
    let slot_textures = if use_slots {
        Some(bound_stage_textures(
            d,
            state,
            ps,
            &b.ps,
            &mut decoded_bytes,
        )?)
    } else {
        None
    };
    let slot_sampling = if let Some(textures) = &slot_textures {
        let stage = stage_graphics_sampling(textures, bound_stage_samplers(d, ps, &b.ps)?)?;
        Some(GraphicsSampling {
            extra_vertex_registers: &extra_vertex_registers,
            textures: stage.textures,
            samplers: stage.samplers,
            vertex_constants: std::array::from_fn(|slot| vertex_constants[slot].as_slice()),
            pixel_constants: std::array::from_fn(|slot| pixel_constants[slot].as_slice()),
        })
    } else {
        None
    };
    let vertex_textures = if vertex_uses_sampling {
        Some(bound_stage_textures(
            d,
            state,
            &vs.shader,
            &b.vs,
            &mut decoded_bytes,
        )?)
    } else {
        None
    };
    let vertex_sampling = vertex_textures
        .as_ref()
        .map(|textures| {
            stage_graphics_sampling(textures, bound_stage_samplers(d, &vs.shader, &b.vs)?)
        })
        .transpose()?;
    let vertex_buffers = bound_graphics_buffers(d, state, &vs.shader, &b.vs)?;
    let pixel_buffers = bound_graphics_buffers(d, state, ps, &b.ps)?;
    let buffers = GraphicsBufferBindings {
        vertex: std::array::from_fn(|slot| vertex_buffers[slot].as_slice()),
        pixel: std::array::from_fn(|slot| pixel_buffers[slot].as_slice()),
    };
    let mut pixel_outputs = PixelUavSnapshots::read(d, state, ps, b)?;
    let uavs = pixel_outputs.bindings();
    let comparison = !use_slots && (declares(ps, 70) || declares(ps, 71));
    let shadow = if comparison {
        let (width, height, data) = sampled_depth(d, state, b.ps.resources[0])?;
        let StateDesc::Sampler(sampler) = state_desc(d, b.ps.samplers[0])? else {
            return Err(E_INVALIDARG);
        };
        if word(sampler, 0) & 0x180 != 0x80 {
            return Err(E_INVALIDARG);
        }
        Some((width, height, data, compare(word(sampler, 24))?))
    } else {
        if !use_slots && b.ps.samplers[0] != 0 {
            let StateDesc::Sampler(sampler) = state_desc(d, b.ps.samplers[0])? else {
                return Err(E_INVALIDARG);
            };
            if word(sampler, 0) & 0x180 != 0 {
                return Err(E_INVALIDARG);
            }
        }
        None
    };
    let shadow = shadow.as_ref().map(|(width, height, data, compare)| {
        (
            DepthSampleTexture {
                width: *width,
                height: *height,
                words: data,
            },
            *compare,
        )
    });
    let textures = if !use_slots && declares(ps, 88) && !comparison {
        sampled_textures(d, state, b.ps.resources[0])?
    } else {
        Vec::new()
    };
    let mip_filter = if use_slots {
        Filter::Point
    } else {
        mip_filter(d, b.ps.samplers[0], textures.len())?
    };
    let mip_levels = textures.get(1..).unwrap_or_default();
    let formatted_colors = if formatted {
        let mut colors = Vec::with_capacity(target_count);
        if let Some(target) = target {
            colors.push(FormattedColor {
                format: color_format(target.format)?,
                bytes: &color,
                blend: raster.blend,
            });
        }
        for ((target, bytes), blend) in extras.iter().zip(&blends) {
            colors.push(FormattedColor {
                format: color_format(target.format)?,
                bytes,
                blend: *blend,
            });
        }
        colors
    } else {
        Vec::new()
    };
    let native_layout = vertex_layout_factorable(
        &positions,
        &auxiliary,
        &extra_vertex_registers,
        count as usize,
    );
    let inputs = RasterInputs {
        vertices: &positions,
        auxiliary: &auxiliary,
        vertex_cbv: &cb,
        extent: [extent.width as usize, extent.height as usize],
        color: if formatted { &[] } else { &color },
        depth: depth.as_ref().map(|(_, format, words)| DepthAttachment {
            format: *format,
            words,
        }),
        texture: textures.first(),
    };
    if wireframe
        || target_count != 1
        || writes_depth
        || uses_ids
        || use_slots
        || stencil.is_some()
        || bias.is_some()
        || super::queries::has_occlusion(d, context)
        || super::queries::has_pipeline(d, context)
        || !mip_levels.is_empty()
        || declares(ps, 72)
        || shadow.is_some()
    {
        let additional_colors: Vec<&[u8]> =
            extras.iter().map(|(_, color)| color.as_slice()).collect();
        let sampling = if let Some((texture, compare)) = shadow {
            RasterSampling::Shadow { texture, compare }
        } else if !mip_levels.is_empty() || declares(ps, 72) {
            RasterSampling::Mips {
                levels: mip_levels,
                mip_filter,
            }
        } else {
            RasterSampling::Legacy
        };
        if formatted && slot_sampling.is_none() {
            return Err(E_FAIL);
        }
        let (expected, expected_uavs) = render_bound_extended_uavs(
            &vs.shader,
            ps,
            &inputs,
            &raster,
            RasterPassOptions {
                additional_colors: if formatted { &[] } else { &additional_colors },
                additional_blends: if formatted { &[] } else { &blends },
                stencil,
                sampling: if slot_sampling.is_some() {
                    RasterSampling::Legacy
                } else {
                    sampling
                },
                bias,
                ids: system_ids.as_deref(),
                slots: slot_sampling.as_ref(),
                formatted: formatted.then_some(formatted_colors.as_slice()),
                wireframe,
            },
            vertex_sampling.as_ref(),
            &buffers,
            &uavs,
        )
        .map_err(|error| {
            eprintln!("D3D11 MRT raster refused: {error}");
            E_INVALIDARG
        })?;
        let logical_statistics = expected.reference_statistics.ok_or(E_FAIL)?;
        let depth_bias = bias
            .zip(expected.effective_depth_bias_bits)
            .map(|(bias, raw)| (f32::from_bits(raw), bias.slope_scaled, bias.clamp));
        let source = graphics_source(
            &vs.shader,
            ps,
            count,
            instances,
            slot_sampling.as_ref(),
            vertex_sampling.as_ref(),
            &buffers,
            &uavs,
            native_layout,
        )?;
        let request = if uses_uavs {
            Execution::DrawWithUavs {
                source: &source,
                instance_count: instances as usize,
                inputs: &inputs,
                state: &raster,
                additional_colors: if formatted { &[] } else { &additional_colors },
                additional_blends: if formatted { &[] } else { &blends },
                formatted: formatted.then_some(formatted_colors.as_slice()),
                sampling: slot_sampling.as_ref().ok_or(E_FAIL)?,
                vertex_sampling: vertex_sampling.as_ref(),
                buffers: &buffers,
                uavs: &uavs,
                system_ids: system_ids.as_deref(),
            }
        } else if formatted {
            Execution::DrawFormatted {
                source: &source,
                instance_count: instances as usize,
                wireframe,
                inputs: &inputs,
                state: &raster,
                colors: &formatted_colors,
                stencil,
                sampling: slot_sampling.as_ref().ok_or(E_FAIL)?,
                vertex_sampling: vertex_sampling.as_ref(),
                buffers: &buffers,
                writes_depth,
                depth_bias,
                system_ids: system_ids.as_deref(),
            }
        } else if let Some(sampling) = slot_sampling.as_ref() {
            Execution::DrawSlots {
                source: &source,
                instance_count: instances as usize,
                wireframe,
                inputs: &inputs,
                state: &raster,
                additional_colors: &additional_colors,
                additional_blends: &blends,
                stencil,
                sampling,
                vertex_sampling: vertex_sampling.as_ref(),
                buffers: &buffers,
                writes_depth,
                depth_bias,
                system_ids: system_ids.as_deref(),
            }
        } else {
            Execution::DrawMrt {
                source: &source,
                instance_count: instances as usize,
                wireframe,
                inputs: &inputs,
                state: &raster,
                additional_colors: &additional_colors,
                additional_blends: &blends,
                stencil,
                mip_levels,
                mip_filter,
                shadow,
                writes_depth,
                depth_bias,
                system_ids: system_ids.as_deref(),
            }
        };
        let agrees = |actual: &MrtRasterResult| {
            actual.colors == expected.colors
                && actual.depth == expected.depth
                && actual.visible_fragments == expected.visible_fragments
                && actual.effective_depth_bias_bits == expected.effective_depth_bias_bits
        };
        let (result, result_uavs) = match backend(d, state, request)? {
            None => (expected, expected_uavs),
            Some(ExecutionResult::DrawMrt(actual)) if !uses_uavs && agrees(&actual) => {
                (actual, expected_uavs)
            }
            Some(ExecutionResult::DrawWithUavs(actual, uavs))
                if uses_uavs && agrees(&actual) && uavs == expected_uavs =>
            {
                (actual, uavs)
            }
            Some(_) => return Err(E_FAIL),
        };
        pixel_outputs.merge(result_uavs)?;
        let targets = target
            .into_iter()
            .chain(extras.iter().map(|(target, _)| *target));
        for (target, mut color) in targets.zip(result.colors) {
            if target.format == 87 {
                for pixel in color.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
            write_target(d, state, target, &color)?;
        }
        if let Some((target, _, _)) = depth {
            write_target(d, state, target, &bytes(&result.depth.ok_or(E_FAIL)?))?;
        }
        pixel_outputs.write(d, state)?;
        super::queries::add_visible(d, context, result.visible_fragments)?;
        let mut counters = [0; 11];
        counters[0] = positions.len() as u64;
        counters[1] = positions.len() as u64 / 3;
        counters[2] = logical_statistics.vertex_invocations;
        counters[5] = logical_statistics.clipper_invocations;
        counters[6] = logical_statistics.clipper_primitives;
        counters[7] = logical_statistics.pixel_invocations;
        super::queries::add_pipeline(d, context, counters)?;
        return Ok(S_OK);
    }
    let expected = render_bound(&vs.shader, ps, &inputs, &raster).map_err(|error| {
        eprintln!("D3D11 raster refused: {error}");
        E_INVALIDARG
    })?;
    let source = graphics_source(
        &vs.shader,
        ps,
        count,
        instances,
        slot_sampling.as_ref(),
        None,
        &buffers,
        &uavs,
        native_layout,
    )?;
    let mut result = match backend(
        d,
        state,
        Execution::Draw {
            source: &source,
            instance_count: instances as usize,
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
    let target = target.ok_or(E_FAIL)?;
    if target.format == 87 {
        for pixel in result.color.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
    }
    write_target(d, state, target, &result.color)?;
    if let Some((resource, _, _)) = depth {
        let result = result.depth.ok_or(E_FAIL)?;
        write_target(d, state, resource, &bytes(&result))?;
    }
    Ok(S_OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::MockClock;
    use std::sync::Arc;

    #[test]
    fn packed_vertex_fetch_preserves_integer_and_normalized_components() {
        let mut register = [0.; 4];
        write_vertex_components(&mut register, vertex_value(&[255, 0, 0, 0], 42).unwrap(), 1);
        write_vertex_components(
            &mut register,
            vertex_value(&(-1i32).to_le_bytes(), 43).unwrap(),
            2,
        );
        write_vertex_components(
            &mut register,
            vertex_value(&[0, 0, 128, 63], 41).unwrap(),
            4,
        );
        write_vertex_components(&mut register, vertex_value(&[0, 0, 0, 63], 41).unwrap(), 8);
        assert_eq!(
            register.map(f32::to_bits),
            [255, u32::MAX, 1f32.to_bits(), 0.5f32.to_bits()]
        );
        assert_eq!(
            vertex_value(&[0x80, 0xff, 0x7f, 0], 31).unwrap(),
            [-1., -1. / 127., 1., 0.]
        );
        assert_eq!(
            vertex_value(&[0x80, 0xff, 0x7f, 0], 32)
                .unwrap()
                .map(f32::to_bits),
            [(-128i32) as u32, u32::MAX, 127, 0]
        );
        assert_eq!(
            vertex_value(&[0x80, 0xff, 0x7f, 0], 30)
                .unwrap()
                .map(f32::to_bits),
            [128, 255, 127, 0]
        );
        assert_eq!(
            vertex_value(&[255, 0, 127, 255], 28).unwrap(),
            [1., 0., 127. / 255., 1.]
        );
        assert_eq!(vertex_value(&[0; 7], 17), Err(E_INVALIDARG));
    }

    #[test]
    fn native_layout_factorization_preserves_words_and_refuses_mixed_register_steps() {
        let positions = [[0.; 4], [1.; 4], [0.; 4], [1.; 4]];
        let mut auxiliary = [
            [f32::from_bits(u32::MAX); 4],
            [f32::from_bits(u32::MAX); 4],
            [0.; 4],
            [0.; 4],
        ];
        assert!(vertex_layout_factorable(&positions, &auxiliary, &[], 2));
        auxiliary[1][0] = 2.;
        assert!(!vertex_layout_factorable(&positions, &auxiliary, &[], 2));
    }

    #[test]
    fn rasterizer_line_flags_only_select_line_behavior() {
        let mut d = D3d11::default();
        let bindings = Bindings {
            viewports: vec![[0., 0., 8., 8., 0., 1.]],
            rasterizer: 1,
            ..Default::default()
        };
        for (fill, multisample, antialias, expected) in [
            (3, 0, 0, Ok(false)),
            (3, 1, 1, Ok(false)),
            (2, 0, 0, Ok(true)),
            (2, 1, 0, Err(E_NOTIMPL)),
            (2, 0, 1, Err(E_NOTIMPL)),
        ] {
            let desc: Vec<u8> = [fill, 1, 0, 0, 0, 0, 1, 0, multisample, antialias]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            d.objects.insert(
                1,
                Some(super::super::Object {
                    interface: super::super::Interface::Rasterizer,
                    kind: Kind::State(StateDesc::Rasterizer(desc)),
                    device: None,
                    refs: 1,
                    private_data: Default::default(),
                    surface: None,
                    dxgi_view: None,
                }),
            );
            assert_eq!(
                raster_state(&d, &bindings, false).map(|(_, wireframe)| wireframe),
                expected
            );
        }
    }

    #[test]
    fn vertex_system_ids_exclude_fetch_offsets_and_base_vertex() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut d = D3d11::default();
        let mut bindings = Bindings::default();
        let vertices = vertex_indices(&d, &state, &bindings, 3, 4, 0, false).unwrap();
        assert_eq!(
            vertices
                .iter()
                .map(|index| (index.fetch, index.system))
                .collect::<Vec<_>>(),
            [(4, 0), (5, 1), (6, 2)]
        );
        let resource = super::super::resources::Resource {
            desc: ResourceDesc::Buffer(super::super::resources::BufferDesc {
                byte_width: 8,
                usage: 0,
                bind_flags: 2,
                cpu_access_flags: 0,
                misc_flags: 0,
                structure_byte_stride: 0,
            }),
            bytes: [9u16, 3, 1, 2]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
            mapped: Default::default(),
        };
        d.objects.insert(
            1,
            Some(super::super::Object {
                interface: super::super::Interface::Buffer,
                kind: Kind::Resource(resource),
                device: None,
                refs: 1,
                private_data: Default::default(),
                surface: None,
                dxgi_view: None,
            }),
        );
        bindings.index_buffer.buffer = 1;
        bindings.index_buffer.format = 57;
        let indices = vertex_indices(&d, &state, &bindings, 3, 1, -1, true).unwrap();
        assert_eq!(
            indices
                .iter()
                .map(|index| (index.fetch, index.system))
                .collect::<Vec<_>>(),
            [(2, 3), (0, 1), (1, 2)]
        );
    }
}
