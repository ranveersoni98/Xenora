// SPDX-License-Identifier: GPL-3.0-or-later

//! Validation of a parsed console pipeline and derivation of the explicit
//! graphics ABI the RDNA2 translator consumes.
//!
//! The pipeline stream names the stages, the input elements, the render target
//! formats and the fixed-function state. This module turns those public
//! structures into two things:
//!
//! * a [`PipelineSpec`] that the native backend can actually execute, and
//! * a [`GraphicsAbi`] that names every VGPR, SGPR and resource the translated
//!   shaders may read.
//!
//! Xbox register and root-constant assignments are not public. The ABI is
//! therefore derived only from data the container states explicitly: the
//! input-element declarations and the authored `FSSM` user-SGPR count. A
//! shader that needs more than that is rejected by the shader compiler with a
//! precise diagnostic instead of being given an invented assignment.

use std::fmt;

use xenora_shader::{
    ConstantBuffer, GraphicsAbi, InputRate, ScalarConstant, TextureBinding, VertexAttribute,
    VertexBuffer, VertexFormat,
};

use crate::cci::ShaderStage;
use crate::pipeline_stream::{
    PipelineStream, PrimitiveTopology, PublicBlend, PublicRasterizer, RenderTargetFormats,
    SampleDesc,
};

/// `DXGI_FORMAT_R8G8B8A8_UNORM`, the one render target format the bounded
/// native renderer produces.
pub const DXGI_FORMAT_R8G8B8A8_UNORM: u32 = 28;

/// `D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA`.
pub const INPUT_PER_VERTEX: u32 = 0;
/// `D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA`.
pub const INPUT_PER_INSTANCE: u32 = 1;

/// A rejected pipeline description.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AbiError {
    Unsupported(&'static str),
    OutOfRange(&'static str),
    UnsupportedFormat(u32),
    StageMismatch(ShaderStage),
}

impl fmt::Display for AbiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(formatter, "pipeline {what} is unsupported"),
            Self::OutOfRange(what) => write!(formatter, "pipeline {what} is out of range"),
            Self::UnsupportedFormat(format) => {
                write!(formatter, "pipeline format {format} is unsupported")
            }
            Self::StageMismatch(stage) => {
                write!(formatter, "pipeline names an unexpected {} stage", stage.name())
            }
        }
    }
}

impl std::error::Error for AbiError {}

/// One `D3D12_INPUT_ELEMENT_DESC` read from guest memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputElement {
    pub semantic_index: u32,
    pub format: u32,
    pub slot: u32,
    pub offset: u32,
    pub classification: u32,
    pub step_rate: u32,
}

impl InputElement {
    /// Decode the numeric fields of a 32-byte input element. The semantic-name
    /// pointer is not used and is not validated.
    pub fn parse(bytes: &[u8; 32]) -> Result<Self, AbiError> {
        let read = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let element = Self {
            semantic_index: read(8),
            format: read(12),
            slot: read(16),
            offset: read(20),
            classification: read(24),
            step_rate: read(28),
        };
        if !(element.classification <= INPUT_PER_INSTANCE) {
            return Err(AbiError::Unsupported("input classification"));
        }
        if element.classification == INPUT_PER_VERTEX && element.step_rate != 0 {
            return Err(AbiError::OutOfRange("per-vertex step rate"));
        }
        if element.slot > 31 {
            return Err(AbiError::OutOfRange("input slot"));
        }
        if !element.offset.is_multiple_of(4) {
            return Err(AbiError::OutOfRange("input offset alignment"));
        }
        Ok(element)
    }

    pub fn rate(&self) -> InputRate {
        if self.classification == INPUT_PER_INSTANCE {
            InputRate::PerInstance
        } else {
            InputRate::PerVertex
        }
    }

    /// Map a `DXGI_FORMAT` to a vertex format whose components each occupy one
    /// 32-bit VGPR.
    pub fn vertex_format(&self) -> Result<VertexFormat, AbiError> {
        Ok(match self.format {
            2 => VertexFormat::Float32x4,
            3 => VertexFormat::Uint32x4,
            6 => VertexFormat::Float32x3,
            7 => VertexFormat::Uint32x3,
            16 => VertexFormat::Float32x2,
            17 => VertexFormat::Uint32x2,
            41 => VertexFormat::Float32,
            42 => VertexFormat::Uint32,
            other => return Err(AbiError::UnsupportedFormat(other)),
        })
    }
}

