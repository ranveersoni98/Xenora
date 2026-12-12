// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded parser for a D3D12 pipeline state stream.
//!
//! The subobject type numbers, the alignment of each payload and the public
//! `D3D12_*_DESC` layouts are taken from the public D3D12 headers. The stream
//! Xenora observes on console is presented as one of these streams; every
//! console-specific difference is either validated explicitly (the
//! formats-first render-target layout below) or rejected with a diagnostic.
//!
//! Parsing is structural and tolerant, following larp's stream reader: an
//! unknown subobject type stops the walk and succeeds with what was
//! collected, trailing bytes under eight are ignored, and a final blend or
//! sample-description subobject may omit its alignment tail; only a known
//! subobject overrunning the stream fails. Content validation is opt-in
//! through the typed accessors, so a pipeline that names a state this
//! backend cannot execute is dealt with at the point where it is used
//! instead of being rejected (or silently ignored) at parse time.

use std::fmt;

/// Largest pipeline stream accepted.
pub const MAX_PIPELINE_STREAM_BYTES: usize = 64 * 1024;
/// Largest number of subobjects accepted.
pub const MAX_SUBOBJECTS: usize = 64;

/// Public D3D12 pipeline subobject type numbers, with the console
/// numbering for the mesh stages: the console stream numbers amplification
/// and mesh shaders 23 and 24 where PC numbers them 24 and 25 (larp
/// `pipeline.rs` `subobject`). Variant discriminants therefore carry the
/// console numbers; [`SubobjectKind::from_raw`] additionally accepts the
/// unambiguous PC mesh number 25 as the mesh shader (PC 24 would collide
/// with the console mesh number and is read as console mesh).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum SubobjectKind {
    RootSignature = 0,
    VertexShader = 1,
    PixelShader = 2,
    DomainShader = 3,
    HullShader = 4,
    GeometryShader = 5,
    ComputeShader = 6,
    StreamOutput = 7,
    Blend = 8,
    SampleMask = 9,
    Rasterizer = 10,
    DepthStencil = 11,
    InputLayout = 12,
    IbStripCutValue = 13,
    PrimitiveTopology = 14,
    RenderTargetFormats = 15,
    DepthStencilFormat = 16,
    SampleDesc = 17,
    NodeMask = 18,
    CachedPso = 19,
    Flags = 20,
    DepthStencil1 = 21,
    ViewInstancing = 22,
    AmplificationShader = 23,
    MeshShader = 24,
}

impl SubobjectKind {
    pub const fn from_raw(raw: u32) -> Option<Self> {
        Some(match raw {
            0 => Self::RootSignature,
            1 => Self::VertexShader,
            2 => Self::PixelShader,
            3 => Self::DomainShader,
            4 => Self::HullShader,
            5 => Self::GeometryShader,
            6 => Self::ComputeShader,
            7 => Self::StreamOutput,
            8 => Self::Blend,
            9 => Self::SampleMask,
            10 => Self::Rasterizer,
            11 => Self::DepthStencil,
            12 => Self::InputLayout,
            13 => Self::IbStripCutValue,
            14 => Self::PrimitiveTopology,
            15 => Self::RenderTargetFormats,
            16 => Self::DepthStencilFormat,
            17 => Self::SampleDesc,
            18 => Self::NodeMask,
            19 => Self::CachedPso,
            20 => Self::Flags,
            21 => Self::DepthStencil1,
            22 => Self::ViewInstancing,
            // Console numbering (larp `pipeline.rs`): amplification 23,
            // mesh 24. PC numbers amplification 24 and mesh 25; 24 is
            // ambiguous between the two and is read as the console mesh
            // shader, while PC-only 25 is accepted as mesh too.
            23 => Self::AmplificationShader,
            24 | 25 => Self::MeshShader,
            _ => return None,
        })
    }

    /// Payload alignment in bytes.
    const fn alignment(self) -> usize {
        match self {
            Self::RootSignature
            | Self::VertexShader
            | Self::PixelShader
            | Self::DomainShader
            | Self::HullShader
            | Self::GeometryShader
            | Self::ComputeShader
            | Self::StreamOutput
            | Self::InputLayout
            | Self::CachedPso
            | Self::ViewInstancing
            | Self::AmplificationShader
            | Self::MeshShader => 8,
            _ => 4,
        }
    }

    /// Payload size in bytes, excluding the type word and its padding.
    const fn payload_size(self) -> usize {
        match self {
            // Record sizes follow larp's `subobject` table (type word and
            // padding included): root 16, stages 24, input layout and
            // cached PSO 24, stream output and render-target formats 40,
            // blend 336, rasterizer 48, depth stencil 56, sample desc 16,
            // depth stencil1 64, view instancing 32, the four-byte
            // payloads 8.
            Self::RootSignature => 8,
            Self::CachedPso => 16,
            Self::VertexShader
            | Self::PixelShader
            | Self::DomainShader
            | Self::HullShader
            | Self::GeometryShader
            | Self::ComputeShader
            | Self::AmplificationShader
            | Self::MeshShader => 16,
            Self::StreamOutput => 32,
            Self::Blend => 328,
            Self::SampleMask | Self::IbStripCutValue | Self::PrimitiveTopology => 4,
            Self::Rasterizer => 44,
            Self::DepthStencil => 52,
            Self::DepthStencil1 => 56,
            Self::ViewInstancing => 24,
            Self::InputLayout => 16,
            Self::RenderTargetFormats => 36,
            Self::DepthStencilFormat => 4,
            Self::SampleDesc => 8,
            Self::NodeMask | Self::Flags => 4,
        }
    }
}

