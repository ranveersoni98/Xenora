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
//! therefore derived only from data container states explicitly: the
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
                write!(
                    formatter,
                    "pipeline names an unexpected {} stage",
                    stage.name()
                )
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
            28 => VertexFormat::Unorm8x4,
            30 => VertexFormat::Uint8x4,
            31 => VertexFormat::Snorm8x4,
            32 => VertexFormat::Sint8x4,
            41 => VertexFormat::Float32,
            42 => VertexFormat::Uint32,
            other => return Err(AbiError::UnsupportedFormat(other)),
        })
    }
}

/// Parsed pipeline state. Backend admission checks the selected draw path.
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

/// Exact packed texel widths supported by the opt-in V36.6 color path.
/// No typeless, integer, compressed, depth or planar format is admitted.
pub(crate) fn phoenix_v36_6_color_bpp(format: u32) -> Option<usize> {
    // 61 = DXGI_FORMAT_R8_UNORM, 65 = DXGI_FORMAT_A8_UNORM (1 byte/texel,
    // public dxgiformat.h); both map to the single-channel R8 path.
    match format {
        10 => Some(8),
        24 | 26 | 28 | 29 | 34 | 87 | 91 => Some(4),
        49 | 54 => Some(2),
        61 | 65 => Some(1),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn phoenix_v36_6_color_format_widths() {
    for (fmt, bpp) in [
        (10, 8),
        (24, 4),
        (26, 4),
        (28, 4),
        (29, 4),
        (34, 4),
        (49, 2),
        (54, 2),
        (61, 1),
        (65, 1),
        (87, 4),
        (91, 4),
    ] {
        assert_eq!(phoenix_v36_6_color_bpp(fmt), Some(bpp));
    }
    for fmt in [0, 19, 20, 39, 40, 42, 45, 71, 99] {
        assert_eq!(phoenix_v36_6_color_bpp(fmt), None);
    }
}

// D3D12_DEPTH_STENCIL_DESC / DESC1. Bounded depth-only subset: reject
// stencil testing and depth bounds rather than silently disabling them.
pub(crate) fn phoenix_v368_depth_state(stream: &PipelineStream<'_>) -> Option<[u32; 2]> {
    use crate::pipeline_stream::SubobjectKind as K;
    let z = stream.depth_stencil_format().ok()?;
    if z == 0 {
        return Some([8, 0]);
    }
    if z != 20 {
        return None;
    }
    let a = stream.get(K::DepthStencil);
    let b = stream.get(K::DepthStencil1);
    let raw = match (a, b) {
        (Some(x), None) => x,
        (None, Some(x)) => x,
        _ => return None,
    };
    if raw.len() != 52 && raw.len() != 56 {
        return None;
    }
    let w = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap());
    if w(0) > 1
        || w(4) > 1
        || !(1..=8).contains(&w(8))
        || phoenix_v371_stencil_state(stream).is_none()
        || (raw.len() == 56 && w(52) != 0)
    {
        return None;
    }
    Some(if w(0) == 0 { [8, 0] } else { [w(8), w(4)] })
}
#[cfg(test)]
#[test]
fn phoenix_v36_8_depth_state_translation() {
    use crate::pipeline_stream::{PipelineStreamBuilder, SubobjectKind as K};
    let mut raw = [0u8; 56];
    for (at, n) in [(0, 1u32), (4, 1), (8, 2)] {
        raw[at..at + 4].copy_from_slice(&n.to_le_bytes());
    }
    let make = |raw: &[u8; 56]| {
        PipelineStreamBuilder::new()
            .subobject(K::DepthStencilFormat, &20u32.to_le_bytes())
            .subobject(K::DepthStencil1, raw)
            .build()
    };
    let b = make(&raw);
    assert_eq!(
        phoenix_v368_depth_state(&PipelineStream::parse(&b).unwrap()),
        Some([2, 1])
    );
    raw[..4].fill(0);
    let b = make(&raw);
    assert_eq!(
        phoenix_v368_depth_state(&PipelineStream::parse(&b).unwrap()),
        Some([8, 0])
    );
    raw[12..16].copy_from_slice(&1u32.to_le_bytes());
    let b = make(&raw);
    assert_eq!(
        phoenix_v368_depth_state(&PipelineStream::parse(&b).unwrap()),
        None
    );
}

// Exact public D3D12 fixed-function state, not shader emulation.
pub(crate) fn phoenix_v371_blend(b: &PublicBlend) -> Option<[u8; 8]> {
    attachment_blend(b, 0)
}

pub(crate) fn attachment_blend(b: &PublicBlend, index: usize) -> Option<[u8; 8]> {
    let t = b.targets.get(if b.independent_blend { index } else { 0 })?;
    if b.alpha_to_coverage || t.logic_op_enable || t.write_mask & !15 != 0 {
        return None;
    }
    // D3D12 dual-source factors (SRC1_COLOR 11, INV_SRC1_COLOR 12,
    // SRC1_ALPHA 13, INV_SRC1_ALPHA 14) are refused with every other
    // out-of-range value. The fragment ABI has one colour output per
    // target and `xenora-metal`'s blend model has no Source1 factor, so a
    // dual-source draw has no representable pipeline here.
    if t.blend_enable
        && (![
            t.src_blend,
            t.dest_blend,
            t.src_blend_alpha,
            t.dest_blend_alpha,
        ]
        .iter()
        .all(|v| (1..=10).contains(v))
            || ![t.blend_op, t.blend_op_alpha]
                .iter()
                .all(|v| (1..=5).contains(v)))
    {
        return None;
    }
    Some([
        u8::from(t.blend_enable),
        t.write_mask,
        t.src_blend,
        t.dest_blend,
        t.blend_op,
        t.src_blend_alpha,
        t.dest_blend_alpha,
        t.blend_op_alpha,
    ])
}
// [enabled, read mask, write mask, fail, depth fail, pass, compare].
// Each operation and comparison stores front in the low half and a
// differing back value in the high half. Shared Keep stays exactly 1,
// so the draw write checks cover both faces.
pub(crate) fn phoenix_v371_stencil_state(stream: &PipelineStream<'_>) -> Option<[u32; 7]> {
    use crate::pipeline_stream::SubobjectKind as K;
    let raw = match (stream.get(K::DepthStencil), stream.get(K::DepthStencil1)) {
        (None, None) => return Some([0; 7]),
        (Some(x), None) | (None, Some(x)) => x,
        _ => return None,
    };
    if raw.len() != 52 && raw.len() != 56 {
        return None;
    }
    let w = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap());
    if w(12) == 0 {
        return Some([0; 7]);
    }
    // D3D12_DEPTH_STENCIL_DESC and DESC1 have two byte-sized masks at
    // 16 and 17. Bytes 18..20 only align FrontFace to a DWORD boundary.
    if w(12) != 1 || stream.depth_stencil_format().ok()? != 20 || (raw.len() == 56 && w(52) != 0) {
        return None;
    }
    let pair = |offset| {
        let front = w(offset);
        let back = w(offset + 16);
        if !(1..=8).contains(&front) || !(1..=8).contains(&back) {
            return None;
        }
        Some(if front == back {
            front
        } else {
            front | (back << 16)
        })
    };
    Some([
        1,
        u32::from(raw[16]),
        u32::from(raw[17]),
        pair(20)?,
        pair(24)?,
        pair(28)?,
        pair(32)?,
    ])
}
#[cfg(test)]
#[test]
fn stencil_masks_ignore_alignment_padding_in_both_descriptors() {
    use crate::pipeline_stream::{PipelineStreamBuilder, SubobjectKind as K};
    for (kind, len) in [(K::DepthStencil, 52), (K::DepthStencil1, 56)] {
        for (write, pass, compare) in [(255u8, 3u8, 6u8), (0, 1, 3)] {
            let mut raw = [0u8; 56];
            raw[8] = 1;
            raw[12] = 1;
            raw[16..20].copy_from_slice(&[255, write, 0x37, 0xb5]);
            for face in [20, 36] {
                raw[face] = 1;
                raw[face + 4] = 1;
                raw[face + 8] = pass;
                raw[face + 12] = compare;
            }
            let bytes = PipelineStreamBuilder::new()
                .subobject(K::DepthStencilFormat, &20u32.to_le_bytes())
                .subobject(kind, &raw[..len])
                .build();
            let stream = PipelineStream::parse(&bytes).unwrap();
            assert_eq!(
                phoenix_v371_stencil_state(&stream),
                Some([1, 255, write.into(), 1, 1, pass.into(), compare.into()])
            );
            assert_eq!(phoenix_v368_depth_state(&stream), Some([8, 0]));
        }
    }
}

