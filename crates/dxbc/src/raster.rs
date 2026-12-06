// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded single-sample output-merger and triangle-list reference.
//! Public Windows D3D11.3 functional specification, sections 3.2, 3.4, 7.18,
//! 15.4–15.6 and 17.9–17.11:
//! https://microsoft.github.io/DirectX-Specs/d3d/archive/D3D11_3_FunctionalSpec.htm

use super::{
    DxbcError, Invocation, MAX_TOTAL_STEPS, Shader, ShaderStage, Shared, Texture, Word4,
    run_until_stop, validate,
};

const MAX_VERTICES: usize = 1023;
const MAX_DIMENSION: usize = 512;
const SUBPIXEL: f64 = 256.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepthFormat {
    D32Float,
    D24UnormS8,
}

#[derive(Clone, Copy, Debug)]
pub struct DepthAttachment<'a> {
    pub format: DepthFormat,
    /// D32 float bits, or low 24 bits of depth and high 8 bits of stencil.
    pub words: &'a [u32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compare {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

impl Compare {
    fn passes<T: PartialOrd>(self, incoming: T, stored: T) -> bool {
        match self {
            Self::Never => false,
            Self::Less => incoming < stored,
            Self::Equal => incoming == stored,
            Self::LessEqual => incoming <= stored,
            Self::Greater => incoming > stored,
            Self::NotEqual => incoming != stored,
            Self::GreaterEqual => incoming >= stored,
            Self::Always => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CullMode {
    None,
    Front,
    Back,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Point,
    Linear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressMode {
    Clamp,
    Wrap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplerState {
    pub filter: Filter,
    pub address_u: AddressMode,
    pub address_v: AddressMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlphaBlend {
    SrcAlphaInvSrcAlpha,
    OneZero,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlendState {
    /// When enabled, blend RGB with source alpha and inverse source alpha.
    pub enabled: bool,
    pub write_mask: u8,
    pub alpha: AlphaBlend,
}

/// Stencil operation applied to the high byte of a depth24/stencil8 word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StencilOp {
    Keep,
    Zero,
    Replace,
    IncrementSaturate,
    DecrementSaturate,
    Invert,
    IncrementWrap,
    DecrementWrap,
}

impl StencilOp {
    fn apply(self, stored: u8, reference: u8) -> u8 {
        match self {
            StencilOp::Keep => stored,
            StencilOp::Zero => 0,
            StencilOp::Replace => reference,
            StencilOp::IncrementSaturate => stored.saturating_add(1),
            StencilOp::DecrementSaturate => stored.saturating_sub(1),
            StencilOp::Invert => !stored,
            StencilOp::IncrementWrap => stored.wrapping_add(1),
            StencilOp::DecrementWrap => stored.wrapping_sub(1),
        }
    }
}

/// Per-face stencil operations and the comparison against the reference.
#[derive(Clone, Copy, Debug)]
pub struct StencilFace {
    pub fail: StencilOp,
    pub depth_fail: StencilOp,
    pub pass: StencilOp,
    pub compare: Compare,
}

/// Bounded stencil state: the reference value is uniform per draw and the
/// read/write masks apply to every operation.
#[derive(Clone, Copy, Debug)]
pub struct StencilState {
    pub reference: u8,
    pub read_mask: u8,
    pub write_mask: u8,
    pub front: StencilFace,
    pub back: StencilFace,
}

#[derive(Clone, Copy, Debug)]
pub struct RasterState {
    /// Top-left x/y, width/height, min/max depth.
    pub viewport: [f32; 6],
    /// Left, top, right, bottom in target pixels. Right/bottom are exclusive.
    pub scissor: Option<[i32; 4]>,
    pub cull: CullMode,
    pub front_counter_clockwise: bool,
    pub depth_compare: Option<Compare>,
    pub depth_write: bool,
    pub blend: BlendState,
    pub sampler: SamplerState,
    /// Stencil testing requires a depth24/stencil8 attachment; absent state
    /// leaves the stencil byte of every word untouched.
    pub stencil: Option<StencilState>,
}

pub struct RasterInputs<'a> {
    /// Already gathered input-assembler float4 registers, triangle-list order.
    pub vertices: &'a [[f32; 4]],
    pub auxiliary: &'a [[f32; 4]],
    /// Separate immutable vertex constant buffer zero, in DWORDs.
    pub vertex_cbv: &'a [u32],
    pub extent: [usize; 2],
    /// Tightly packed logical RGBA8 UNORM.
    pub color: &'a [u8],
    pub depth: Option<DepthAttachment<'a>>,
    pub texture: Option<&'a Texture>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RasterResult {
    pub color: Vec<u8>,
    pub depth: Option<Vec<u32>>,
}

fn coordinate(uv: f64, size: usize, mode: AddressMode) -> f64 {
    let normalized = match mode {
        AddressMode::Clamp => uv.clamp(0.0, 1.0),
        AddressMode::Wrap => uv.rem_euclid(1.0),
    };
    normalized * size as f64
}

fn texel(index: i64, size: usize, mode: AddressMode) -> usize {
    match mode {
        AddressMode::Clamp => index.clamp(0, size as i64 - 1) as usize,
        AddressMode::Wrap => index.rem_euclid(size as i64) as usize,
    }
}

pub(super) fn sample_bound(
    texture: &Texture,
    uv: Word4,
    state: SamplerState,
) -> Result<Word4, DxbcError> {
    let [u, v] = [
        f64::from(f32::from_bits(uv[0])),
        f64::from(f32::from_bits(uv[1])),
    ];
    if !u.is_finite() || !v.is_finite() {
        return Err(DxbcError::new(0, "nonfinite texture coordinate"));
    }
    let x = coordinate(u, texture.width, state.address_u);
    let y = coordinate(v, texture.height, state.address_v);
    let fetch = |x, y, c| {
        let x = texel(x, texture.width, state.address_u);
        let y = texel(y, texture.height, state.address_v);
        f64::from(texture.rgba8[(y * texture.width + x) * 4 + c]) / 255.0
    };
    let sampled = match state.filter {
        Filter::Point => std::array::from_fn(|c| fetch(x.floor() as i64, y.floor() as i64, c)),
        Filter::Linear => {
            // D3D normalized coordinates designate texel edges. Linear
            // interpolation is centered on each neighboring texel center.
            let x = x - 0.5;
            let y = y - 0.5;
            let x0 = x.floor() as i64;
            let y0 = y.floor() as i64;
            let fx = x - x0 as f64;
            let fy = y - y0 as f64;
            std::array::from_fn(|c| {
                let top = fetch(x0, y0, c) * (1.0 - fx) + fetch(x0 + 1, y0, c) * fx;
                let bottom = fetch(x0, y0 + 1, c) * (1.0 - fx) + fetch(x0 + 1, y0 + 1, c) * fx;
                top * (1.0 - fy) + bottom * fy
            })
        }
    };
    Ok(sampled.map(|v| (v as f32).to_bits()))
}

#[derive(Clone, Copy, Debug)]
struct Vertex {
    position: [f64; 4],
    varying: [f64; 4],
}

// Clip to the D3D homogeneous volume for finite positive-w input vertices.
// This bounded profile explicitly rejects a nonpositive input w; there are no
// user clip distances, depth-clamp state, or generalized shader semantics.
fn clip_triangle(triangle: [Vertex; 3], perspective: bool) -> Vec<Vertex> {
    let mut polygon = triangle.to_vec();
    for plane in 0..6 {
        let distance = |v: Vertex| {
            let [x, y, z, w] = v.position;
            [w + x, w - x, w + y, w - y, z, w - z][plane]
        };
        let Some(mut previous) = polygon.last().copied() else {
            break;
        };
        let mut previous_distance = distance(previous);
        let mut output = Vec::new();
        for current in polygon {
            let current_distance = distance(current);
            if (previous_distance < 0.0) != (current_distance < 0.0) {
                let t = previous_distance / (previous_distance - current_distance);
                let interpolate = |a: f64, b: f64, t| a * (1.0 - t) + b * t;
                let position = std::array::from_fn(|i| {
                    interpolate(previous.position[i], current.position[i], t)
                });
                // The line parameter after perspective division is t * wb/w.
                let attribute_t = if perspective {
                    t
                } else {
                    t * current.position[3] / position[3]
                };
                let varying = std::array::from_fn(|i| {
                    interpolate(previous.varying[i], current.varying[i], attribute_t)
                });
                output.push(Vertex { position, varying });
            }
            if current_distance >= 0.0 {
                output.push(current);
            }
            previous = current;
            previous_distance = current_distance;
        }
        polygon = output;
    }
    polygon
}

#[derive(Clone, Copy)]
struct ScreenVertex {
    xy: [f64; 2],
    depth: f64,
    reciprocal_w: f64,
    varying: [f64; 4],
}

impl ScreenVertex {
    fn new(v: Vertex, viewport: [f32; 6]) -> Self {
        let [vx, vy, vw, vh, min, max] = viewport.map(f64::from);
        let [x, y, z, w] = v.position;
        let xy = [vx + (x / w + 1.0) * vw * 0.5, vy + (1.0 - y / w) * vh * 0.5];
        // D3D11 requires eight fractional bits of subpixel precision. Compute
        // edge functions from these snapped positions and use them for varying setup.
        let xy = xy.map(|value| (value * SUBPIXEL).round_ties_even() / SUBPIXEL);
        Self {
            xy,
            depth: min + (z / w) * (max - min),
            reciprocal_w: 1.0 / w,
            varying: v.varying,
        }
    }
}

fn edge(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

fn inclusive(a: [f64; 2], b: [f64; 2]) -> bool {
    b[1] < a[1] || (b[1] == a[1] && b[0] > a[0])
}

fn quantize_depth(format: DepthFormat, depth: f64, previous: u32) -> u32 {
    match format {
        DepthFormat::D32Float => (depth as f32).to_bits(),
        DepthFormat::D24UnormS8 => {
            // The depth comparison uses the destination format's precision,
            // rounded to nearest (half up) before comparison (spec 17.11).
            (previous & 0xff00_0000) | (depth * f64::from(0x00ff_ffff) + 0.5).floor() as u32
        }
    }
}

fn depth_pass(compare: Compare, format: DepthFormat, next: u32, previous: u32) -> bool {
    match format {
        DepthFormat::D32Float => compare.passes(f32::from_bits(next), f32::from_bits(previous)),
        DepthFormat::D24UnormS8 => compare.passes(next & 0x00ff_ffff, previous & 0x00ff_ffff),
    }
}

fn color_write(src: [f32; 4], dst: &mut [u8], state: BlendState) {
    let src = src.map(|v| if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) });
    for (i, value) in dst.iter_mut().enumerate() {
        if state.write_mask & (1 << i) == 0 {
            continue;
        }
        let mixed = if state.enabled && (i != 3 || state.alpha == AlphaBlend::SrcAlphaInvSrcAlpha) {
            src[i] * src[3] + (f32::from(*value) / 255.0) * (1.0 - src[3])
        } else {
            src[i]
        };
        *value = (mixed.clamp(0.0, 1.0) * 255.0 + 0.5).floor() as u8;
    }
}

fn validate_inputs(inputs: &RasterInputs<'_>, state: &RasterState) -> Result<(), DxbcError> {
    let [width, height] = inputs.extent;
    let [x, y, w, h, min, max] = state.viewport;
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || inputs.color.len() != width * height * 4
        || inputs.vertices.len() != inputs.auxiliary.len()
        || !(3..=MAX_VERTICES).contains(&inputs.vertices.len())
        || !inputs.vertices.len().is_multiple_of(3)
        || inputs.vertex_cbv.len() > 4 * 4096
        || !inputs.vertex_cbv.len().is_multiple_of(4)
        || inputs
            .vertices
            .iter()
            .chain(inputs.auxiliary)
            .flatten()
            .any(|v| !v.is_finite())
        || state.viewport.iter().any(|v| !v.is_finite())
        || x.abs() > 32767.0
        || y.abs() > 32767.0
        || !(0.0..=32767.0).contains(&w)
        || !(0.0..=32767.0).contains(&h)
        || w == 0.0
        || h == 0.0
        || x + w > 32767.0
        || y + h > 32767.0
        || min < 0.0
        || max > 1.0
        || min > max
        || (inputs.depth.is_none() && state.depth_compare.is_some())
        || (state.depth_compare.is_none() && state.depth_write)
        || (state.stencil.is_some()
            && inputs
                .depth
                .is_none_or(|depth| depth.format != DepthFormat::D24UnormS8))
        || state.blend.write_mask & !15 != 0
        || state.scissor.is_some_and(|[l, t, r, b]| r < l || b < t)
        || inputs.texture.is_some_and(|t| !t.validate())
    {
        return Err(DxbcError::new(0, "invalid raster input or state"));
    }
    if let Some(depth) = inputs.depth
        && (depth.words.len() != width * height
            || (depth.format == DepthFormat::D32Float
                && depth
                    .words
                    .iter()
                    .any(|v| !(0.0..=1.0).contains(&f32::from_bits(*v)))))
    {
        return Err(DxbcError::new(0, "invalid depth attachment"));
    }
    Ok(())
}

/// Validate a separately created graphics shader against the bound execution
/// profile; concrete bindings and runtime initialization are checked at draw.
pub fn validate_graphics_stage(shader: &Shader) -> Result<(), DxbcError> {
    if !matches!(shader.stage, ShaderStage::Vertex | ShaderStage::Pixel) {
        return Err(DxbcError::new(0, "expected graphics stage"));
    }
    validate(shader).map(|_| ())
}

/// Execute a bounded single-sample triangle list over caller-owned attachment
/// snapshots. Returned attachments are independent and can be committed only
/// after all shader and raster operations succeed. No stencil test/update,
/// depth bias, multisampling, primitive restart, or depth-clamp mode is admitted.
pub fn render_bound(
    vertex: &Shader,
    pixel: &Shader,
    inputs: &RasterInputs<'_>,
    state: &RasterState,
) -> Result<RasterResult, DxbcError> {
    render_bound_instanced(vertex, pixel, inputs, state, 1)
}

/// Rasterize `instances` copies of the vertex stream, feeding each vertex
/// invocation its zero-based instance number in the v2 input register —
/// the slot `dcl_input_siv` with the instance-ID system value declares.
pub fn render_bound_instanced(
    vertex: &Shader,
    pixel: &Shader,
    inputs: &RasterInputs<'_>,
    state: &RasterState,
    instances: u32,
) -> Result<RasterResult, DxbcError> {
    if instances == 0 {
        return Err(DxbcError::new(0, "zero-instance draw"));
    }
    if vertex.stage != ShaderStage::Vertex || pixel.stage != ShaderStage::Pixel {
        return Err(DxbcError::new(0, "expected vertex and pixel shader"));
    }
    validate_inputs(inputs, state)?;
    let vs = validate(vertex)?;
    let ps = validate(pixel)?;
    if vs.cbv * 4 > inputs.vertex_cbv.len() || (ps.texture && inputs.texture.is_none()) {
        return Err(DxbcError::new(
            0,
            "missing vertex constant buffer or pixel texture",
        ));
    }
    let mut steps = 0;
    let mut result = RasterResult {
        color: inputs.color.to_vec(),
        depth: inputs.depth.map(|d| d.words.to_vec()),
    };
    let [width, height] = inputs.extent;
    let rect = state.scissor.unwrap_or([0, 0, width as i32, height as i32]);
    for instance in 0..instances {
        let mut transformed = Vec::with_capacity(inputs.vertices.len());
        for (i, (position, auxiliary)) in inputs.vertices.iter().zip(inputs.auxiliary).enumerate() {
            let mut lane = Invocation::new(
                &vs,
                i,
                [
                    position.map(f32::to_bits),
                    auxiliary.map(f32::to_bits),
                    [instance, 0, 0, 0],
                ],
            );
            run_until_stop(
                &mut lane,
                vertex,
                &vs,
                inputs.vertex_cbv,
                &mut [],
                &mut Shared::default(),
                None,
            )?;
            steps += lane.steps;
            if lane.initialized_output != [15; 2] {
                return Err(DxbcError::new(0, "vertex output not fully initialized"));
            }
            let vertex = Vertex {
                position: lane.output[0].map(|v| f64::from(f32::from_bits(v))),
                varying: lane.output[1].map(|v| f64::from(f32::from_bits(v))),
            };
            if vertex
                .position
                .iter()
                .chain(&vertex.varying)
                .any(|v| !v.is_finite())
                || vertex.position[3] <= 0.0
            {
                return Err(DxbcError::new(
                    0,
                    "raster vertices require finite positive w",
                ));
            }
            transformed.push(vertex);
        }
        for triangle in transformed.as_chunks::<3>().0 {
            let polygon = clip_triangle(*triangle, ps.perspective);
            if polygon.len() < 3 {
                continue;
            }
            let screen: Vec<_> = polygon
                .into_iter()
                .map(|v| ScreenVertex::new(v, state.viewport))
                .collect();
            for i in 1..screen.len() - 1 {
                let triangle = [screen[0], screen[i], screen[i + 1]];
                let screen = triangle.map(|v| v.xy);
                let area = edge(screen[0], screen[1], screen[2]);
                if area == 0.0 {
                    continue;
                }
                // Screen y increases downwards, so negative signed area means visual counterclockwise.
                let front = (area < 0.0) == state.front_counter_clockwise;
                if matches!(
                    (state.cull, front),
                    (CullMode::Front, true) | (CullMode::Back, false)
                ) {
                    continue;
                }
                let sign = area.signum();
                let lower = |axis| {
                    screen
                        .iter()
                        .map(|p| p[axis])
                        .fold(f64::INFINITY, f64::min)
                        .floor() as i32
                };
                let upper = |axis| {
                    screen
                        .iter()
                        .map(|p| p[axis])
                        .fold(f64::NEG_INFINITY, f64::max)
                        .ceil() as i32
                };
                let x0 = lower(0).max(0).max(rect[0]).min(width as i32);
                let y0 = lower(1).max(0).max(rect[1]).min(height as i32);
                let x1 = upper(0).max(0).min(rect[2]).min(width as i32);
                let y1 = upper(1).max(0).min(rect[3]).min(height as i32);
                for y in y0..y1 {
                    for x in x0..x1 {
                        steps += 1; // Count coverage work, including failed depth and edge tests.
                        if steps > MAX_TOTAL_STEPS {
                            return Err(DxbcError::new(0, "render instruction budget exhausted"));
                        }
                        let p = [f64::from(x) + 0.5, f64::from(y) + 0.5];
                        let edges: [f64; 3] = std::array::from_fn(|i| {
                            edge(screen[(i + 1) % 3], screen[(i + 2) % 3], p)
                        });
                        let inside = (0..3).all(|i| {
                            let a = screen[(i + 1) % 3];
                            let b = screen[(i + 2) % 3];
                            edges[i] * sign > 0.0
                                || (edges[i] == 0.0
                                    && if sign > 0.0 {
                                        inclusive(a, b)
                                    } else {
                                        inclusive(b, a)
                                    })
                        });
                        if !inside {
                            continue;
                        }
                        let mut weights = edges.map(|v| v / area);
                        let index = y as usize * width + x as usize;
                        let mut next_depth = None;
                        let mut depth_failed = false;
                        let previous_word = result.depth.as_ref().map(|words| words[index]);
                        if let (Some(compare), Some(depth), Some(words)) =
                            (state.depth_compare, inputs.depth, result.depth.as_ref())
                        {
                            let incoming = (0..3)
                                .map(|i| weights[i] * triangle[i].depth)
                                .sum::<f64>()
                                .clamp(f64::from(state.viewport[4]), f64::from(state.viewport[5]));
                            let previous = words[index];
                            let next = quantize_depth(depth.format, incoming, previous);
                            if !depth_pass(compare, depth.format, next, previous) {
                                depth_failed = true;
                            } else if state.depth_write {
                                next_depth = Some(next);
                            }
                        }
                        // Stencil tests read the high byte of the depth24/
                        // stencil8 word; the chosen operation writes through
                        // the write mask even when the pixel is rejected.
                        let mut stencil_update: Option<u8> = None;
                        let mut stencil_rejects = false;
                        if let Some(stencil) = state.stencil {
                            let stored = (previous_word.unwrap_or(0) >> 24) as u8;
                            let face = if front { stencil.front } else { stencil.back };
                            let passes = face.compare.passes(
                                stencil.reference & stencil.read_mask,
                                stored & stencil.read_mask,
                            );
                            let operation = if !passes {
                                stencil_rejects = true;
                                face.fail
                            } else if depth_failed {
                                stencil_rejects = true;
                                face.depth_fail
                            } else {
                                face.pass
                            };
                            let updated = operation.apply(stored, stencil.reference);
                            let masked =
                                (stored & !stencil.write_mask) | (updated & stencil.write_mask);
                            if masked != stored {
                                stencil_update = Some(masked);
                            }
                        }
                        if stencil_rejects {
                            if let (Some(words), Some(byte)) = (&mut result.depth, stencil_update) {
                                words[index] =
                                    (words[index] & 0x00ff_ffff) | (u32::from(byte) << 24);
                            }
                            continue;
                        }
                        if depth_failed {
                            continue;
                        }
                        if ps.perspective {
                            for i in 0..3 {
                                weights[i] *= triangle[i].reciprocal_w;
                            }
                            let sum = weights.iter().sum::<f64>();
                            weights = weights.map(|v| v / sum);
                        }
                        let varying = std::array::from_fn(|c| {
                            ((0..3)
                                .map(|i| weights[i] * triangle[i].varying[c])
                                .sum::<f64>() as f32)
                                .to_bits()
                        });
                        let mut lane = Invocation::new(&ps, 0, [varying, [0; 4], [0; 4]]);
                        lane.sampler = Some(state.sampler);
                        run_until_stop(
                            &mut lane,
                            pixel,
                            &ps,
                            &[],
                            &mut [],
                            &mut Shared::default(),
                            inputs.texture,
                        )?;
                        steps += lane.steps;
                        if steps > MAX_TOTAL_STEPS {
                            return Err(DxbcError::new(0, "render instruction budget exhausted"));
                        }
                        if lane.discarded {
                            continue;
                        }
                        if lane.initialized_output[0] != 15 {
                            return Err(DxbcError::new(0, "pixel output not fully initialized"));
                        }
                        color_write(
                            lane.output[0].map(f32::from_bits),
                            &mut result.color[index * 4..index * 4 + 4],
                            state.blend,
                        );
                        if let Some(words) = &mut result.depth {
                            match (next_depth, stencil_update) {
                                (Some(next), Some(byte)) => {
                                    words[index] = (next & 0x00ff_ffff) | (u32::from(byte) << 24)
                                }
                                (Some(next), None) => words[index] = next,
                                (None, Some(byte)) => {
                                    words[index] =
                                        (words[index] & 0x00ff_ffff) | (u32::from(byte) << 24)
                                }
                                (None, None) => {}
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{ComponentSelection, Instruction, Operand, OperandIndex, OperandModifier};

    fn register(kind: u8, indices: &[u64]) -> Operand {
        Operand {
            kind,
            components: ComponentSelection::Mask(15),
            modifier: OperandModifier::None,
            indices: indices
                .iter()
                .map(|&index| OperandIndex {
                    immediate: Some(index),
                    relative: None,
                })
                .collect(),
            immediate: vec![],
            extensions: vec![],
        }
    }

    fn instruction(
        opcode: u16,
        operands: Vec<Operand>,
        data: Vec<u32>,
        controls: u32,
    ) -> Instruction {
        Instruction {
            offset: 0,
            opcode,
            controls,
            operands,
            data,
            extensions: vec![],
        }
    }

    // Construct a pass-through graphics pair directly using the public SM5
    // register declarations and mov instruction. This deliberately separates
    // the vertex input aperture from the constant register referenced by o1.
    fn shaders(from_cbv: bool) -> (Shader, Shader) {
        let mut vs = vec![
            instruction(95, vec![register(1, &[0])], vec![], 0),
            instruction(95, vec![register(1, &[1])], vec![], 0),
            instruction(103, vec![register(2, &[0])], vec![1], 0),
            instruction(101, vec![register(2, &[1])], vec![], 0),
        ];
        if from_cbv {
            vs.push(instruction(89, vec![register(8, &[0, 4])], vec![], 0));
        }
        vs.extend([
            instruction(54, vec![register(2, &[0]), register(1, &[0])], vec![], 0),
            instruction(
                54,
                vec![
                    register(2, &[1]),
                    if from_cbv {
                        register(8, &[0, 3])
                    } else {
                        register(1, &[1])
                    },
                ],
                vec![],
                0,
            ),
            instruction(62, vec![], vec![], 0),
        ]);
        let ps = vec![
            instruction(98, vec![register(1, &[0])], vec![], 2 << 11),
            instruction(101, vec![register(2, &[0])], vec![], 0),
            instruction(54, vec![register(2, &[0]), register(1, &[0])], vec![], 0),
            instruction(62, vec![], vec![], 0),
        ];
        (
            Shader {
                stage: ShaderStage::Vertex,
                major: 5,
                minor: 0,
                instructions: vs,
            },
            Shader {
                stage: ShaderStage::Pixel,
                major: 5,
                minor: 0,
                instructions: ps,
            },
        )
    }

    fn raster_state() -> RasterState {
        RasterState {
            viewport: [0.0, 0.0, 4.0, 4.0, 0.0, 1.0],
            scissor: None,
            cull: CullMode::None,
            front_counter_clockwise: false,
            depth_compare: None,
            depth_write: false,
            blend: BlendState {
                enabled: false,
                write_mask: 15,
                alpha: AlphaBlend::OneZero,
            },
            sampler: SamplerState {
                filter: Filter::Point,
                address_u: AddressMode::Clamp,
                address_v: AddressMode::Clamp,
            },
            stencil: None,
        }
    }

    // A quad's diagonal passes through four sample centers. Independent
    // arithmetic: every sample inside the scissor should blend exactly once.
    const QUAD: [[f32; 4]; 6] = [
        [-1.0, 1.0, 0.25, 1.0],
        [1.0, 1.0, 0.25, 1.0],
        [-1.0, -1.0, 0.25, 1.0],
        [1.0, 1.0, 0.25, 1.0],
        [1.0, -1.0, 0.25, 1.0],
        [-1.0, -1.0, 0.25, 1.0],
    ];

    #[test]
    fn triangle_list_scissor_blend_and_cull() {
        let (vs, ps) = shaders(false);
        let color = [0, 64, 255, 255].repeat(16);
        let aux = [[1.0, 0.0, 0.0, 0.5]; 6];
        let mut state = raster_state();
        state.scissor = Some([1, 1, 3, 3]);
        state.blend = BlendState {
            enabled: true,
            write_mask: 0b1101,
            alpha: AlphaBlend::OneZero,
        };
        let inputs = RasterInputs {
            vertices: &QUAD,
            auxiliary: &aux,
            vertex_cbv: &[],
            extent: [4, 4],
            color: &color,
            depth: None,
            texture: None,
        };
        let result = render_bound(&vs, &ps, &inputs, &state).unwrap();
        for y in 0..4 {
            for x in 0..4 {
                let expected = if (1..3).contains(&x) && (1..3).contains(&y) {
                    [128, 64, 128, 128]
                } else {
                    [0, 64, 255, 255]
                };
                assert_eq!(
                    &result.color[(y * 4 + x) * 4..(y * 4 + x + 1) * 4],
                    &expected
                );
            }
        }
        state.cull = CullMode::Back;
        assert_eq!(
            render_bound(&vs, &ps, &inputs, &state).unwrap().color,
            result.color
        );
        state.front_counter_clockwise = true;
        assert_eq!(
            render_bound(&vs, &ps, &inputs, &state).unwrap().color,
            color
        );
    }

    #[test]
    fn depth_conversion_and_separate_vertex_cbv() {
        let (vs, ps) = shaders(true);
        let color = [0, 0, 0, 255].repeat(16);
        let aux = [[1.0, 0.0, 0.0, 1.0]; 6];
        // o1 reads vector three, not v1. The visible output is pure green.
        let cbv = [
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            1.0f32.to_bits(),
            0,
            1.0f32.to_bits(),
        ];
        let mut state = raster_state();
        state.depth_compare = Some(Compare::Less);
        state.depth_write = true;
        for (format, old_depth, new_depth) in [
            (DepthFormat::D32Float, 0.5f32.to_bits(), 0.25f32.to_bits()),
            (DepthFormat::D24UnormS8, 0xab80_0000, 0xab40_0000),
        ] {
            let depth = [old_depth; 16];
            let inputs = RasterInputs {
                vertices: &QUAD,
                auxiliary: &aux,
                vertex_cbv: &cbv,
                extent: [4, 4],
                color: &color,
                depth: Some(DepthAttachment {
                    format,
                    words: &depth,
                }),
                texture: None,
            };
            let actual = render_bound(&vs, &ps, &inputs, &state).unwrap();
            assert_eq!(actual.color, [0, 255, 0, 255].repeat(16));
            assert_eq!(actual.depth, Some(vec![new_depth; 16]));
            let depth = [new_depth; 16];
            let inputs = RasterInputs {
                depth: Some(DepthAttachment {
                    format,
                    words: &depth,
                }),
                ..inputs
            };
            let actual = render_bound(&vs, &ps, &inputs, &state).unwrap();
            assert_eq!(actual.color, color);
            assert_eq!(actual.depth, Some(depth.to_vec()));
        }
        assert!(validate_graphics_stage(&vs).is_ok());
        let msl = crate::msl::graphics_msl_bound(&vs, &ps).unwrap();
        assert!(msl.contains("cb [[buffer(2)]]"));
        assert!(crate::msl::graphics_msl(&vs, &ps).is_err());
    }

    #[test]
    fn linear_and_point_wrap_and_clamp() {
        let texture = Texture {
            width: 2,
            height: 2,
            rgba8: vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        };
        let state = SamplerState {
            filter: Filter::Point,
            address_u: AddressMode::Wrap,
            address_v: AddressMode::Clamp,
        };
        let sample = |u: f32, v: f32, state| {
            sample_bound(&texture, [u.to_bits(), v.to_bits(), 0, 0], state)
                .unwrap()
                .map(f32::from_bits)
        };
        assert_eq!(sample(-0.25, 0.25, state), [0.0, 1.0, 0.0, 1.0]);
        let state = SamplerState {
            filter: Filter::Linear,
            ..state
        };
        assert_eq!(sample(0.0, 0.25, state), [0.5, 0.5, 0.0, 1.0]);
        assert_eq!(sample(0.5, 0.5, state), [0.5, 0.5, 0.5, 1.0]);
        let state = SamplerState {
            address_u: AddressMode::Clamp,
            ..state
        };
        assert_eq!(sample(-0.25, 0.25, state), [1.0, 0.0, 0.0, 1.0]);
    }
}
