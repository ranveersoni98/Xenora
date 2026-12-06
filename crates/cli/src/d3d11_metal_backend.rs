// SPDX-License-Identifier: GPL-3.0-or-later
//! Metal adapter used by hosted guest execution and its original PE witness.
use std::sync::Arc;
use xenora_loader::ServicesState;
use xenora_loader::services::d3d11::{
    self, AddressMode, AlphaBlend, Compare, CullMode, DepthFormat, Execution, ExecutionResult,
    Filter, RasterResult, StencilFace, StencilOp,
};
use xenora_metal::{
    BlendFactor, BlendOperation, BlendState, ColorWriteMask, DepthCompare, DxbcCullMode,
    NativeCompute, dxbc as metal,
};
use xenora_texture::{AddressMode as MetalAddress, FilterMode, SamplerDesc};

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

fn stencil_op(value: StencilOp) -> xenora_metal::TranslatedStencilOperation {
    match value {
        StencilOp::Keep => xenora_metal::TranslatedStencilOperation::Keep,
        StencilOp::Zero => xenora_metal::TranslatedStencilOperation::Zero,
        StencilOp::Replace => xenora_metal::TranslatedStencilOperation::Replace,
        StencilOp::IncrementSaturate => xenora_metal::TranslatedStencilOperation::IncrementClamp,
        StencilOp::DecrementSaturate => xenora_metal::TranslatedStencilOperation::DecrementClamp,
        StencilOp::Invert => xenora_metal::TranslatedStencilOperation::Invert,
        StencilOp::IncrementWrap => xenora_metal::TranslatedStencilOperation::IncrementWrap,
        StencilOp::DecrementWrap => xenora_metal::TranslatedStencilOperation::DecrementWrap,
    }
}

fn stencil_face(value: StencilFace) -> xenora_metal::TranslatedStencilFace {
    xenora_metal::TranslatedStencilFace {
        compare: compare(value.compare),
        fail: stencil_op(value.fail),
        depth_fail: stencil_op(value.depth_fail),
        pass: stencil_op(value.pass),
    }
}

fn address(value: AddressMode) -> MetalAddress {
    match value {
        AddressMode::Clamp => MetalAddress::ClampToEdge,
        AddressMode::Wrap => MetalAddress::Wrap,
    }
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
        Execution::Draw {
            source,
            inputs,
            state,
            instances,
        } => {
            let filter = match state.sampler.filter {
                Filter::Point => FilterMode::Nearest,
                Filter::Linear => FilterMode::Linear,
            };
            let sampler = SamplerDesc {
                min_filter: filter,
                mag_filter: filter,
                address_u: address(state.sampler.address_u),
                address_v: address(state.sampler.address_v),
                ..SamplerDesc::nearest_clamp()
            };
            let blend = state.blend.enabled.then(|| {
                let (source_alpha, destination_alpha) = match state.blend.alpha {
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
            let mask = state.blend.write_mask;
            let input = metal::RasterInputs {
                vertices: inputs.vertices,
                auxiliary: inputs.auxiliary,
                vertex_cbv: inputs.vertex_cbv,
                extent: inputs.extent,
                color: inputs.color,
                depth: inputs.depth.map(|input| metal::DepthInput {
                    format: match input.format {
                        DepthFormat::D32Float => metal::DepthFormat::D32Float,
                        DepthFormat::D24UnormS8 => metal::DepthFormat::D24UnormS8,
                    },
                    words: input.words,
                }),
                texture: inputs.texture.map(|texture| metal::TextureInput {
                    width: texture.width,
                    height: texture.height,
                    rgba8: &texture.rgba8,
                }),
            };
            let config = metal::RasterState {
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
                blend,
                write_mask: ColorWriteMask {
                    red: mask & 1 != 0,
                    green: mask & 2 != 0,
                    blue: mask & 4 != 0,
                    alpha: mask & 8 != 0,
                },
                sampler,
                stencil: state.stencil.map(|st| metal::TranslatedStencilConfig {
                    front: stencil_face(st.front),
                    back: stencil_face(st.back),
                    reference: st.reference,
                    read_mask: st.read_mask,
                    write_mask: st.write_mask,
                }),
            };
            metal::render_bound_instanced(&gpu, source, input, config, instances)
                .map(|result| {
                    ExecutionResult::Draw(RasterResult {
                        color: result.color,
                        depth: result.depth,
                    })
                })
                .map_err(|error| error.to_string())
        }
    }
}

// The d3d12 witness harness includes this module for `handler` alone.
#[allow(dead_code)]
pub fn install(state: &ServicesState, gpu: Arc<NativeCompute>) {
    d3d11::set_backend(state, handler(gpu));
}