#[cfg(test)]
#[test]
fn phoenix_v37_1_stencil_parser() {
    use crate::pipeline_stream::{PipelineStreamBuilder, SubobjectKind as K};
    let mut r = [0u8; 56];
    for (o, n) in [
        (8, 8u32),
        (12, 1),
        (16, 65535),
        (20, 1),
        (24, 1),
        (28, 7),
        (32, 3),
        (36, 1),
        (40, 1),
        (44, 7),
        (48, 3),
    ] {
        r[o..o + 4].copy_from_slice(&n.to_le_bytes());
    }
    let build = |r: &[u8; 56]| {
        PipelineStreamBuilder::new()
            .subobject(K::DepthStencilFormat, &20u32.to_le_bytes())
            .subobject(K::DepthStencil1, r)
            .build()
    };
    let b = build(&r);
    let p = PipelineStream::parse(&b).unwrap();
    assert_eq!(
        phoenix_v371_stencil_state(&p),
        Some([1, 255, 255, 1, 1, 7, 3])
    );
    assert_eq!(phoenix_v368_depth_state(&p), Some([8, 0]));
    r[48] = 4;
    let b = build(&r);
    assert_eq!(
        phoenix_v371_stencil_state(&PipelineStream::parse(&b).unwrap()),
        Some([1, 255, 255, 1, 1, 7, 0x0004_0003])
    );
    r[44] = 8;
    let b = build(&r);
    assert_eq!(
        phoenix_v371_stencil_state(&PipelineStream::parse(&b).unwrap()),
        Some([1, 255, 255, 1, 1, 0x0008_0007, 0x0004_0003])
    );
    for offset in (20..52).step_by(4) {
        for invalid in [0, 9] {
            let mut bad = r;
            bad[offset] = invalid;
            let b = build(&bad);
            assert!(phoenix_v371_stencil_state(&PipelineStream::parse(&b).unwrap()).is_none());
        }
    }
}
#[cfg(test)]
#[test]
fn phoenix_v37_1_observed_blend_shapes() {
    use crate::pipeline_stream::RenderTargetBlend;
    let mut b = PublicBlend {
        alpha_to_coverage: false,
        independent_blend: false,
        targets: [RenderTargetBlend::DISABLED; 8],
    };
    for (en, mask, s, d, sa, da) in [
        (true, 15, 5, 6, 2, 6),
        (true, 15, 9, 6, 2, 6),
        (true, 15, 5, 2, 1, 2),
        (true, 15, 2, 6, 2, 6),
        (true, 15, 2, 1, 2, 1),
        (false, 0, 2, 6, 2, 6),
    ] {
        b.targets[0] = RenderTargetBlend {
            blend_enable: en,
            logic_op_enable: false,
            src_blend: s,
            dest_blend: d,
            blend_op: 1,
            src_blend_alpha: sa,
            dest_blend_alpha: da,
            blend_op_alpha: 1,
            logic_op: 4,
            write_mask: mask,
        };
        assert_eq!(
            phoenix_v371_blend(&b),
            Some([u8::from(en), mask, s, d, 1, sa, da, 1])
        );
    }
    b.targets[0].logic_op_enable = true;
    assert!(phoenix_v371_blend(&b).is_none());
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
        Self::derive_with_textures_v366(
            stream,
            stage,
            user_sgprs,
            elements,
            texture_bindings,
            false,
        )
    }

    /// Validate every active format and effective blend equation on the native path.
    pub(crate) fn derive_with_textures_v366(
        stream: &PipelineStream<'_>,
        stage: ShaderStage,
        user_sgprs: u32,
        elements: &[InputElement],
        texture_bindings: Vec<TextureBinding>,
        extended: bool,
    ) -> Result<Self, AbiError> {
        let topology = stream
            .primitive_topology()
            .map_err(|_| AbiError::Unsupported("primitive topology"))?;
        // Rectangle lists (pipeline topology type 19) are admitted: the
        // V44 draw path completes each three-vertex rectangle to two
        // triangles CPU-side from the staged vertex bytes. Point, line and
        // patch topologies stay rejected.
        if !matches!(
            topology,
            PrimitiveTopology::Triangle | PrimitiveTopology::RectList
        ) {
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
        if extended && phoenix_v371_stencil_state(stream).is_none() {
            if std::env::var_os("XENORA_FAULT_TRACE").is_some_and(|v| v == "1") {
                use crate::pipeline_stream::SubobjectKind as K;
                eprintln!(
                    "[stencil-reject] format={depth_format} depth_stencil={:02x?} depth_stencil1={:02x?}",
                    stream.get(K::DepthStencil),
                    stream.get(K::DepthStencil1)
                );
            }
            return Err(AbiError::Unsupported("V37.1 stencil state"));
        }
        if depth_format != 0
            && !(extended
                && std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
                && phoenix_v368_depth_state(stream).is_some())
        {
            return Err(AbiError::Unsupported("depth attachment"));
        }
        let render_targets = stream
            .render_target_formats()
            .map_err(|_| AbiError::Unsupported("render target formats"))?;
        if !(1..=render_targets.formats.len()).contains(&usize::from(render_targets.count)) {
            return Err(AbiError::OutOfRange("render target count"));
        }
        if render_targets.active().iter().any(|&format| {
            format != DXGI_FORMAT_R8G8B8A8_UNORM
                && !(extended && phoenix_v36_6_color_bpp(format).is_some())
        }) {
            return Err(AbiError::Unsupported("render target format"));
        }
        let blend = stream
            .blend()
            .map_err(|_| AbiError::Unsupported("blend state"))?;
        if blend.alpha_to_coverage {
            return Err(AbiError::Unsupported("alpha to coverage"));
        }
        if extended {
            if (0..usize::from(render_targets.count)).any(|i| attachment_blend(&blend, i).is_none())
            {
                return Err(AbiError::Unsupported("V37.1 blend equation"));
            }
            // Inactive attachments have no effect on the PSO.
        } else {
            if blend.targets[0].write_mask != 0xf
                || blend.targets[0].blend_enable
                || blend.targets[0].logic_op_enable
            {
                return Err(AbiError::Unsupported("render target zero blend state"));
            }
            for target in &blend.targets[1..] {
                if target.write_mask != 0 || target.blend_enable || target.logic_op_enable {
                    return Err(AbiError::Unsupported("render target blend state"));
                }
            }
        }
        let rasterizer = stream
            .rasterizer()
            .map_err(|_| AbiError::Unsupported("rasterizer state"))?;
        // Cull NONE(1) and BACK(3) are admitted: the prepared Metal path
        // does not set a cull mode (encoder default applies), which matches
        // BACK culling the guest's full-screen rectangle pipelines use.
        // FRONT(2) stays rejected until the prepared path plumbs cull mode
        // through (frame-API path already maps it in metal frame.rs).
        if rasterizer.fill_mode != 3
            || !matches!(rasterizer.cull_mode, 1 | 3)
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
            indexed_cbvs: Vec::new(),
            vertex_buffers,
            vertex_attributes,
            constant_buffers,
            scalar_constants,
            scalar_buffers: Vec::new(),
            texture_bindings,
            descriptor_origin_slots: Vec::new(),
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
        stream_with_formats(&[28])
    }

    fn stream_with_formats(formats: &[u32]) -> Vec<u8> {
        PipelineStreamBuilder::new()
            .subobject(
                SubobjectKind::Blend,
                &blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(SubobjectKind::SampleMask, &u32::MAX.to_le_bytes())
            .subobject(SubobjectKind::Rasterizer, &rasterizer_payload(3, 1, true))
            .subobject(SubobjectKind::SampleDesc, &sample_desc_payload(1, 0))
            .subobject(SubobjectKind::InputLayout, &input_layout_payload(0, 0))
            .subobject(SubobjectKind::PrimitiveTopology, &3u32.to_le_bytes())
            .subobject(
                SubobjectKind::RenderTargetFormats,
                &render_target_formats_payload(formats),
            )
            .subobject(SubobjectKind::DepthStencilFormat, &0u32.to_le_bytes())
            .build()
    }

    #[test]
    fn shared_and_independent_blend_masks_are_positional() {
        let bytes = stream_with_formats(&[29, 28, 28, 28, 28]);
        let parsed = PipelineStream::parse(&bytes).unwrap();
        let mut b = parsed.blend().unwrap();
        b.targets[0].write_mask = 0;
        b.targets[4].write_mask = 7;
        assert_eq!(attachment_blend(&b, 4).unwrap()[1], 0);
        b.independent_blend = true;
        assert_eq!(attachment_blend(&b, 4).unwrap()[1], 7);
        b.targets[4].logic_op_enable = true;
        assert!(attachment_blend(&b, 4).is_none());
    }

    #[test]
    fn pipeline_spec_preserves_all_active_color_formats() {
        for count in 1..=8 {
            let formats = &[28; 8][..count];
            let bytes = stream_with_formats(formats);
            let parsed = PipelineStream::parse(&bytes).unwrap();
            let spec = PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &[]).unwrap();
            assert_eq!(spec.render_targets.active(), formats);
        }
        let bytes = stream_with_formats(&[28, 28, 28, 28, 0xffff]);
        let parsed = PipelineStream::parse(&bytes).unwrap();
        assert!(matches!(
            PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &[]),
            Err(AbiError::Unsupported("render target format"))
        ));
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
        assert_eq!(
            spec.abi.vertex_attributes[0].format,
            VertexFormat::Float32x2
        );
    }

    #[test]
    fn rejects_formats_and_fixed_function_state_the_backend_cannot_execute() {
        let bytes = stream();
        let parsed = PipelineStream::parse(&bytes).unwrap();
        let elements = [InputElement::parse(&element(27, 0, 0)).unwrap()];
        assert_eq!(
            PipelineSpec::derive(&parsed, ShaderStage::Vertex, 0, &elements).unwrap_err(),
            AbiError::UnsupportedFormat(27)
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

#[cfg(test)]
#[test]
fn phoenix_v37_2_dxgi_packed_vertex_formats() {
    for (code, expected) in [
        (28, VertexFormat::Unorm8x4),
        (30, VertexFormat::Uint8x4),
        (31, VertexFormat::Snorm8x4),
        (32, VertexFormat::Sint8x4),
    ] {
        let element = InputElement {
            semantic_index: 0,
            format: code,
            slot: 0,
            offset: 4,
            classification: 0,
            step_rate: 0,
        };
        assert_eq!(element.vertex_format().unwrap(), expected);
        assert_eq!(expected.byte_width(), 4);
        assert_eq!(expected.components(), 4);
    }
    for code in [27, 29] {
        let element = InputElement {
            semantic_index: 0,
            format: code,
            slot: 0,
            offset: 0,
            classification: 0,
            step_rate: 0,
        };
        assert_eq!(
            element.vertex_format(),
            Err(AbiError::UnsupportedFormat(code))
        );
    }
}