/// One parsed subobject: its kind and the payload bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Subobject<'a> {
    pub kind: SubobjectKind,
    pub payload: &'a [u8],
}

/// A structurally validated pipeline stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PipelineStream<'a> {
    pub subobjects: Vec<Subobject<'a>>,
}

/// A rejected pipeline stream or state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PipelineError {
    TooLarge,
    Empty,
    NotAligned,
    Truncated(&'static str),
    UnknownSubobject(u32),
    Duplicate(&'static str),
    OutOfRange(&'static str),
    Unsupported(&'static str),
    Ambiguous(&'static str),
}

impl fmt::Display for PipelineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(formatter, "pipeline stream exceeds the size bound"),
            Self::Empty => write!(formatter, "pipeline stream is empty"),
            Self::NotAligned => write!(formatter, "pipeline stream is not eight-byte aligned"),
            Self::Truncated(what) => write!(formatter, "pipeline stream is truncated in {what}"),
            Self::UnknownSubobject(kind) => {
                write!(formatter, "unknown pipeline subobject type {kind}")
            }
            Self::Duplicate(what) => write!(formatter, "pipeline subobject {what} is repeated"),
            Self::OutOfRange(what) => write!(formatter, "pipeline {what} is out of range"),
            Self::Unsupported(what) => write!(formatter, "pipeline {what} is unsupported"),
            Self::Ambiguous(what) => write!(formatter, "pipeline {what} is ambiguous"),
        }
    }
}

impl std::error::Error for PipelineError {}

fn word(bytes: &[u8], at: usize) -> Result<u32, PipelineError> {
    let end = at
        .checked_add(4)
        .ok_or(PipelineError::OutOfRange("field"))?;
    let raw: [u8; 4] = bytes
        .get(at..end)
        .ok_or(PipelineError::Truncated("field"))?
        .try_into()
        .map_err(|_| PipelineError::Truncated("field"))?;
    Ok(u32::from_le_bytes(raw))
}

fn u64_at(bytes: &[u8], at: usize) -> Result<u64, PipelineError> {
    let end = at
        .checked_add(8)
        .ok_or(PipelineError::OutOfRange("field"))?;
    let raw: [u8; 8] = bytes
        .get(at..end)
        .ok_or(PipelineError::Truncated("field"))?
        .try_into()
        .map_err(|_| PipelineError::Truncated("field"))?;
    Ok(u64::from_le_bytes(raw))
}

impl<'a> PipelineStream<'a> {
    /// Walk the subobject stream.
    ///
    /// Each record starts eight-byte aligned, begins with a four-byte type and
    /// places its payload at the next multiple of the payload alignment. The
    /// next record starts at the next eight-byte boundary after the payload.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, PipelineError> {
        // Larp's stream reader (`pipeline.rs` `create_stream`): walk while
        // at least eight bytes remain; an unknown subobject type stops the
        // walk and succeeds with what was collected; fewer than eight
        // trailing bytes are ignored. The only structural failure is a
        // known subobject whose record (or, for a final blend or sample
        // description, whose data) overruns the stream. Duplicate kinds
        // are kept in order; `get` then answers the last one, matching
        // larp's overwrite-on-read state handling. There is no total-size
        // or subobject-count gate here (the caller bounds the bytes it
        // copies in); the historical `TooLarge`/`Empty`/`NotAligned`/
        // `UnknownSubobject` errors are retained for API compatibility
        // but no longer produced by this walk.
        let mut subobjects = Vec::new();
        let mut offset = 0usize;
        while bytes.len().saturating_sub(offset) >= 8 {
            if offset % 8 != 0 {
                // Defensive stop: padded record ends are eight-aligned and
                // the only unaligned end (a final blend/sample data end)
                // leaves fewer than eight bytes, so this is unreachable in
                // a well-formed walk; stop-and-succeed rather than guess.
                break;
            }
            let raw = word(bytes, offset)?;
            let Some(kind) = SubobjectKind::from_raw(raw) else {
                break;
            };
            let alignment = kind.alignment();
            let payload_start = offset
                .checked_add(4)
                .and_then(|at| {
                    let remainder = at % alignment;
                    if remainder == 0 {
                        Some(at)
                    } else {
                        at.checked_add(alignment - remainder)
                    }
                })
                .ok_or(PipelineError::OutOfRange("payload offset"))?;
            let payload_end = payload_start
                .checked_add(kind.payload_size())
                .ok_or(PipelineError::OutOfRange("payload size"))?;
            let padded_end = payload_end
                .checked_add(7)
                .map(|end| end & !7)
                .ok_or(PipelineError::OutOfRange("next subobject"))?;
            let end = if padded_end <= bytes.len() {
                padded_end
            } else if matches!(kind, SubobjectKind::Blend | SubobjectKind::SampleDesc)
                && payload_end == bytes.len()
            {
                // Final blend (328 data bytes) or sample description (8)
                // without its four-byte alignment tail (larp
                // `subobject_end`).
                payload_end
            } else {
                return Err(PipelineError::Truncated(kind_name(kind)));
            };
            let payload = bytes
                .get(payload_start..payload_end)
                .ok_or(PipelineError::Truncated(kind_name(kind)))?;
            subobjects.push(Subobject { kind, payload });
            offset = end;
        }
        Ok(Self { subobjects })
    }

    /// The payload for `kind`: the last occurrence when a stream repeats
    /// a kind (duplicates are tolerated now; larp's state reader
    /// overwrites on each repeat, so the last one wins there too).
    pub fn get(&self, kind: SubobjectKind) -> Option<&'a [u8]> {
        self.subobjects
            .iter()
            .rev()
            .find(|subobject| subobject.kind == kind)
            .map(|subobject| subobject.payload)
    }

    /// The root signature object address, which must point at a live root
    /// signature owned by the creating device.
    pub fn root_signature(&self) -> Option<u64> {
        self.get(SubobjectKind::RootSignature)
            .and_then(|payload| u64_at(payload, 0).ok())
    }

    pub fn shader(&self, stage: ShaderStageSlot) -> Option<ShaderBytecode> {
        let payload = self.get(stage.kind())?;
        let pointer = u64_at(payload, 0).ok()?;
        let length = u64_at(payload, 8).ok()?;
        Some(ShaderBytecode { pointer, length })
    }

    pub fn input_layout(&self) -> Result<InputLayout, PipelineError> {
        let payload = self
            .get(SubobjectKind::InputLayout)
            .ok_or(PipelineError::Truncated("input layout"))?;
        let pointer = u64_at(payload, 0)?;
        let count = word(payload, 8)?;
        if count > 32 {
            return Err(PipelineError::OutOfRange("input element count"));
        }
        if count > 0 && pointer == 0 {
            return Err(PipelineError::OutOfRange("input element pointer"));
        }
        Ok(InputLayout { pointer, count })
    }

    pub fn sample_desc(&self) -> Result<SampleDesc, PipelineError> {
        let payload = self
            .get(SubobjectKind::SampleDesc)
            .ok_or(PipelineError::Truncated("sample description"))?;
        let count = word(payload, 0)?;
        let quality = word(payload, 4)?;
        if count == 0 || count > 16 {
            return Err(PipelineError::OutOfRange("sample count"));
        }
        Ok(SampleDesc { count, quality })
    }

    pub fn sample_mask(&self) -> Result<u32, PipelineError> {
        let payload = self
            .get(SubobjectKind::SampleMask)
            .ok_or(PipelineError::Truncated("sample mask"))?;
        word(payload, 0)
    }

    pub fn primitive_topology(&self) -> Result<PrimitiveTopology, PipelineError> {
        let payload = self
            .get(SubobjectKind::PrimitiveTopology)
            .ok_or(PipelineError::Truncated("primitive topology"))?;
        PrimitiveTopology::from_raw(word(payload, 0)?)
    }

    /// Render target formats.
    ///
    /// The public structure stores `NumRenderTargets` first. The console
    /// stream Xenora observes stores the eight formats first and the count at
    /// +32. Both are accepted when unambiguous; a stream that satisfies both
    /// readings with different results is rejected rather than guessed at.
    pub fn render_target_formats(&self) -> Result<RenderTargetFormats, PipelineError> {
        let payload = self
            .get(SubobjectKind::RenderTargetFormats)
            .ok_or(PipelineError::Truncated("render target formats"))?;
        let standard_count = word(payload, 0)?;
        let console_count = word(payload, 32)?;
        let standard = (1..=8).contains(&standard_count).then(|| {
            let mut formats = [0u32; 8];
            for (index, format) in formats.iter_mut().enumerate() {
                *format = word(payload, 4 + index * 4).unwrap_or(u32::MAX);
            }
            RenderTargetFormats {
                count: standard_count as u8,
                formats,
            }
        });
        let console = (1..=8).contains(&console_count).then(|| {
            let mut formats = [0u32; 8];
            for (index, format) in formats.iter_mut().enumerate() {
                *format = word(payload, index * 4).unwrap_or(u32::MAX);
            }
            RenderTargetFormats {
                count: console_count as u8,
                formats,
            }
        });
        match (standard, console) {
            (Some(standard), Some(console)) => {
                if standard == console {
                    Ok(standard)
                } else {
                    Err(PipelineError::Ambiguous("render target layouts"))
                }
            }
            (Some(formats), None) | (None, Some(formats)) => Ok(formats),
            (None, None) => Err(PipelineError::OutOfRange("render target count")),
        }
    }

    pub fn depth_stencil_format(&self) -> Result<u32, PipelineError> {
        let payload = self
            .get(SubobjectKind::DepthStencilFormat)
            .ok_or(PipelineError::Truncated("depth stencil format"))?;
        word(payload, 0)
    }

    /// The public `D3D12_BLEND_DESC`. Rejected when a boolean or enum field is
    /// outside its public range. The console stream is not assumed to match
    /// this layout; a mismatch produces a diagnostic instead of a guess.
    pub fn blend(&self) -> Result<PublicBlend, PipelineError> {
        let payload = self
            .get(SubobjectKind::Blend)
            .ok_or(PipelineError::Truncated("blend state"))?;
        // D3D12_BLEND_DESC: two BOOLs then eight D3D12_RENDER_TARGET_BLEND_DESC.
        let alpha_to_coverage = word(payload, 0)?;
        let independent = word(payload, 4)?;
        if alpha_to_coverage > 1 || independent > 1 {
            return Err(PipelineError::Unsupported("blend boolean field"));
        }
        let mut targets = [RenderTargetBlend::DISABLED; 8];
        for (index, target) in targets.iter_mut().enumerate() {
            let at = 8 + index * 40;
            let blend_enable = word(payload, at)?;
            let logic_op_enable = word(payload, at + 4)?;
            if blend_enable > 1 || logic_op_enable > 1 {
                return Err(PipelineError::Unsupported(
                    "render target blend boolean field",
                ));
            }
            let fields = [
                word(payload, at + 8)?,
                word(payload, at + 12)?,
                word(payload, at + 16)?,
                word(payload, at + 20)?,
                word(payload, at + 24)?,
                word(payload, at + 28)?,
            ];
            let logic_op = word(payload, at + 32)?;
            let write_mask = payload[at + 36];
            if fields.iter().any(|&value| !(1..=19).contains(&value))
                || logic_op > 15
                || write_mask > 0xf
            {
                return Err(PipelineError::OutOfRange("blend field"));
            }
            *target = RenderTargetBlend {
                blend_enable: blend_enable != 0,
                logic_op_enable: logic_op_enable != 0,
                src_blend: fields[0] as u8,
                dest_blend: fields[1] as u8,
                blend_op: fields[2] as u8,
                src_blend_alpha: fields[3] as u8,
                dest_blend_alpha: fields[4] as u8,
                blend_op_alpha: fields[5] as u8,
                logic_op: logic_op as u8,
                write_mask,
            };
        }
        Ok(PublicBlend {
            alpha_to_coverage: alpha_to_coverage != 0,
            independent_blend: independent != 0,
            targets,
        })
    }

    /// The public `D3D12_RASTERIZER_DESC`.
    pub fn rasterizer(&self) -> Result<PublicRasterizer, PipelineError> {
        let payload = self
            .get(SubobjectKind::Rasterizer)
            .ok_or(PipelineError::Truncated("rasterizer state"))?;
        let fill_mode = word(payload, 0)?;
        let cull_mode = word(payload, 4)?;
        let front_counter_clockwise = word(payload, 8)?;
        let depth_bias = word(payload, 12)? as i32;
        let depth_bias_clamp = f32::from_bits(word(payload, 16)?);
        let slope_scaled_depth_bias = f32::from_bits(word(payload, 20)?);
        let depth_clip_enable = word(payload, 24)?;
        let multisample_enable = word(payload, 28)?;
        let antialiased_line_enable = word(payload, 32)?;
        let forced_sample_count = word(payload, 36)?;
        let conservative_raster = word(payload, 40)?;
        if !(2..=3).contains(&fill_mode)
            || cull_mode > 3
            || front_counter_clockwise > 1
            || depth_clip_enable > 1
            || multisample_enable > 1
            || antialiased_line_enable > 1
            || forced_sample_count > 16
            || conservative_raster > 3
            || !depth_bias_clamp.is_finite()
            || !slope_scaled_depth_bias.is_finite()
        {
            return Err(PipelineError::OutOfRange("rasterizer field"));
        }
        Ok(PublicRasterizer {
            fill_mode: fill_mode as u8,
            cull_mode: cull_mode as u8,
            front_counter_clockwise: front_counter_clockwise != 0,
            depth_bias,
            depth_bias_clamp,
            slope_scaled_depth_bias,
            depth_clip_enable: depth_clip_enable != 0,
            multisample_enable: multisample_enable != 0,
            antialiased_line_enable: antialiased_line_enable != 0,
            forced_sample_count,
            conservative_raster: conservative_raster as u8,
        })
    }
}

