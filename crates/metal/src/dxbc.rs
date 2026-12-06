// SPDX-License-Identifier: GPL-3.0-or-later

//! Native execution adapter for trusted, CPU-preflighted DXBC translations.
//! The descriptors here are independent of the DXBC decoder and interpreter.

use crate::texture_pipeline::Rgba8TextureDesc;
use crate::{
    BlendState, ColorWriteMask, DepthCompare, DxbcCullMode, IndexBuffer, MetalError,
    MetalRgba8Texture, MetalSampler, NativeCompute, Rgba8MipLevel, TranslatedColorAttachment,
    TranslatedConstantBuffer, TranslatedDepthAttachment, TranslatedIndexedPass,
    TranslatedIndexedScene, TranslatedLoad, TranslatedStencilAttachment, TranslatedStencilFace,
    TranslatedStencilOperation,
};
use xenora_texture::SamplerDesc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepthFormat {
    D32Float,
    D24UnormS8,
}

#[derive(Clone, Copy, Debug)]
pub struct DepthInput<'a> {
    pub format: DepthFormat,
    /// D32Float uses native float bits. D24UnormS8 uses 24 low depth bits
    /// and eight high stencil bits.
    pub words: &'a [u32],
}

#[derive(Clone, Copy, Debug)]
pub struct TextureInput<'a> {
    pub width: usize,
    pub height: usize,
    pub rgba8: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub struct RasterInputs<'a> {
    /// A triangle list, with one float4 position and auxiliary value per vertex.
    pub vertices: &'a [[f32; 4]],
    pub auxiliary: &'a [[f32; 4]],
    pub vertex_cbv: &'a [u32],
    pub extent: [usize; 2],
    /// Initial tightly packed logical RGBA8 attachment.
    pub color: &'a [u8],
    pub depth: Option<DepthInput<'a>>,
    pub texture: Option<TextureInput<'a>>,
}

#[derive(Clone, Copy, Debug)]
pub struct RasterState {
    /// x, y, width, height, minimum depth, maximum depth.
    pub viewport: [f32; 6],
    /// Left, top, exclusive right, exclusive bottom in target coordinates.
    pub scissor: Option<[i32; 4]>,
    pub cull: DxbcCullMode,
    pub front_counter_clockwise: bool,
    pub depth_compare: Option<DepthCompare>,
    pub depth_write: bool,
    pub blend: Option<BlendState>,
    pub write_mask: ColorWriteMask,
    pub sampler: SamplerDesc,
    /// Stencil test and operations; requires the depth24/stencil8 format.
    pub stencil: Option<TranslatedStencilConfig>,
}

