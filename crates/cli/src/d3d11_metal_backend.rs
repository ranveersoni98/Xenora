// SPDX-License-Identifier: GPL-3.0-or-later
//! Metal adapter used by hosted guest execution and its original PE witness.
use std::sync::Arc;
use xenora_loader::ServicesState;
use xenora_loader::services::d3d11::{
    self, AddressMode, AlphaBlend, BlendState as GuestBlend, BorderColor,
    ColorFormat as GuestColorFormat, Compare, CullMode, DepthFormat, DepthSampleTexture, Execution,
    ExecutionResult, Filter, FormattedColor, GraphicsBufferBindings, GraphicsSampling,
    GraphicsStageSampling, GraphicsTexture, GraphicsUavBindings, MrtRasterResult, RasterInputs,
    RasterResult, RasterState, StencilFace, StencilOp, StencilState, Texture, TextureDimension,
};
use xenora_metal::{
    BlendFactor, BlendOperation, BlendState, ColorWriteMask, DepthCompare, DxbcCullMode,
    NativeCompute, TranslatedStencilFace, TranslatedStencilOperation, dxbc as metal,
};
use xenora_texture::{
    AddressMode as MetalAddress, BorderColor as MetalBorder, FilterMode, SamplerDesc,
};

fn compare(value: Compare) -> DepthCompare {
    match value {
        Compare::Never => DepthCompare::Never,
        Compare::Less => DepthCompare::Less,
        Compare::Equal => DepthCompare::Equal,
        Compare::LessEqual => DepthCompare::LessEqual,
        Compare::Greater => DepthCompare::Greater,
        Compare::NotEqual => DepthCompare::NotEqual,
        Compare::GreaterEqual => DepthCompare::GreaterEqual,
        Compare::Always => DepthCompare::Always,
    }
}

fn address(value: AddressMode) -> MetalAddress {
    match value {
        AddressMode::Clamp => MetalAddress::ClampToEdge,
        AddressMode::Wrap => MetalAddress::Wrap,
        AddressMode::Mirror => MetalAddress::Mirror,
        AddressMode::MirrorOnce => MetalAddress::MirrorOnce,
        AddressMode::Border(_) => MetalAddress::ClampToBorder,
    }
}

fn border_color(addresses: &[AddressMode]) -> MetalBorder {
    addresses
        .iter()
        .find_map(|mode| match mode {
            AddressMode::Border(color) => Some(match color {
                BorderColor::TransparentBlack => MetalBorder::TransparentBlack,
                BorderColor::OpaqueBlack => MetalBorder::OpaqueBlack,
                BorderColor::OpaqueWhite => MetalBorder::OpaqueWhite,
            }),
            _ => None,
        })
        .unwrap_or(MetalBorder::TransparentBlack)
}

fn color<'a>(rgba8: &'a [u8], state: GuestBlend) -> metal::ColorInput<'a> {
    let blend = state.enabled.then(|| {
        let (source_alpha, destination_alpha) = match state.alpha {
            AlphaBlend::OneZero => (BlendFactor::One, BlendFactor::Zero),
            AlphaBlend::SrcAlphaInvSrcAlpha => {
                (BlendFactor::SourceAlpha, BlendFactor::OneMinusSourceAlpha)
            }
        };
        BlendState {
            source_rgb: BlendFactor::SourceAlpha,
            destination_rgb: BlendFactor::OneMinusSourceAlpha,
            rgb_operation: BlendOperation::Add,
            source_alpha,
            destination_alpha,
            alpha_operation: BlendOperation::Add,
        }
    });
    let mask = state.write_mask;
    metal::ColorInput {
        rgba8,
        blend,
        write_mask: ColorWriteMask {
            red: mask & 1 != 0,
            green: mask & 2 != 0,
            blue: mask & 4 != 0,
            alpha: mask & 8 != 0,
        },
    }
}