fn kind_name(kind: SubobjectKind) -> &'static str {
    match kind {
        SubobjectKind::RootSignature => "root signature",
        SubobjectKind::VertexShader => "vertex shader",
        SubobjectKind::PixelShader => "pixel shader",
        SubobjectKind::DomainShader => "domain shader",
        SubobjectKind::HullShader => "hull shader",
        SubobjectKind::GeometryShader => "geometry shader",
        SubobjectKind::ComputeShader => "compute shader",
        SubobjectKind::StreamOutput => "stream output",
        SubobjectKind::Blend => "blend",
        SubobjectKind::SampleMask => "sample mask",
        SubobjectKind::Rasterizer => "rasterizer",
        SubobjectKind::DepthStencil => "depth stencil",
        SubobjectKind::InputLayout => "input layout",
        SubobjectKind::IbStripCutValue => "index buffer strip-cut value",
        SubobjectKind::PrimitiveTopology => "primitive topology",
        SubobjectKind::RenderTargetFormats => "render target formats",
        SubobjectKind::DepthStencilFormat => "depth stencil format",
        SubobjectKind::SampleDesc => "sample description",
        SubobjectKind::NodeMask => "node mask",
        SubobjectKind::CachedPso => "cached pipeline state",
        SubobjectKind::Flags => "flags",
        SubobjectKind::DepthStencil1 => "depth stencil1",
        SubobjectKind::ViewInstancing => "view instancing",
        SubobjectKind::AmplificationShader => "amplification shader",
        SubobjectKind::MeshShader => "mesh shader",
    }
}