/// A pipeline that the bounded native renderer can execute.
#[derive(Clone, Debug, PartialEq)]
pub struct PipelineSpec {
    pub abi: GraphicsAbi,
    pub render_targets: RenderTargetFormats,
    pub sample: SampleDesc,
    pub sample_mask: u32,
    pub topology: PrimitiveTopology,
    pub rasterizer: PublicRasterizer,
    pub blend: PublicBlend,
    pub depth_format: u32,
}

impl PipelineSpec {
    /// Validate the fixed-function state and derive the explicit shader ABI.
    ///
    /// `metadata` is the authored `FSSM` record, if the container carried one.
    /// `elements` are the declared input elements in declaration order.
    pub fn derive(
        stream: &PipelineStream<'_>,
        stage: ShaderStage,
        user_sgprs: u32,
        elements: &[InputElement],
    ) -> Result<Self, AbiError> {
        Self::derive_with_textures(stream, stage, user_sgprs, elements, Vec::new())
    }

    /// Validate fixed-function state and derive the explicit shader ABI with
    /// declared texture/sampler bindings.
    pub fn derive_with_textures(
        stream: &PipelineStream<'_>,
        stage: ShaderStage,
        user_sgprs: u32,
        elements: &[InputElement],
        texture_bindings: Vec<TextureBinding>,
    ) -> Result<Self, AbiError> {
        let topology = stream
            .primitive_topology()
            .map_err(|_| AbiError::Unsupported("primitive topology"))?;
        if topology != PrimitiveTopology::Triangle {
            return Err(AbiError::Unsupported("primitive topology"));
        }
        let sample = stream
            .sample_desc()
            .map_err(|_| AbiError::Unsupported("sample description"))?;
        if sample.count != 1 {
            return Err(AbiError::Unsupported("multisampling"));
        }
        let sample_mask = stream
            .sample_mask()
            .map_err(|_| AbiError::Unsupported("sample mask"))?;
        if sample_mask != u32::MAX {
            return Err(AbiError::Unsupported("partial sample mask"));
        }
        let depth_format = stream
            .depth_stencil_format()
            .map_err(|_| AbiError::Unsupported("depth stencil format"))?;
        if depth_format != 0 {
            return Err(AbiError::Unsupported("depth attachment"));
        }
        let render_targets = stream
            .render_target_formats()
            .map_err(|_| AbiError::Unsupported("render target formats"))?;
        if !(1..=4).contains(&usize::from(render_targets.count)) {
            return Err(AbiError::OutOfRange("render target count"));
        }
        if render_targets
            .active()
            .iter()
            .any(|&format| format != DXGI_FORMAT_R8G8B8A8_UNORM)
        {
            return Err(AbiError::Unsupported("render target format"));
        }
        let blend = stream
            .blend()
            .map_err(|_| AbiError::Unsupported("blend state"))?;
        if blend.alpha_to_coverage {
            return Err(AbiError::Unsupported("alpha to coverage"));
        }
        if blend.targets[0].write_mask != 0xf
            || blend.targets[0].blend_enable
            || blend.targets[0].logic_op_enable
        {
            return Err(AbiError::Unsupported("render target zero blend state"));
        }
        for target in &blend.targets[1..] {
            if target.write_mask != 0
                || target.blend_enable
                || target.logic_op_enable
            {
                return Err(AbiError::Unsupported("render target blend state"));
            }
        }
        let rasterizer = stream
            .rasterizer()
            .map_err(|_| AbiError::Unsupported("rasterizer state"))?;
        if rasterizer.fill_mode != 3
            || rasterizer.cull_mode != 1
            || rasterizer.depth_bias != 0
            || rasterizer.depth_bias_clamp != 0.0
            || rasterizer.slope_scaled_depth_bias != 0.0
            || rasterizer.forced_sample_count != 0
            || rasterizer.conservative_raster != 0
        {
            return Err(AbiError::Unsupported("rasterizer state"));
        }

        let mut vertex_buffers: Vec<VertexBuffer> = Vec::new();
        let mut vertex_attributes = Vec::new();
        let mut next_vgpr = 0u16;
        for element in elements {
            let format = element.vertex_format()?;
            let slot = element.slot as u8;
            let end = element
                .offset
                .checked_add(format.byte_width())
                .ok_or(AbiError::OutOfRange("input element range"))?;
            match vertex_buffers.iter_mut().find(|buffer| buffer.slot == slot) {
                Some(buffer) => buffer.stride = buffer.stride.max(end),
                None => vertex_buffers.push(VertexBuffer {
                    slot,
                    stride: end,
                    step_rate: element.rate(),
                }),
            }
            let vgpr = u8::try_from(next_vgpr).map_err(|_| AbiError::OutOfRange("vertex VGPR"))?;
            if next_vgpr + u16::from(format.components()) > 256 {
                return Err(AbiError::OutOfRange("vertex VGPR"));
            }
            vertex_attributes.push(VertexAttribute {
                vgpr,
                buffer: slot,
                offset: element.offset,
                format,
            });
            next_vgpr += u16::from(format.components());
        }

        let mut constant_buffers = Vec::new();
        let mut scalar_constants = Vec::new();
        if user_sgprs > 0 {
            if user_sgprs > 256 {
                return Err(AbiError::OutOfRange("user SGPR count"));
            }
            let cb_slot = vertex_buffers
                .iter()
                .map(|b| b.slot)
                .max()
                .map_or(0, |m| m.saturating_add(1));
            if usize::from(cb_slot) > 30 {
                return Err(AbiError::OutOfRange("constant buffer slot"));
            }
            constant_buffers.push(ConstantBuffer {
                slot: cb_slot,
                size: user_sgprs * 4,
            });
            for sgpr in 0..user_sgprs {
                scalar_constants.push(ScalarConstant {
                    sgpr: sgpr as u8,
                    slot: cb_slot,
                    word: sgpr,
                });
            }
        }

        let abi = GraphicsAbi {
            vertex_buffers,
            vertex_attributes,
            constant_buffers,
            scalar_constants,
            scalar_buffers: Vec::new(),
            texture_bindings,
        };

        // The derived shader stages are validated by the compiler for the
        // stage they actually compile; keep the stage check here so a caller
        // cannot silently pair a vertex stream with a pixel stage.
        if !matches!(stage, ShaderStage::Vertex) {
            return Err(AbiError::StageMismatch(stage));
        }

        Ok(Self {
            abi,
            render_targets,
            sample,
            sample_mask,
            topology,
            rasterizer,
            blend,
            depth_format,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline_stream::{
        PipelineStreamBuilder, SubobjectKind, blend_disabled_payload, input_layout_payload,
        rasterizer_payload, render_target_formats_payload, sample_desc_payload,
    };

    fn element(format: u32, slot: u32, offset: u32) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        bytes[12..16].copy_from_slice(&format.to_le_bytes());
        bytes[16..20].copy_from_slice(&slot.to_le_bytes());
        bytes[20..24].copy_from_slice(&offset.to_le_bytes());
        bytes
    }

    fn stream() -> Vec<u8> {
        PipelineStreamBuilder::new()
            .subobject(
                SubobjectKind::Blend,
                &blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(SubobjectKind::SampleMask, &u32::MAX.to_le_bytes())
            .subobject(
                SubobjectKind::Rasterizer,
                &rasterizer_payload(3, 1, true),
            )
            .subobject(
                SubobjectKind::SampleDesc,
                &sample_desc_payload(1, 0),
            )
            .subobject(SubobjectKind::InputLayout, &input_layout_payload(0, 0))
            .subobject(
                SubobjectKind::PrimitiveTopology,
                &3u32.to_le_bytes(),
            )
            .subobject(
                SubobjectKind::RenderTargetFormats,
                &render_target_formats_payload(&[28]),
            )
            .subobject(
                SubobjectKind::DepthStencilFormat,
                &0u32.to_le_bytes(),
            )
            .build()
    }

    #[test]
    fn derives_vertex_attributes_from_input_elements() {
        let bytes = stream();
        let parsed = PipelineStream::parse(&bytes).unwrap();
        let elements = [
            InputElement::parse(&element(2, 0, 0)).unwrap(),
            InputElement::parse(&element(2, 0, 16)).unwrap(),
        ];
        let spec = PipelineSpec::derive(&parsed, ShaderStage::Vertex, 2, &elements).unwrap();
        assert_eq!(spec.abi.vertex_buffers.len(), 1);
        assert_eq!(spec.abi.vertex_buffers[0].stride, 32);
        assert_eq!(
            spec.abi
                .vertex_attributes
                .iter()
                .map(|attribute| (attribute.vgpr, attribute.offset, attribute.format))
                .collect::<Vec<_>>(),
            vec![
                (0, 0, VertexFormat::Float32x4),
                (4, 16, VertexFormat::Float32x4),
            ]
        );
        assert_eq!(spec.abi.constant_buffers[0].slot, 1);
        assert_eq!(spec.abi.constant_buffers[0].size, 8);
        assert_eq!(spec.abi.scalar_constants.len(), 2);
        xenora_shader::validate_graphics_abi(&spec.abi).expect("derived ABI must be valid");
        assert_eq!(spec.render_targets.active(), &[28]);
    }

    #[test]
    fn per_instance_elements_use_the_instance_rate() {
        let bytes = stream();
        let parsed = PipelineStream::parse(&bytes).unwrap();
        let mut raw = element(16, 1, 0);
        raw[24..28].copy_from_slice(&INPUT_PER_INSTANCE.to_le_bytes());
        raw[28..32].copy_from_slice(&1u32.to_le_bytes());
        let elements = [InputElement::parse(&raw).unwrap()];
        let spec = PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &elements).unwrap();
        assert_eq!(spec.abi.vertex_buffers[0].step_rate, InputRate::PerInstance);
        assert_eq!(spec.abi.vertex_attributes[0].format, VertexFormat::Float32x2);
    }

    #[test]
    fn rejects_formats_and_fixed_function_state_the_backend_cannot_execute() {
        let bytes = stream();
        let parsed = PipelineStream::parse(&bytes).unwrap();
        let elements = [InputElement::parse(&element(28, 0, 0)).unwrap()];
        assert_eq!(
            PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &elements).unwrap_err(),
            AbiError::UnsupportedFormat(28)
        );

        let mut bad = PipelineStreamBuilder::new()
            .subobject(
                SubobjectKind::Blend,
                &blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(SubobjectKind::SampleMask, &u32::MAX.to_le_bytes())
            .subobject(SubobjectKind::Rasterizer, &rasterizer_payload(3, 1, true))
            .subobject(SubobjectKind::SampleDesc, &sample_desc_payload(2, 0))
            .subobject(SubobjectKind::InputLayout, &input_layout_payload(0, 0))
            .subobject(SubobjectKind::PrimitiveTopology, &3u32.to_le_bytes())
            .subobject(
                SubobjectKind::RenderTargetFormats,
                &render_target_formats_payload(&[28]),
            )
            .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
            .build();
        let parsed = PipelineStream::parse(&bad).unwrap();
        assert_eq!(
            PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &[]).unwrap_err(),
            AbiError::Unsupported("multisampling")
        );

        // Mutate the topology word to LINE (2).
        bad.clear();
        let mut bytes = stream();
        // The topology subobject is the last but two; rewrite through the
        // builder instead of searching for the word.
        bytes = PipelineStreamBuilder::new()
            .subobject(
                SubobjectKind::Blend,
                &blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(SubobjectKind::SampleMask, &u32::MAX.to_le_bytes())
            .subobject(SubobjectKind::Rasterizer, &rasterizer_payload(3, 1, true))
            .subobject(SubobjectKind::SampleDesc, &sample_desc_payload(1, 0))
            .subobject(SubobjectKind::InputLayout, &input_layout_payload(0, 0))
            .subobject(SubobjectKind::PrimitiveTopology, &2u32.to_le_bytes())
            .subobject(
                SubobjectKind::RenderTargetFormats,
                &render_target_formats_payload(&[28]),
            )
            .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
            .build();
        let parsed = PipelineStream::parse(&bytes).unwrap();
        assert_eq!(
            PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &[]).unwrap_err(),
            AbiError::Unsupported("primitive topology")
        );
    }
}