fn stencil_face(value: StencilFace) -> TranslatedStencilFace {
    let operation = |op| match op {
        StencilOp::Keep => TranslatedStencilOperation::Keep,
        StencilOp::Zero => TranslatedStencilOperation::Zero,
        StencilOp::Replace => TranslatedStencilOperation::Replace,
        StencilOp::IncrementSaturate => TranslatedStencilOperation::IncrementClamp,
        StencilOp::DecrementSaturate => TranslatedStencilOperation::DecrementClamp,
        StencilOp::Invert => TranslatedStencilOperation::Invert,
        StencilOp::Increment => TranslatedStencilOperation::IncrementWrap,
        StencilOp::Decrement => TranslatedStencilOperation::DecrementWrap,
    };
    TranslatedStencilFace {
        compare: compare(value.compare),
        fail: operation(value.fail),
        depth_fail: operation(value.depth_fail),
        pass: operation(value.pass),
    }
}

fn color_format(value: GuestColorFormat) -> metal::ColorFormat {
    match value {
        GuestColorFormat::Rgba8 => metal::ColorFormat::Rgba8,
        GuestColorFormat::R8Unorm => metal::ColorFormat::R8Unorm,
        GuestColorFormat::R32Float => metal::ColorFormat::R32Float,
        GuestColorFormat::Rgba16Float => metal::ColorFormat::Rgba16Float,
        GuestColorFormat::Rgba32Float => metal::ColorFormat::Rgba32Float,
        GuestColorFormat::R11G11B10Float => metal::ColorFormat::R11G11B10Float,
    }
}

fn filter_mode(value: Filter) -> FilterMode {
    match value {
        Filter::Point => FilterMode::Nearest,
        Filter::Linear => FilterMode::Linear,
    }
}