/// A shader bytecode descriptor from the stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShaderBytecode {
    pub pointer: u64,
    pub length: u64,
}

/// Which stage slot a subobject names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShaderStageSlot {
    Vertex,
    Pixel,
    Domain,
    Hull,
    Geometry,
    Compute,
    Amplification,
    Mesh,
}

impl ShaderStageSlot {
    const fn kind(self) -> SubobjectKind {
        match self {
            Self::Vertex => SubobjectKind::VertexShader,
            Self::Pixel => SubobjectKind::PixelShader,
            Self::Domain => SubobjectKind::DomainShader,
            Self::Hull => SubobjectKind::HullShader,
            Self::Geometry => SubobjectKind::GeometryShader,
            Self::Compute => SubobjectKind::ComputeShader,
            Self::Amplification => SubobjectKind::AmplificationShader,
            Self::Mesh => SubobjectKind::MeshShader,
        }
    }
}

/// `D3D12_INPUT_LAYOUT_DESC` resolved to a guest pointer and count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputLayout {
    pub pointer: u64,
    pub count: u32,
}

/// `DXGI_SAMPLE_DESC`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SampleDesc {
    pub count: u32,
    pub quality: u32,
}

/// `D3D12_PRIMITIVE_TOPOLOGY_TYPE`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrimitiveTopology {
    Point,
    Line,
    Triangle,
    Patch,
    /// Console rectangle lists: three vertices per rectangle, the hardware
    /// completes the fourth corner. The pipeline-stream type value is 19;
    /// the matching command-list topology is 17. These are separate fields
    /// and must not be conflated.
    RectList,
}