/// Stencil comparison/operation state translated onto the native
/// depth32/stencil8 attachment.
#[derive(Clone, Copy, Debug)]
pub struct TranslatedStencilConfig {
    pub front: TranslatedStencilFace,
    pub back: TranslatedStencilFace,
    pub reference: u8,
    pub read_mask: u8,
    pub write_mask: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RasterOutput {
    pub color: Vec<u8>,
    pub depth: Option<Vec<u32>>,
}

const D24_MASK: u32 = 0x00ff_ffff;

/// Render a preflighted DXBC triangle list and return exact Metal texture
/// readback. Depth24/stencil8 uses the native depth32/stencil8 attachment
/// with explicit normalization and packed readback conversion. The caller
/// must compare every resulting pixel and depth/stencil word to the CPU
/// execution before committing guest state.
pub fn render_bound(
    gpu: &NativeCompute,
    source: &str,
    inputs: RasterInputs<'_>,
    state: RasterState,
) -> Result<RasterOutput, MetalError> {
    render_bound_instanced(gpu, source, inputs, state, 1)
}

/// Instanced form of [`render_bound`]: the generated vertex stage reads the
/// zero-based instance number through Metal's `[[instance_id]]` input.
pub fn render_bound_instanced(
    gpu: &NativeCompute,
    source: &str,
    inputs: RasterInputs<'_>,
    state: RasterState,
    instances: u32,
) -> Result<RasterOutput, MetalError> {
    let invalid = |detail| MetalError::new("DXBC raster", detail);
    let [width, height] = inputs.extent;
    if !(1..=512).contains(&width) || !(1..=512).contains(&height) {
        return Err(invalid("target extent outside profile"));
    }
    let pixels = width * height;
    if inputs.color.len() != pixels * 4
        || !(3..=1024).contains(&inputs.vertices.len())
        || !inputs.vertices.len().is_multiple_of(3)
        || inputs.auxiliary.len() != inputs.vertices.len()
        || inputs.vertex_cbv.len() > 16384
        || !inputs.vertex_cbv.len().is_multiple_of(4)
        || inputs
            .depth
            .is_some_and(|depth| depth.words.len() != pixels)
        || (inputs.depth.is_none() && state.depth_compare.is_some())
        || (state.depth_compare.is_none() && state.depth_write)
    {
        return Err(invalid("invalid attachment or binding extent"));
    }
    let depth_values = inputs.depth.map(|depth| {
        depth
            .words
            .iter()
            .map(|&word| match depth.format {
                DepthFormat::D32Float => f32::from_bits(word),
                DepthFormat::D24UnormS8 => {
                    (f64::from(word & D24_MASK) / f64::from(D24_MASK)) as f32
                }
            })
            .collect::<Vec<_>>()
    });
    let stencil_values = inputs
        .depth
        .filter(|depth| depth.format == DepthFormat::D24UnormS8)
        .map(|depth| {
            depth
                .words
                .iter()
                .map(|word| (word >> 24) as u8)
                .collect::<Vec<_>>()
        });
    let depth = depth_values
        .as_deref()
        .map(|values| TranslatedDepthAttachment {
            load: TranslatedLoad::Load(values),
            compare: state.depth_compare.unwrap_or(DepthCompare::Always),
            write: state.depth_write,
        });
    let keep = TranslatedStencilFace {
        compare: DepthCompare::Always,
        fail: TranslatedStencilOperation::Keep,
        depth_fail: TranslatedStencilOperation::Keep,
        pass: TranslatedStencilOperation::Keep,
    };
    let stencil = stencil_values.as_deref().map(|values| match state.stencil {
        Some(config) => TranslatedStencilAttachment {
            load: TranslatedLoad::Load(values),
            front: config.front,
            back: config.back,
            reference: config.reference,
            read_mask: config.read_mask,
            write_mask: config.write_mask,
        },
        None => TranslatedStencilAttachment {
            load: TranslatedLoad::Load(values),
            front: keep,
            back: keep,
            reference: 0,
            read_mask: u8::MAX,
            write_mask: 0,
        },
    });
    let color = [TranslatedColorAttachment {
        load: TranslatedLoad::Load(inputs.color),
        blend: state.blend,
        write_mask: state.write_mask,
    }];
    let scissor = state.scissor.map(|[left, top, right, bottom]| {
        [
            left.clamp(0, width as i32) as usize,
            top.clamp(0, height as i32) as usize,
            right.clamp(0, width as i32) as usize,
            bottom.clamp(0, height as i32) as usize,
        ]
    });
    if state
        .scissor
        .is_some_and(|[left, top, right, bottom]| left > right || top > bottom)
    {
        return Err(invalid("reversed scissor coordinates"));
    }
    let sampled = inputs
        .texture
        .map(|texture| {
            if !(1..=512).contains(&texture.width)
                || !(1..=512).contains(&texture.height)
                || texture.rgba8.len() != texture.width * texture.height * 4
            {
                return Err(invalid("sampled texture extent outside profile"));
            }
            let desc = Rgba8TextureDesc::new(texture.width, texture.height, 1)?;
            let mip = Rgba8MipLevel::new_packed(0, texture.width, texture.height, texture.rgba8);
            let native = MetalRgba8Texture::upload(gpu.device(), desc, &[mip])?;
            Ok((native, MetalSampler::new(gpu.device(), state.sampler)?))
        })
        .transpose()?;
    let constants: Vec<u8> = inputs
        .vertex_cbv
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    let bindings = if constants.is_empty() {
        Vec::new()
    } else {
        vec![TranslatedConstantBuffer {
            slot: 0,
            bytes: &constants,
        }]
    };
    let indices: Vec<u32> = (0..inputs.vertices.len() as u32).collect();
    let scene = TranslatedIndexedScene {
        source,
        entries: ["dxbc_vertex", "dxbc_fragment"],
        extent: inputs.extent,
        clear_color: [0; 4],
        positions: inputs.vertices,
        attributes: inputs.auxiliary,
        indices: IndexBuffer::U32(&indices),
        start_index: 0,
        index_count: indices.len(),
        base_vertex: 0,
        instance_count: instances as usize,
        start_instance_location: 0,
        instances: None,
        sampled_textures: &[],
        texture: sampled
            .as_ref()
            .map(|(texture, sampler)| (texture, sampler)),
        vertex_constants: &bindings,
        fragment_constants: &[],
        depth: None,
    };
    let mut output = gpu.render_dxbc_pass(
        &TranslatedIndexedPass {
            scene: &scene,
            colors: &color,
            depth,
            stencil,
            scissor,
            front_counter_clockwise: state.front_counter_clockwise,
            vertex_constant_buffer_bytes: [constants.len(), 0, 0, 0],
            fragment_constant_buffer_bytes: [0; 4],
            writes_depth: false,
        },
        state.viewport,
        state.cull,
    )?;
    let depth = match inputs.depth {
        None => {
            if output.depth.is_some() || output.stencil.is_some() {
                return Err(invalid("unexpected depth or stencil readback"));
            }
            None
        }
        Some(input) => {
            let depth = output
                .depth
                .take()
                .ok_or_else(|| invalid("missing depth readback"))?;
            if depth.len() != pixels || depth.iter().any(|v| !(0.0..=1.0).contains(v)) {
                return Err(invalid("malformed depth readback"));
            }
            Some(match input.format {
                DepthFormat::D32Float => {
                    if output.stencil.is_some() {
                        return Err(invalid("unexpected stencil readback"));
                    }
                    depth.into_iter().map(f32::to_bits).collect()
                }
                DepthFormat::D24UnormS8 => {
                    let stencil = output
                        .stencil
                        .take()
                        .ok_or_else(|| invalid("missing stencil readback"))?;
                    if stencil.len() != pixels {
                        return Err(invalid("malformed stencil readback"));
                    }
                    depth
                        .into_iter()
                        .zip(stencil)
                        .map(|(depth, stencil)| {
                            let packed =
                                (f64::from(depth) * f64::from(D24_MASK)).round_ties_even() as u32;
                            packed | (u32::from(stencil) << 24)
                        })
                        .collect()
                }
            })
        }
    };
    if output.colors.len() != 1 || output.colors[0].len() != pixels * 4 {
        return Err(invalid("malformed color readback"));
    }
    Ok(RasterOutput {
        color: output.colors.remove(0),
        depth,
    })
}