struct NativeStageTextureLevels<'a> {
    rgba_levels: [Vec<&'a [u8]>; 8],
    dimensional_levels: [Vec<metal::TextureLevelInput<'a>>; 8],
    formatted_levels: [Vec<metal::FormattedTextureLevelInput<'a>>; 8],
}

impl<'a> NativeStageTextureLevels<'a> {
    fn new(textures: [Option<GraphicsTexture<'a>>; 8]) -> Self {
        let rgba_levels: [Vec<&[u8]>; 8] = std::array::from_fn(|slot| match textures[slot] {
            Some(GraphicsTexture::Rgba8 { base, mip_levels }) => std::iter::once(base)
                .chain(mip_levels)
                .map(|texture| texture.rgba8.as_slice())
                .collect(),
            _ => Vec::new(),
        });
        let dimensional_levels: [Vec<metal::TextureLevelInput<'_>>; 8] =
            std::array::from_fn(|slot| match textures[slot] {
                Some(GraphicsTexture::Dimensional(texture)) => texture
                    .levels
                    .iter()
                    .map(|level| metal::TextureLevelInput {
                        width: level.width,
                        height: level.height,
                        depth: level.depth,
                        rgba8: &level.rgba8,
                    })
                    .collect(),
                _ => Vec::new(),
            });
        let formatted_levels: [Vec<metal::FormattedTextureLevelInput<'_>>; 8] =
            std::array::from_fn(|slot| match textures[slot] {
                Some(GraphicsTexture::Formatted(texture)) => texture
                    .levels
                    .iter()
                    .map(|level| metal::FormattedTextureLevelInput {
                        width: level.width,
                        height: level.height,
                        bytes: &level.bytes,
                    })
                    .collect(),
                _ => Vec::new(),
            });

        Self {
            rgba_levels,
            dimensional_levels,
            formatted_levels,
        }
    }

    fn bindings(
        &self,
        sampling: &GraphicsStageSampling<'a>,
    ) -> metal::GraphicsStageSamplingInput<'_> {
        let Self {
            rgba_levels,
            dimensional_levels,
            formatted_levels,
        } = self;
        metal::GraphicsStageSamplingInput {
            textures: std::array::from_fn(|slot| {
                sampling.textures[slot].map(|texture| match texture {
                    GraphicsTexture::Rgba8 { base, .. } => {
                        metal::GraphicsTextureInput::Rgba8(metal::TextureMipInput {
                            width: base.width,
                            height: base.height,
                            levels: &rgba_levels[slot],
                        })
                    }
                    GraphicsTexture::Depth32(texture) => {
                        metal::GraphicsTextureInput::Depth32(metal::DepthSampleInput {
                            width: texture.width,
                            height: texture.height,
                            words: texture.words,
                        })
                    }
                    GraphicsTexture::Formatted(texture) => {
                        metal::GraphicsTextureInput::Formatted(metal::FormattedTextureInput {
                            format: color_format(texture.format),
                            levels: &formatted_levels[slot],
                        })
                    }
                    GraphicsTexture::Dimensional(texture) => {
                        metal::GraphicsTextureInput::Dimensional(metal::DimensionalTextureInput {
                            dimension: match texture.dimension {
                                TextureDimension::One => metal::TextureDimension::One,
                                TextureDimension::Two => metal::TextureDimension::Two,
                                TextureDimension::TwoArray => metal::TextureDimension::TwoArray,
                                TextureDimension::Cube => metal::TextureDimension::Cube,
                                TextureDimension::Three => metal::TextureDimension::Three,
                            },
                            levels: &dimensional_levels[slot],
                        })
                    }
                })
            }),
            samplers: sampling.samplers.map(|sampler| {
                sampler.map(|sampler| metal::GraphicsSamplerInput {
                    desc: SamplerDesc {
                        min_filter: filter_mode(sampler.state.filter),
                        mag_filter: filter_mode(sampler.state.filter),
                        mip_filter: filter_mode(sampler.mip_filter),
                        address_u: address(sampler.state.address_u),
                        address_v: address(sampler.state.address_v),
                        min_lod: sampler.lod.minimum.max(0.0),
                        max_lod: sampler.lod.maximum.max(0.0),
                        border_color: border_color(&[
                            sampler.state.address_u,
                            sampler.state.address_v,
                            sampler.address_w,
                        ]),
                        ..SamplerDesc::nearest_clamp()
                    },
                    comparison: sampler.compare.map(compare),
                    address_w: address(sampler.address_w),
                })
            }),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_slots(
    gpu: &NativeCompute,
    source: &str,
    input: metal::RasterPassInputs<'_>,
    config: metal::RasterPassState,
    sampling: &GraphicsSampling<'_>,
    vertex_sampling: Option<&GraphicsStageSampling<'_>>,
    buffers: &GraphicsBufferBindings<'_>,
    uavs: &GraphicsUavBindings<'_>,
    ids: Option<&[[u32; 2]]>,
    formats: Option<&[FormattedColor<'_>]>,
    wireframe: bool,
) -> Result<(metal::RasterPassOutput, [Vec<u32>; 8]), xenora_metal::MetalError> {
    let pixel_stage = GraphicsStageSampling {
        textures: sampling.textures,
        samplers: sampling.samplers,
    };
    let pixel_levels = NativeStageTextureLevels::new(pixel_stage.textures);
    let native_pixel = pixel_levels.bindings(&pixel_stage);
    let native_sampling = metal::GraphicsSamplingInput {
        textures: native_pixel.textures,
        samplers: native_pixel.samplers,
        extra_vertex_registers: sampling.extra_vertex_registers,
        vertex_constants: sampling.vertex_constants,
        pixel_constants: sampling.pixel_constants,
    };
    let vertex_levels =
        vertex_sampling.map(|sampling| NativeStageTextureLevels::new(sampling.textures));
    let native_vertex = vertex_levels
        .as_ref()
        .zip(vertex_sampling)
        .map(|(levels, sampling)| levels.bindings(sampling));
    let native_buffers = metal::GraphicsBufferInput {
        vertex: buffers.vertex,
        pixel: buffers.pixel,
    };
    let native_uavs = metal::GraphicsUavInput { pixel: uavs.pixel };
    if let Some(formats) = formats {
        let native_colors: Vec<_> = formats
            .iter()
            .map(|format| {
                let state = color(format.bytes, format.blend);
                metal::FormattedColorInput {
                    format: color_format(format.format),
                    bytes: format.bytes,
                    blend: state.blend,
                    write_mask: state.write_mask,
                }
            })
            .collect();
        metal::render_pass_bound_extended_uavs(
            gpu,
            source,
            input,
            config,
            metal::RasterPassOptions {
                graphics_sampling: Some(&native_sampling),
                system_ids: ids,
                formatted_colors: Some(&native_colors),
                wireframe,
                ..Default::default()
            },
            native_vertex.as_ref(),
            &native_buffers,
            &native_uavs,
        )
    } else {
        metal::render_pass_bound_extended_uavs(
            gpu,
            source,
            input,
            config,
            metal::RasterPassOptions {
                graphics_sampling: Some(&native_sampling),
                system_ids: ids,
                wireframe,
                ..Default::default()
            },
            native_vertex.as_ref(),
            &native_buffers,
            &native_uavs,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn render(
    gpu: &NativeCompute,
    source: &str,
    inputs: &RasterInputs<'_>,
    state: &RasterState,
    additional_colors: &[&[u8]],
    additional_blends: &[GuestBlend],
    stencil: Option<StencilState>,
    mip_levels: &[Texture],
    mip_filter: Filter,
    shadow: Option<(DepthSampleTexture<'_>, Compare)>,
    writes_depth: bool,
    depth_bias: Option<(f32, f32, f32)>,
    system_ids: Option<&[[u32; 2]]>,
    graphics_sampling: Option<&GraphicsSampling<'_>>,
    vertex_sampling: Option<&GraphicsStageSampling<'_>>,
    buffers: &GraphicsBufferBindings<'_>,
    formats: Option<&[FormattedColor<'_>]>,
    count_visibility: bool,
    instance_count: usize,
    wireframe: bool,
) -> Result<metal::RasterPassOutput, String> {
    render_with_uavs(
        gpu,
        source,
        inputs,
        state,
        additional_colors,
        additional_blends,
        stencil,
        mip_levels,
        mip_filter,
        shadow,
        writes_depth,
        depth_bias,
        system_ids,
        graphics_sampling,
        vertex_sampling,
        buffers,
        &GraphicsUavBindings::default(),
        formats,
        count_visibility,
        instance_count,
        wireframe,
    )
    .map(|(render, _)| render)
}

#[allow(clippy::too_many_arguments)]
fn render_with_uavs(
    gpu: &NativeCompute,
    source: &str,
    inputs: &RasterInputs<'_>,
    state: &RasterState,
    additional_colors: &[&[u8]],
    additional_blends: &[GuestBlend],
    stencil: Option<StencilState>,
    mip_levels: &[Texture],
    mip_filter: Filter,
    shadow: Option<(DepthSampleTexture<'_>, Compare)>,
    writes_depth: bool,
    depth_bias: Option<(f32, f32, f32)>,
    system_ids: Option<&[[u32; 2]]>,
    graphics_sampling: Option<&GraphicsSampling<'_>>,
    vertex_sampling: Option<&GraphicsStageSampling<'_>>,
    buffers: &GraphicsBufferBindings<'_>,
    uavs: &GraphicsUavBindings<'_>,
    formats: Option<&[FormattedColor<'_>]>,
    count_visibility: bool,
    instance_count: usize,
    wireframe: bool,
) -> Result<(metal::RasterPassOutput, [Vec<u32>; 8]), String> {
    if additional_colors.len() != additional_blends.len() {
        return Err("DXBC additional color attachment state mismatch".into());
    }
    let mut colors = Vec::with_capacity(1 + additional_colors.len());
    if !inputs.color.is_empty() {
        colors.push(color(inputs.color, state.blend));
    }
    colors.extend(
        additional_colors
            .iter()
            .zip(additional_blends)
            .map(|(&bytes, &blend)| color(bytes, blend)),
    );
    let filter = filter_mode(state.sampler.filter);
    let sampler = SamplerDesc {
        min_filter: filter,
        mag_filter: filter,
        mip_filter: filter_mode(mip_filter),
        address_u: address(state.sampler.address_u),
        address_v: address(state.sampler.address_v),
        border_color: border_color(&[state.sampler.address_u, state.sampler.address_v]),
        ..SamplerDesc::nearest_clamp()
    };
    if inputs.texture.is_none() && !mip_levels.is_empty() {
        return Err("DXBC mip chain is missing its base texture".into());
    }
    let levels: Vec<&[u8]> = inputs
        .texture
        .into_iter()
        .chain(mip_levels)
        .map(|texture| texture.rgba8.as_slice())
        .collect();
    let input = metal::RasterPassInputs {
        instance_count,
        vertices: inputs.vertices,
        auxiliary: inputs.auxiliary,
        vertex_cbv: inputs.vertex_cbv,
        extent: inputs.extent,
        colors: &colors,
        depth: inputs.depth.map(|input| metal::DepthInput {
            format: match input.format {
                DepthFormat::D32Float => metal::DepthFormat::D32Float,
                DepthFormat::D24UnormS8 => metal::DepthFormat::D24UnormS8,
            },
            words: input.words,
        }),
        texture: inputs.texture.map(|texture| metal::TextureMipInput {
            width: texture.width,
            height: texture.height,
            levels: &levels,
        }),
    };
    let config = metal::RasterPassState {
        viewport: state.viewport,
        scissor: state.scissor,
        cull: match state.cull {
            CullMode::None => DxbcCullMode::None,
            CullMode::Front => DxbcCullMode::Front,
            CullMode::Back => DxbcCullMode::Back,
        },
        front_counter_clockwise: state.front_counter_clockwise,
        depth_compare: state.depth_compare.map(compare),
        depth_write: state.depth_write,
        stencil: stencil.map(|state| metal::StencilState {
            front: stencil_face(state.front),
            back: stencil_face(state.back),
            reference: state.reference,
            read_mask: state.read_mask,
            write_mask: state.write_mask,
        }),
        sampler,
        writes_depth,
        depth_bias,
        count_visibility,
    };
    if let Some(sampling) = graphics_sampling {
        return render_slots(
            gpu,
            source,
            input,
            config,
            sampling,
            vertex_sampling,
            buffers,
            uavs,
            system_ids,
            formats,
            wireframe,
        )
        .map_err(|error| error.to_string());
    }
    let shadow = shadow.map(|(shadow, comparison)| {
        (
            metal::DepthSampleInput {
                width: shadow.width,
                height: shadow.height,
                words: shadow.words,
            },
            compare(comparison),
        )
    });
    let result = metal::render_pass_bound_extended(
        gpu,
        source,
        input,
        config,
        metal::RasterPassOptions {
            shadow,
            system_ids,
            wireframe,
            ..Default::default()
        },
    );
    result
        .map(|render| (render, std::array::from_fn(|_| Vec::new())))
        .map_err(|error| error.to_string())
}

fn mrt_output(
    output: metal::RasterPassOutput,
    depth_bias: Option<(f32, f32, f32)>,
) -> Result<MrtRasterResult, String> {
    Ok(MrtRasterResult {
        colors: output.colors,
        depth: output.depth,
        effective_depth_bias_bits: depth_bias.map(|(constant, _, _)| constant.to_bits()),
        reference_statistics: None,
        visible_fragments: output
            .visible_fragments
            .ok_or("DXBC native visibility count missing")?,
    })
}

/// The service-agnostic translation closure: both the d3d11 and the
/// d3d12 runtimes validate identical `Execution` requests on the CPU
/// before committing, so one handler serves both installers.
pub fn handler(
    gpu: Arc<NativeCompute>,
) -> impl for<'a> Fn(Execution<'a>) -> Result<ExecutionResult, String> + Send + Sync {
    move |request| match request {
        Execution::Compute {
            source,
            constants,
            structured,
            initial_uav,
            group_width,
            groups,
        } => gpu
            .run_dxbc_compute(
                source,
                constants,
                structured,
                initial_uav,
                group_width,
                groups,
            )
            .map(ExecutionResult::Compute)
            .map_err(|error| error.to_string()),
        Execution::Compute3d {
            source,
            constants,
            structured,
            initial_uav,
            group,
            groups,
        } => gpu
            .run_dxbc_compute_3d(source, constants, structured, initial_uav, group, groups)
            .map(ExecutionResult::Compute)
            .map_err(|error| error.to_string()),
        Execution::ComputeSlots {
            source,
            constants,
            structured,
            initial_uavs,
            group,
            groups,
        } => gpu
            .run_dxbc_compute_slots(
                source,
                *constants,
                *structured,
                *initial_uavs,
                group,
                groups,
            )
            .map(ExecutionResult::ComputeSlots)
            .map_err(|error| error.to_string()),
        Execution::ComputeSampled {
            source,
            constants,
            structured,
            initial_uavs,
            group,
            groups,
            sampling,
        } => {
            let levels = NativeStageTextureLevels::new(sampling.textures);
            let native = levels.bindings(sampling);
            gpu.run_dxbc_compute_slots_sampled(
                source,
                *constants,
                *structured,
                *initial_uavs,
                group,
                groups,
                &native,
            )
            .map(ExecutionResult::ComputeSlots)
            .map_err(|error| error.to_string())
        }
        Execution::Draw {
            source,
            inputs,
            state,
            instance_count,
        } => render(
            &gpu,
            source,
            inputs,
            state,
            &[],
            &[],
            None,
            &[],
            Filter::Point,
            None,
            false,
            None,
            None,
            None,
            None,
            &GraphicsBufferBindings::default(),
            None,
            false,
            instance_count,
            false,
        )
        .map(|mut output| {
            ExecutionResult::Draw(RasterResult {
                color: output.colors.remove(0),
                depth: output.depth,
            })
        }),
        Execution::GenerateMips {
            format,
            width,
            height,
            base,
            levels,
        } => metal::generate_mip_chain(&gpu, color_format(format), width, height, base, levels)
            .map(ExecutionResult::MipChain)
            .map_err(|error| error.to_string()),
        Execution::DrawFormatted {
            source,
            inputs,
            state,
            colors,
            stencil,
            sampling,
            vertex_sampling,
            buffers,
            writes_depth,
            depth_bias,
            system_ids,
            instance_count,
            wireframe,
        } => {
            let output = render(
                &gpu,
                source,
                inputs,
                state,
                &[],
                &[],
                stencil,
                &[],
                Filter::Point,
                None,
                writes_depth,
                depth_bias,
                system_ids,
                Some(sampling),
                vertex_sampling,
                buffers,
                Some(colors),
                true,
                instance_count,
                wireframe,
            )?;
            mrt_output(output, depth_bias).map(ExecutionResult::DrawMrt)
        }
        Execution::DrawSlots {
            source,
            inputs,
            state,
            additional_colors,
            additional_blends,
            stencil,
            sampling,
            vertex_sampling,
            buffers,
            writes_depth,
            depth_bias,
            system_ids,
            instance_count,
            wireframe,
        } => {
            let output = render(
                &gpu,
                source,
                inputs,
                state,
                additional_colors,
                additional_blends,
                stencil,
                &[],
                Filter::Point,
                None,
                writes_depth,
                depth_bias,
                system_ids,
                Some(sampling),
                vertex_sampling,
                buffers,
                None,
                true,
                instance_count,
                wireframe,
            )?;
            mrt_output(output, depth_bias).map(ExecutionResult::DrawMrt)
        }
        Execution::DrawWithUavs {
            source,
            inputs,
            state,
            additional_colors,
            additional_blends,
            formatted,
            sampling,
            vertex_sampling,
            buffers,
            uavs,
            system_ids,
            instance_count,
        } => {
            let (output, pixel_uavs) = render_with_uavs(
                &gpu,
                source,
                inputs,
                state,
                additional_colors,
                additional_blends,
                None,
                &[],
                Filter::Point,
                None,
                false,
                None,
                system_ids,
                Some(sampling),
                vertex_sampling,
                buffers,
                uavs,
                formatted,
                true,
                instance_count,
                false,
            )?;
            Ok(ExecutionResult::DrawWithUavs(
                mrt_output(output, None)?,
                pixel_uavs,
            ))
        }
        Execution::DrawMrt {
            source,
            inputs,
            state,
            additional_colors,
            additional_blends,
            stencil,
            mip_levels,
            mip_filter,
            shadow,
            writes_depth,
            depth_bias,
            system_ids,
            instance_count,
            wireframe,
        } => {
            let output = render(
                &gpu,
                source,
                inputs,
                state,
                additional_colors,
                additional_blends,
                stencil,
                mip_levels,
                mip_filter,
                shadow,
                writes_depth,
                depth_bias,
                system_ids,
                None,
                None,
                &GraphicsBufferBindings::default(),
                None,
                true,
                instance_count,
                wireframe,
            )?;
            mrt_output(output, depth_bias).map(ExecutionResult::DrawMrt)
        }
    }
}

pub fn install(state: &ServicesState, gpu: Arc<NativeCompute>) {
    d3d11::set_backend(state, handler(gpu));
}