impl PrimitiveTopology {
    pub const fn from_raw(raw: u32) -> Result<Self, PipelineError> {
        Ok(match raw {
            1 => Self::Point,
            2 => Self::Line,
            3 => Self::Triangle,
            4 => Self::Patch,
            19 => Self::RectList,
            _ => return Err(PipelineError::OutOfRange("primitive topology")),
        })
    }

    /// The raw pipeline-stream topology word.
    pub const fn raw(self) -> u32 {
        match self {
            Self::Point => 1,
            Self::Line => 2,
            Self::Triangle => 3,
            Self::Patch => 4,
            Self::RectList => 19,
        }
    }
}

/// Resolved render target formats.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RenderTargetFormats {
    pub count: u8,
    pub formats: [u32; 8],
}

impl RenderTargetFormats {
    pub fn active(&self) -> &[u32] {
        &self.formats[..usize::from(self.count)]
    }
}

/// One `D3D12_RENDER_TARGET_BLEND_DESC`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RenderTargetBlend {
    pub blend_enable: bool,
    pub logic_op_enable: bool,
    pub src_blend: u8,
    pub dest_blend: u8,
    pub blend_op: u8,
    pub src_blend_alpha: u8,
    pub dest_blend_alpha: u8,
    pub blend_op_alpha: u8,
    pub logic_op: u8,
    pub write_mask: u8,
}

impl RenderTargetBlend {
    pub const DISABLED: Self = Self {
        blend_enable: false,
        logic_op_enable: false,
        src_blend: 0,
        dest_blend: 0,
        blend_op: 0,
        src_blend_alpha: 0,
        dest_blend_alpha: 0,
        blend_op_alpha: 0,
        logic_op: 0,
        write_mask: 0,
    };
}

/// `D3D12_BLEND_DESC`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublicBlend {
    pub alpha_to_coverage: bool,
    pub independent_blend: bool,
    pub targets: [RenderTargetBlend; 8],
}

/// `D3D12_RASTERIZER_DESC`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PublicRasterizer {
    pub fill_mode: u8,
    pub cull_mode: u8,
    pub front_counter_clockwise: bool,
    pub depth_bias: i32,
    pub depth_bias_clamp: f32,
    pub slope_scaled_depth_bias: f32,
    pub depth_clip_enable: bool,
    pub multisample_enable: bool,
    pub antialiased_line_enable: bool,
    pub forced_sample_count: u32,
    pub conservative_raster: u8,
}

/// Build an authored pipeline stream. Each `subobject` call must supply a
/// payload exactly the size the public structure declares; the builder adds
/// the type word, alignment padding and eight-byte record rounding.
#[derive(Clone, Debug, Default)]
pub struct PipelineStreamBuilder {
    bytes: Vec<u8>,
}

impl PipelineStreamBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subobject(mut self, kind: SubobjectKind, payload: &[u8]) -> Self {
        assert_eq!(payload.len(), kind.payload_size(), "{}", kind_name(kind));
        assert_eq!(self.bytes.len() % 8, 0, "{}", kind_name(kind));
        self.bytes.extend_from_slice(&(kind as u32).to_le_bytes());
        let alignment = kind.alignment();
        while self.bytes.len() % alignment != 0 {
            self.bytes.push(0);
        }
        self.bytes.extend_from_slice(payload);
        while self.bytes.len() % 8 != 0 {
            self.bytes.push(0);
        }
        self
    }

    pub fn build(self) -> Vec<u8> {
        self.bytes
    }
}

pub fn shader_payload(pointer: u64, length: u64) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&pointer.to_le_bytes());
    out[8..].copy_from_slice(&length.to_le_bytes());
    out
}

pub fn root_signature_payload(pointer: u64) -> [u8; 8] {
    pointer.to_le_bytes()
}

pub fn input_layout_payload(pointer: u64, count: u32) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&pointer.to_le_bytes());
    out[8..12].copy_from_slice(&count.to_le_bytes());
    out
}

pub fn sample_desc_payload(count: u32, quality: u32) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&count.to_le_bytes());
    out[4..].copy_from_slice(&quality.to_le_bytes());
    out
}

/// A standard `D3D12_RENDER_TARGET_FORMATS` payload (count first).
pub fn render_target_formats_payload(formats: &[u32]) -> [u8; 36] {
    let mut out = [0u8; 36];
    out[..4].copy_from_slice(&(formats.len() as u32).to_le_bytes());
    for (index, &format) in formats.iter().enumerate() {
        out[4 + index * 4..8 + index * 4].copy_from_slice(&format.to_le_bytes());
    }
    out
}

/// A `D3D12_BLEND_DESC` with blending disabled and the given write masks.
pub fn blend_disabled_payload(write_masks: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 328];
    for block in 0..8 {
        let at = 8 + block * 40;
        for (offset, value) in [(8, 2u32), (12, 1), (16, 1), (20, 2), (24, 1), (28, 1)] {
            out[at + offset..at + offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        out[at + 36] = write_masks.get(block).copied().unwrap_or(0);
    }
    out
}

/// A `D3D12_RASTERIZER_DESC` with zero depth bias.
pub fn rasterizer_payload(fill_mode: u32, cull_mode: u32, front_ccw: bool) -> [u8; 44] {
    let mut out = [0u8; 44];
    out[..4].copy_from_slice(&fill_mode.to_le_bytes());
    out[4..8].copy_from_slice(&cull_mode.to_le_bytes());
    out[8..12].copy_from_slice(&u32::from(front_ccw).to_le_bytes());
    out[24..28].copy_from_slice(&1u32.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 688-byte stream Xenora observed at the console device slot 86.
    const OBSERVED: [u64; 86] = [
        0x0000000000000000,
        0x0000000308730000,
        0x0000000000000001,
        0x000000015688e13c,
        0x00000000000003e0,
        0x0000000000000002,
        0x000000015688fc6f,
        0x00000000000003c4,
        0x0000000000000003,
        0x0000000000000000,
        0x0000000000000000,
        0x0000000000000004,
        0x0000000000000000,
        0x0000000000000000,
        0x0000000000000005,
        0x0000000000000000,
        0x0000000000000000,
        0x0000000000000008,
        0x0000000000000000,
        0x0000000200000000,
        0x0000000100000001,
        0x0000000100000002,
        0x0000000400000001,
        0x000000000000000f,
        0x0000000200000000,
        0x0000000100000001,
        0x0000000100000002,
        0x0000000400000001,
        0x0000000000000000,
        0x0000000200000000,
        0x0000000100000001,
        0x0000000100000002,
        0x0000000400000001,
        0x0000000000000000,
        0x0000000200000000,
        0x0000000100000001,
        0x0000000100000002,
        0x0000000400000001,
        0x0000000000000000,
        0x0000000200000000,
        0x0000000100000001,
        0x0000000100000002,
        0x0000000400000001,
        0x0000000000000000,
        0x0000000200000000,
        0x0000000100000001,
        0x0000000100000002,
        0x0000000400000001,
        0x0000000000000000,
        0x0000000200000000,
        0x0000000100000001,
        0x0000000100000002,
        0x0000000400000001,
        0x0000000000000000,
        0x0000000200000000,
        0x0000000100000001,
        0x0000000100000002,
        0x0000000400000001,
        0x0000000000000000,
        0xffffffff00000009,
        0x000000030000000a,
        0x0000000100000001,
        0x0000000000000000,
        0x0000000000000000,
        0x0000000000000000,
        0x0000000000000000,
        0x0000000000000015,
        0x0000000800000000,
        0x000000ff00000000,
        0x0000000100000001,
        0x0000000800000001,
        0x0000000100000001,
        0x0000000800000001,
        0x0000000000000000,
        0x0000000100000011,
        0x0000000000000000,
        0x000000000000000c,
        0x0000000000000000,
        0x0000000000000000,
        0x000000030000000e,
        0x0000001c0000000f,
        0x0000000000000000,
        0x0000000000000000,
        0x0000000000000000,
        0x0000000100000000,
        0x0000000000000010,
    ];

    fn observed() -> Vec<u8> {
        OBSERVED
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect()
    }

    #[test]
    fn parses_the_observed_slot86_stream() {
        let bytes = observed();
        assert_eq!(bytes.len(), 688);
        let stream = PipelineStream::parse(&bytes).expect("parse observed pipeline stream");
        assert_eq!(
            stream.subobjects.iter().map(|s| s.kind).collect::<Vec<_>>(),
            vec![
                SubobjectKind::RootSignature,
                SubobjectKind::VertexShader,
                SubobjectKind::PixelShader,
                SubobjectKind::DomainShader,
                SubobjectKind::HullShader,
                SubobjectKind::GeometryShader,
                SubobjectKind::Blend,
                SubobjectKind::SampleMask,
                SubobjectKind::Rasterizer,
                SubobjectKind::DepthStencil1,
                SubobjectKind::SampleDesc,
                SubobjectKind::InputLayout,
                SubobjectKind::PrimitiveTopology,
                SubobjectKind::RenderTargetFormats,
                SubobjectKind::DepthStencilFormat,
            ]
        );
        assert_eq!(stream.root_signature(), Some(0x308730000));
        assert_eq!(
            stream.shader(ShaderStageSlot::Vertex),
            Some(ShaderBytecode {
                pointer: 0x1_5688e13c,
                length: 0x3e0,
            })
        );
        assert_eq!(
            stream.shader(ShaderStageSlot::Pixel),
            Some(ShaderBytecode {
                pointer: 0x1_5688fc6f,
                length: 0x3c4,
            })
        );
        assert_eq!(
            stream.input_layout().unwrap(),
            InputLayout {
                pointer: 0,
                count: 0,
            }
        );
        assert_eq!(
            stream.sample_desc().unwrap(),
            SampleDesc {
                count: 1,
                quality: 0,
            }
        );
        assert_eq!(stream.sample_mask().unwrap(), 0xffffffff);
        assert_eq!(
            stream.primitive_topology().unwrap(),
            PrimitiveTopology::Triangle
        );
        let targets = stream.render_target_formats().unwrap();
        assert_eq!(targets.count, 1);
        assert_eq!(targets.active(), &[28]);
        assert_eq!(stream.depth_stencil_format().unwrap(), 0);
        let blend = stream.blend().unwrap();
        assert!(!blend.alpha_to_coverage && !blend.independent_blend);
        let target = blend.targets[0];
        assert!(!target.blend_enable);
        assert_eq!(
            (target.src_blend, target.dest_blend, target.blend_op),
            (2, 1, 1)
        );
        assert_eq!(target.write_mask, 0xf);
        let rasterizer = stream.rasterizer().unwrap();
        assert_eq!(rasterizer.fill_mode, 3);
        assert_eq!(rasterizer.cull_mode, 1);
        assert!(rasterizer.front_counter_clockwise);
        assert!(!rasterizer.depth_clip_enable);
    }

    #[test]
    fn tolerates_duplicate_and_unknown_subobjects() {
        let mut bytes = observed();
        // Rewrite the domain shader type (3 at 0x40) to vertex shader (1):
        // duplicates are tolerated now and kept in order; `get` answers the
        // last one (larp's overwrite-on-read), so the shader slot reads the
        // domain record's (empty) bytecode pair.
        bytes[0x40] = 1;
        let stream = PipelineStream::parse(&bytes).expect("duplicate tolerated");
        assert_eq!(
            stream
                .subobjects
                .iter()
                .filter(|s| s.kind == SubobjectKind::VertexShader)
                .count(),
            2
        );
        assert_eq!(
            stream.shader(ShaderStageSlot::Vertex),
            Some(ShaderBytecode {
                pointer: 0,
                length: 0
            })
        );

        // An unknown type (0x7f at 0x40) stops the walk and succeeds with
        // the subobjects collected before it (root, vertex, pixel).
        let mut bytes = observed();
        bytes[0x40] = 0x7f;
        let stream = PipelineStream::parse(&bytes).expect("unknown stops and succeeds");
        assert_eq!(
            stream.subobjects.iter().map(|s| s.kind).collect::<Vec<_>>(),
            vec![
                SubobjectKind::RootSignature,
                SubobjectKind::VertexShader,
                SubobjectKind::PixelShader,
            ]
        );
        assert_eq!(stream.root_signature(), Some(0x308730000));
    }

    #[test]
    fn tolerates_trailing_bytes_and_rejects_only_known_overruns() {
        // Trailing bytes under eight are ignored (larp's `remaining >= 8`
        // loop condition), including an all-trailing short stream.
        let mut bytes = observed();
        bytes.extend_from_slice(&[0xaa; 4]);
        assert_eq!(PipelineStream::parse(&bytes).unwrap().subobjects.len(), 15);
        assert!(
            PipelineStream::parse(&[0u8; 4])
                .unwrap()
                .subobjects
                .is_empty()
        );
        assert!(PipelineStream::parse(&[]).unwrap().subobjects.is_empty());

        // Twelve bytes starting with a root-signature record: the sixteen
        // byte record overruns, which is the one structural failure left.
        assert_eq!(
            PipelineStream::parse(&[0u8; 12]).unwrap_err(),
            PipelineError::Truncated("root signature")
        );
        let bytes = observed();
        // A root signature record needs sixteen bytes; eight truncates it.
        assert_eq!(
            PipelineStream::parse(&bytes[..8]).unwrap_err(),
            PipelineError::Truncated("root signature")
        );
        // A blend header with only part of its data is an overrun, tail or not.
        let mut short = Vec::new();
        short.extend_from_slice(&8u32.to_le_bytes());
        short.resize(100, 0);
        assert_eq!(
            PipelineStream::parse(&short).unwrap_err(),
            PipelineError::Truncated("blend")
        );
    }

    #[test]
    fn accepts_final_blend_and_sample_without_alignment_tail() {
        // Blend data is 328 bytes after the type word; the padded record
        // is 336. Ending exactly at the data end is accepted.
        let mut blend_only = Vec::new();
        blend_only.extend_from_slice(&8u32.to_le_bytes());
        blend_only.extend_from_slice(&blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(blend_only.len(), 332);
        let stream = PipelineStream::parse(&blend_only).expect("final blend without tail");
        assert_eq!(stream.blend().unwrap().targets[0].write_mask, 0xf);

        // Sample description data is 8 bytes; record data ends at 12.
        let mut sample_only = Vec::new();
        sample_only.extend_from_slice(&17u32.to_le_bytes());
        sample_only.extend_from_slice(&sample_desc_payload(1, 0));
        assert_eq!(sample_only.len(), 12);
        let stream = PipelineStream::parse(&sample_only).expect("final sample desc without tail");
        assert_eq!(
            stream.sample_desc().unwrap(),
            SampleDesc {
                count: 1,
                quality: 0
            }
        );

        // Partial tails (data end + 1..3 bytes) still overrun.
        let mut partial = blend_only.clone();
        partial.push(0);
        assert_eq!(
            PipelineStream::parse(&partial).unwrap_err(),
            PipelineError::Truncated("blend")
        );
    }

    #[test]
    fn console_mesh_numbers_and_pc_mesh_number() {
        // Console: amplification 23, mesh 24. PC mesh 25 also accepted;
        // PC amplification 24 collides with console mesh and reads as mesh.
        assert_eq!(
            SubobjectKind::from_raw(23),
            Some(SubobjectKind::AmplificationShader)
        );
        assert_eq!(SubobjectKind::from_raw(24), Some(SubobjectKind::MeshShader));
        assert_eq!(SubobjectKind::from_raw(25), Some(SubobjectKind::MeshShader));
        assert_eq!(
            SubobjectKind::AmplificationShader as u32,
            23,
            "builder emits the console number"
        );
        assert_eq!(SubobjectKind::MeshShader as u32, 24);

        // A stream carrying only mesh and amplification stages parses and
        // exposes both bytecode descriptors.
        let bytes = PipelineStreamBuilder::new()
            .subobject(
                SubobjectKind::AmplificationShader,
                &shader_payload(0x1000, 16),
            )
            .subobject(SubobjectKind::MeshShader, &shader_payload(0x2000, 16))
            .build();
        assert_eq!(bytes[0], 23);
        assert_eq!(bytes[24], 24);
        let stream = PipelineStream::parse(&bytes).unwrap();
        assert_eq!(
            stream.shader(ShaderStageSlot::Amplification),
            Some(ShaderBytecode {
                pointer: 0x1000,
                length: 16
            })
        );
        assert_eq!(
            stream.shader(ShaderStageSlot::Mesh),
            Some(ShaderBytecode {
                pointer: 0x2000,
                length: 16
            })
        );
    }

    #[test]
    fn parses_a_standard_blend_and_rasterizer() {
        // Vertex-free stream: blend, sample mask, rasterizer, start of topology.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&8u32.to_le_bytes());
        let mut blend = vec![0u8; 328];
        for block in 0..8 {
            let at = 8 + block * 40;
            for (offset, value) in [(8, 2u32), (12, 1), (16, 1), (20, 2), (24, 1), (28, 1)] {
                blend[at + offset..at + offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            blend[at + 36] = 0xf;
        }
        bytes.extend_from_slice(&blend);
        bytes.resize(336, 0);
        bytes.extend_from_slice(&9u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&10u32.to_le_bytes());
        let mut rasterizer = vec![0u8; 44];
        rasterizer[0] = 3;
        rasterizer[4] = 1;
        bytes.extend_from_slice(&rasterizer);
        let stream = PipelineStream::parse(&bytes).unwrap();
        let blend = stream.blend().unwrap();
        assert_eq!(blend.targets[0].write_mask, 0xf);
        assert!(!blend.targets[0].blend_enable);
        let rasterizer = stream.rasterizer().unwrap();
        assert_eq!(rasterizer.fill_mode, 3);
        assert_eq!(rasterizer.cull_mode, 1);
    }
}
