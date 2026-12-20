// SPDX-License-Identifier: GPL-3.0-or-later

//! Software reference renderer.
//!
//! Rasterisation follows the Direct3D 11 rules the pipeline relies on: vertex
//! positions snap to 1/256 pixel, a pixel is covered when its centre is inside
//! the triangle or on a top or left edge, attributes interpolate with
//! perspective correction, depth interpolates linearly on screen, the stencil
//! and depth tests precede shading, and triangles are clipped to the depth
//! range before the perspective divide. It shares no code with the Metal
//! backend beyond the description types.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::formats::{self, from_half};
use super::sampling::{self, Level};
use super::{
    BackendKind, CullMode, Draw, Format, FrameBackend, FrameError, MAX_REFERENCE_FRAGMENTS, Op,
    PipelineCacheStats, PipelineDesc, Program, Readback, Region, StencilMode, Submission,
    TextureBinding, TextureDesc, validate_op,
};

/// Subpixel positions per pixel.
const SUBPIXEL: i64 = 256;
/// Guard band, in clip-space `w` multiples, within which `x` and `y` are not
/// clipped geometrically; coverage is bounded by the viewport instead.
const GUARD_BAND: f32 = 16.0;
/// Smallest clip-space `w` that survives clipping.
const MIN_W: f32 = 1.0e-6;
/// Interpolated values: the attribute, the instance tint and the light-space
/// position.
const VARYINGS: usize = 12;

struct Texture {
    desc: TextureDesc,
    /// Tightly packed texels of each level of a colour texture.
    levels: Vec<Vec<u8>>,
    /// Depth of a depth-stencil texture.
    depth: Vec<f32>,
    /// Stencil of a texture with a stencil plane.
    stencil: Vec<u8>,
}

impl Texture {
    fn new(desc: TextureDesc) -> Self {
        let texels = desc.width as usize * desc.height as usize;
        let levels = if desc.depth_stencil {
            Vec::new()
        } else {
            (0..desc.mip_levels)
                .map(|level| vec![0; desc.level_bytes(level)])
                .collect()
        };
        Self {
            desc,
            levels,
            depth: if desc.depth_stencil {
                vec![0.0; texels]
            } else {
                Vec::new()
            },
            stencil: if desc.format.has_stencil() {
                vec![0; texels]
            } else {
                Vec::new()
            },
        }
    }

    /// The bytes a readback of `level` produces.
    fn read(&self, level: u32) -> Vec<u8> {
        match self.desc.format {
            Format::D32Float => self
                .depth
                .iter()
                .flat_map(|depth| depth.to_le_bytes())
                .collect(),
            Format::D24UnormS8Uint => self
                .depth
                .iter()
                .zip(&self.stencil)
                .flat_map(|(&depth, &stencil)| formats::d24s8(depth, stencil).to_le_bytes())
                .collect(),
            _ => self.levels[level as usize].clone(),
        }
    }
}

/// The reference implementation of [`FrameBackend`].
#[derive(Default)]
pub struct SoftwareBackend {
    textures: HashMap<u64, Texture>,
    pipelines: HashSet<PipelineDesc>,
    cache: PipelineCacheStats,
}

impl SoftwareBackend {
    /// A backend without textures.
    pub fn new() -> Self {
        Self::default()
    }
}

struct Finished(Option<Vec<Readback>>);

impl Submission for Finished {
    fn wait(&mut self, _timeout: Duration) -> Result<Option<Vec<Readback>>, FrameError> {
        self.0
            .take()
            .map(Some)
            .ok_or(FrameError::Invalid("submission results already taken"))
    }
}

impl FrameBackend for SoftwareBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::SoftwareReference
    }

    fn create_texture(&mut self, id: u64, desc: TextureDesc) -> Result<(), FrameError> {
        desc.validate()?;
        if self.textures.contains_key(&id) {
            return Err(FrameError::Invalid("texture identity already used"));
        }
        self.textures.insert(id, Texture::new(desc));
        Ok(())
    }

    fn destroy_texture(&mut self, id: u64) {
        self.textures.remove(&id);
    }

    fn submit(&mut self, ops: &[Op]) -> Result<Box<dyn Submission>, FrameError> {
        for op in ops {
            validate_op(op, |id| self.textures.get(&id).map(|texture| texture.desc))?;
        }
        check_fragment_budget(ops)?;
        let mut results: Vec<Readback> = Vec::new();
        for op in ops {
            match op {
                Op::UploadTexture { id, region, bytes } => {
                    upload(self.texture_mut(*id)?, *region, bytes);
                }
                Op::ClearColor { id, color } => {
                    let texture = self.texture_mut(*id)?;
                    let texel = formats::encode(texture.desc.format, *color);
                    let size = texture.desc.format.bytes_per_texel();
                    for out in texture.levels[0].chunks_exact_mut(size) {
                        out.copy_from_slice(&texel[..size]);
                    }
                }
                Op::ClearDepthStencil { id, depth, stencil } => {
                    let texture = self.texture_mut(*id)?;
                    if let Some(value) = depth {
                        texture.depth.fill(*value);
                    }
                    if let Some(value) = stencil {
                        texture.stencil.fill(*value);
                    }
                }
                Op::RenderPass {
                    color,
                    depth,
                    draws,
                } => self.render_pass(*color, *depth, draws)?,
                Op::ReadTexture { id, level } => {
                    results.push(Box::new(self.texture_mut(*id)?.read(*level)));
                }
            }
        }
        Ok(Box::new(Finished(Some(results))))
    }

    fn pipeline_cache(&self) -> PipelineCacheStats {
        self.cache
    }
}

/// The targets of a pass, taken out of the texture table while it renders.
/// Validation forbids sampling them.
struct Targets {
    color: Option<Texture>,
    depth: Option<Texture>,
}

/// What a draw samples.
struct Sources<'a> {
    view: Option<(Format, Vec<Level<'a>>)>,
    occluders: Option<&'a Texture>,
}

impl SoftwareBackend {
    fn texture_mut(&mut self, id: u64) -> Result<&mut Texture, FrameError> {
        self.textures
            .get_mut(&id)
            .ok_or(FrameError::Invalid("unknown texture"))
    }

    fn texture(&self, id: u64) -> Result<&Texture, FrameError> {
        self.textures
            .get(&id)
            .ok_or(FrameError::Invalid("unknown texture"))
    }

    fn take(&mut self, id: Option<u64>) -> Result<Option<Texture>, FrameError> {
        id.map(|id| {
            self.textures
                .remove(&id)
                .ok_or(FrameError::Invalid("unknown texture"))
        })
        .transpose()
    }

    fn render_pass(
        &mut self,
        color: Option<u64>,
        depth: Option<u64>,
        draws: &[Draw],
    ) -> Result<(), FrameError> {
        let mut targets = Targets {
            color: self.take(color)?,
            depth: self.take(depth)?,
        };
        let drawn = draws.iter().try_for_each(|draw| {
            if self.pipelines.insert(draw.pipeline) {
                self.cache.misses += 1;
            } else {
                self.cache.hits += 1;
            }
            let sources = Sources {
                view: draw.texture.map(|binding| self.view(binding)).transpose()?,
                occluders: draw
                    .occluders
                    .map(|binding| self.texture(binding.id))
                    .transpose()?,
            };
            draw_triangles(&mut targets, draw, &sources)
        });
        for (id, texture) in [(color, targets.color), (depth, targets.depth)] {
            if let (Some(id), Some(texture)) = (id, texture) {
                self.textures.insert(id, texture);
            }
        }
        drawn
    }

    /// The levels a binding names.
    fn view(&self, binding: TextureBinding) -> Result<(Format, Vec<Level<'_>>), FrameError> {
        let texture = self.texture(binding.id)?;
        let levels = (binding.first_level..binding.first_level + binding.levels)
            .map(|level| {
                let (width, height) = texture.desc.level_extent(level);
                let texels = texture
                    .levels
                    .get(level as usize)
                    .ok_or(FrameError::OutOfRange("shader resource view levels"))?;
                Ok(Level {
                    width,
                    height,
                    texels,
                })
            })
            .collect::<Result<_, FrameError>>()?;
        Ok((texture.desc.format, levels))
    }
}

fn upload(texture: &mut Texture, region: Region, bytes: &[u8]) {
    let texel = texture.desc.format.bytes_per_texel();
    let pitch = texture.desc.row_bytes(region.level);
    let row = region.width as usize * texel;
    let level = &mut texture.levels[region.level as usize];
    for (y, source) in bytes.chunks_exact(row).enumerate() {
        let at = (region.y as usize + y) * pitch + region.x as usize * texel;
        level[at..at + row].copy_from_slice(source);
    }
}

/// The exact value of every 8-bit unorm, so sampling does no division. Each
/// entry is the correctly rounded quotient the per-texel division produced.
static UNORM8: [f32; 256] = {
    let mut table = [0.0; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = i as f32 / 255.0;
        i += 1;
    }
    table
};

/// A sampled texel of a colour format as linear values.
fn decode(format: Format, level: &Level<'_>, x: usize, y: usize) -> [f32; 4] {
    let index = y * level.width as usize + x;
    if format == Format::Rgba16Float {
        let at = index * 8;
        return std::array::from_fn(|i| {
            from_half(u16::from_le_bytes([
                level.texels[at + i * 2],
                level.texels[at + i * 2 + 1],
            ]))
        });
    }
    if format == Format::A8Unorm {
        // One byte per texel and it is alpha: D3D12 samples A8 as
        // (0, 0, 0, a), never as red.
        return [0.0, 0.0, 0.0, UNORM8[level.texels[index] as usize]];
    }
    let at = index * 4;
    let raw: [f32; 4] = std::array::from_fn(|i| UNORM8[level.texels[at + i] as usize]);
    if format == Format::Bgra8Unorm {
        [raw[2], raw[1], raw[0], raw[3]]
    } else {
        raw
    }
}

/// Bound the host time of one submission before anything executes. Every
/// triangle of every instance is charged its viewport area.
fn check_fragment_budget(ops: &[Op]) -> Result<(), FrameError> {
    let mut total = 0u64;
    for op in ops {
        if let Op::RenderPass { draws, .. } = op {
            for draw in draws {
                let width = draw.viewport.width.min(f32::from(u16::MAX)) as u64;
                let height = draw.viewport.height.min(f32::from(u16::MAX)) as u64;
                let triangles =
                    u64::from(draw.elements.count() / 3) * u64::from(draw.instance_count);
                total =
                    total.saturating_add(width.saturating_mul(height).saturating_mul(triangles));
            }
        }
    }
    // Most triangles cover a small part of their viewport, so the charge is
    // sixteen times the work the reference is prepared to do.
    if total > MAX_REFERENCE_FRAGMENTS.saturating_mul(16) {
        return Err(FrameError::OutOfRange("software reference fragment budget"));
    }
    Ok(())
}

/// A shaded vertex.
#[derive(Clone, Copy)]
struct Vertex {
    clip: [f32; 4],
    varying: [f32; VARYINGS],
}

impl Vertex {
    fn lerp(a: &Self, b: &Self, t: f32) -> Self {
        Self {
            clip: std::array::from_fn(|i| a.clip[i] + (b.clip[i] - a.clip[i]) * t),
            varying: std::array::from_fn(|i| a.varying[i] + (b.varying[i] - a.varying[i]) * t),
        }
    }
}

fn float4(bytes: &[u8], offset: usize) -> [f32; 4] {
    std::array::from_fn(|i| {
        let at = offset + i * 4;
        f32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    })
}

fn dot(a: [f32; 4], b: [f32; 4]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
}

/// The four rows of a matrix at byte `offset` applied to `value`.
fn transform(constants: &[u8], offset: usize, value: [f32; 4]) -> [f32; 4] {
    std::array::from_fn(|row| dot(float4(constants, offset + row * 16), value))
}

fn shade_vertex(draw: &Draw, vertex: u64, instance: u32) -> Result<Vertex, FrameError> {
    let stream = &draw.vertices;
    if !stream.holds(vertex) {
        return Err(FrameError::OutOfRange("vertex outside its stream"));
    }
    let start = vertex as usize * stream.stride as usize;
    let bytes = stream.data.as_slice();
    let position = float4(bytes, start);
    let attribute = float4(bytes, start + 16);
    let (offset_scale, tint) = match &draw.instances {
        Some(instances) => {
            let record = u64::from(draw.start_instance) + u64::from(instance);
            if !instances.holds(record) {
                return Err(FrameError::OutOfRange("instance outside its stream"));
            }
            let at = record as usize * instances.stride as usize;
            let bytes = instances.data.as_slice();
            (float4(bytes, at), float4(bytes, at + 16))
        }
        None => ([0.0, 0.0, 0.0, 1.0], [1.0; 4]),
    };
    let constants = draw.vertex_constants.as_slice();
    let step = float4(constants, 64);
    let sv_instance = instance as f32;
    let local = [
        position[0] * offset_scale[3] + offset_scale[0] + sv_instance * step[0],
        position[1] * offset_scale[3] + offset_scale[1] + sv_instance * step[1],
        position[2] * offset_scale[3] + offset_scale[2] + sv_instance * step[2],
        position[3],
    ];
    let light = transform(constants, 80, local);
    let mut varying = [0.0; VARYINGS];
    varying[0..4].copy_from_slice(&attribute);
    varying[4..8].copy_from_slice(&tint);
    varying[8..12].copy_from_slice(&light);
    Ok(Vertex {
        clip: transform(constants, 0, local),
        varying,
    })
}

fn four(varying: &[f32; VARYINGS], start: usize) -> [f32; 4] {
    std::array::from_fn(|i| varying[start + i])
}

/// Whether the light-space position is behind an occluder.
fn shadowed(occluders: &Texture, light: [f32; 4], bias: f32) -> bool {
    if light[3] <= 0.0 {
        return false;
    }
    let [x, y, z] = [
        light[0] / light[3],
        light[1] / light[3],
        light[2] / light[3],
    ];
    let (u, v) = (x * 0.5 + 0.5, 0.5 - y * 0.5);
    if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) || !(0.0..=1.0).contains(&z) {
        return false;
    }
    let (width, height) = (occluders.desc.width, occluders.desc.height);
    let column = ((u * width as f32) as u32).min(width - 1);
    let row = ((v * height as f32) as u32).min(height - 1);
    let held = occluders.depth[(row * width + column) as usize];
    z - bias > held
}

/// Shade a pixel; `quad` returns the varyings at the pixel's 2 by 2 quad: its
/// first pixel, one right and one down.
fn shade_pixel(
    draw: &Draw,
    sources: &Sources<'_>,
    varying: [f32; VARYINGS],
    quad: impl Fn() -> [[f32; VARYINGS]; 3],
) -> [f32; 4] {
    let constants = draw.pixel_constants.as_slice();
    let tint = float4(constants, 0);
    let parameters = float4(constants, 16);
    let color = match (draw.pipeline.program, &sources.view, draw.sampler) {
        (Program::Color, _, _) => four(&varying, 0),
        (Program::Textured | Program::Shadowed, Some((format, levels)), Some(sampler)) => {
            let lod = if parameters[0] >= 0.0 {
                parameters[0]
            } else {
                let [first, across, down] = quad();
                sampling::implicit_lod(
                    &levels[0],
                    [across[0] - first[0], across[1] - first[1]],
                    [down[0] - first[0], down[1] - first[1]],
                )
            };
            sampling::sample(
                levels,
                |level, x, y| decode(*format, level, x, y),
                &sampler,
                varying[0],
                varying[1],
                lod,
            )
        }
        // Validation requires a view and a sampler for these programs.
        (Program::Textured | Program::Shadowed, _, _) => [0.0; 4],
    };
    let instance = four(&varying, 4);
    let mut color: [f32; 4] = std::array::from_fn(|i| color[i] * instance[i] * tint[i]);
    if draw.pipeline.program == Program::Shadowed
        && let Some(occluders) = sources.occluders
        && shadowed(occluders, four(&varying, 8), parameters[1])
    {
        for channel in &mut color[..3] {
            *channel *= parameters[2];
        }
    }
    color
}

/// The signed distance of a vertex to each clip plane; inside is
/// non-negative.
fn plane_distance(vertex: &Vertex, plane: usize) -> f32 {
    let [x, y, z, w] = vertex.clip;
    match plane {
        0 => w - MIN_W,
        1 => z,
        2 => w - z,
        3 => GUARD_BAND * w - x,
        4 => GUARD_BAND * w + x,
        5 => GUARD_BAND * w - y,
        _ => GUARD_BAND * w + y,
    }
}

/// Sutherland-Hodgman clipping in homogeneous coordinates.
fn clip_triangle(triangle: [Vertex; 3]) -> Vec<Vertex> {
    let mut polygon = triangle.to_vec();
    for plane in 0..7 {
        if polygon.is_empty() {
            break;
        }
        let mut next = Vec::with_capacity(polygon.len() + 1);
        for (index, current) in polygon.iter().enumerate() {
            let previous = &polygon[(index + polygon.len() - 1) % polygon.len()];
            let inside = plane_distance(current, plane);
            let before = plane_distance(previous, plane);
            if (inside >= 0.0) != (before >= 0.0) {
                next.push(Vertex::lerp(previous, current, before / (before - inside)));
            }
            if inside >= 0.0 {
                next.push(*current);
            }
        }
        polygon = next;
    }
    polygon
}

/// A vertex in window coordinates.
#[derive(Clone, Copy)]
struct Screen {
    x: i64,
    y: i64,
    z: f32,
    inverse_w: f32,
    varying: [f32; VARYINGS],
}

fn project(draw: &Draw, vertex: &Vertex) -> Screen {
    let viewport = draw.viewport;
    let inverse_w = 1.0 / vertex.clip[3];
    let ndc: [f32; 3] = std::array::from_fn(|i| vertex.clip[i] * inverse_w);
    let x = viewport.x + (ndc[0] * 0.5 + 0.5) * viewport.width;
    let y = viewport.y + (0.5 - ndc[1] * 0.5) * viewport.height;
    Screen {
        x: (f64::from(x) * SUBPIXEL as f64).round() as i64,
        y: (f64::from(y) * SUBPIXEL as f64).round() as i64,
        z: viewport.min_depth + ndc[2] * (viewport.max_depth - viewport.min_depth),
        inverse_w,
        varying: vertex.varying,
    }
}

fn draw_triangles(
    targets: &mut Targets,
    draw: &Draw,
    sources: &Sources<'_>,
) -> Result<(), FrameError> {
    let triangles = draw.elements.count() / 3;
    for instance in 0..draw.instance_count {
        for triangle in 0..triangles {
            let mut shaded = [Vertex {
                clip: [0.0; 4],
                varying: [0.0; VARYINGS],
            }; 3];
            for (corner, out) in shaded.iter_mut().enumerate() {
                let vertex = draw
                    .elements
                    .vertex(triangle * 3 + corner as u32)
                    .ok_or(FrameError::OutOfRange("negative vertex"))?;
                *out = shade_vertex(draw, vertex, instance)?;
            }
            if shaded
                .iter()
                .any(|vertex| vertex.clip.iter().any(|value| !value.is_finite()))
            {
                continue;
            }
            let polygon = clip_triangle(shaded);
            for corner in 2..polygon.len() {
                rasterize(
                    targets,
                    draw,
                    sources,
                    [
                        project(draw, &polygon[0]),
                        project(draw, &polygon[corner - 1]),
                        project(draw, &polygon[corner]),
                    ],
                );
            }
        }
    }
    Ok(())
}

/// Twice the signed area of `(a, b, p)`; positive when `p` is to the right of
/// the edge from `a` to `b` on a screen whose rows grow downwards.
fn edge(a: &Screen, b: &Screen, x: i64, y: i64) -> i128 {
    i128::from(b.x - a.x) * i128::from(y - a.y) - i128::from(b.y - a.y) * i128::from(x - a.x)
}

/// Whether a centre exactly on the edge from `a` to `b` of a positive-area
/// triangle is covered: top edges run rightwards, left edges run upwards.
fn is_top_left(a: &Screen, b: &Screen) -> bool {
    (a.y == b.y && b.x > a.x) || b.y < a.y
}

/// The pixel range `[low, high)` whose centres may fall inside `[min, max]`
/// subpixels, limited to `[0, limit)`.
fn pixel_range(min: i64, max: i64, limit: i64) -> (i64, i64) {
    let low = (min - SUBPIXEL / 2).div_euclid(SUBPIXEL).max(0);
    let high = (max - SUBPIXEL / 2).div_euclid(SUBPIXEL) + 2;
    (low.min(limit), high.clamp(0, limit))
}

/// The pixel range whose centres lie in the half-open span
/// `[start, start + length)`.
fn centre_range(start: f32, length: f32) -> (i64, i64) {
    let low = (f64::from(start) - 0.5).ceil() as i64;
    let high = (f64::from(start) + f64::from(length) - 0.5).ceil() as i64;
    (low, high)
}

/// Run the stencil and depth tests of one pixel and apply their writes.
fn depth_stencil(target: &mut Texture, draw: &Draw, index: usize, depth: f32) -> bool {
    let Some(state) = draw.pipeline.depth else {
        return true;
    };
    if state.stencil == StencilMode::TestEqual && target.stencil[index] != draw.stencil_reference {
        return false;
    }
    if state.test && !state.compare.passes(depth, target.depth[index]) {
        return false;
    }
    if state.write {
        target.depth[index] = depth;
    }
    if state.stencil == StencilMode::Replace {
        target.stencil[index] = draw.stencil_reference;
    }
    true
}

fn rasterize(targets: &mut Targets, draw: &Draw, sources: &Sources<'_>, mut corners: [Screen; 3]) {
    let mut area = edge(&corners[0], &corners[1], corners[2].x, corners[2].y);
    if area == 0 {
        return;
    }
    // A positive area is clockwise on a screen whose rows grow downwards.
    let front = (area > 0) != draw.pipeline.front_counter_clockwise;
    match draw.pipeline.cull {
        CullMode::Back if !front => return,
        CullMode::Front if front => return,
        _ => {}
    }
    if area < 0 {
        corners.swap(1, 2);
        area = -area;
    }
    let [a, b, c] = corners;

    let Some(extent) = targets
        .color
        .as_ref()
        .or(targets.depth.as_ref())
        .map(|target| (target.desc.width, target.desc.height))
    else {
        return;
    };
    let (width, height) = (i64::from(extent.0), i64::from(extent.1));
    let (mut x0, mut x1) = pixel_range(a.x.min(b.x).min(c.x), a.x.max(b.x).max(c.x), width);
    let (mut y0, mut y1) = pixel_range(a.y.min(b.y).min(c.y), a.y.max(b.y).max(c.y), height);
    let (view_x0, view_x1) = centre_range(draw.viewport.x, draw.viewport.width);
    let (view_y0, view_y1) = centre_range(draw.viewport.y, draw.viewport.height);
    x0 = x0.max(view_x0);
    x1 = x1.min(view_x1);
    y0 = y0.max(view_y0);
    y1 = y1.min(view_y1);
    if let Some(rect) = draw.scissor {
        x0 = x0.max(i64::from(rect.left));
        x1 = x1.min(i64::from(rect.right));
        y0 = y0.max(i64::from(rect.top));
        y1 = y1.min(i64::from(rect.bottom));
    }

    let bias = |a: &Screen, b: &Screen| i128::from(!is_top_left(a, b));
    let (bias_a, bias_b, bias_c) = (bias(&b, &c), bias(&c, &a), bias(&a, &b));
    let barycentric = |x: i64, y: i64| {
        let centre_x = x * SUBPIXEL + SUBPIXEL / 2;
        let centre_y = y * SUBPIXEL + SUBPIXEL / 2;
        [
            edge(&b, &c, centre_x, centre_y),
            edge(&c, &a, centre_x, centre_y),
            edge(&a, &b, centre_x, centre_y),
        ]
    };
    let fraction = |weights: [i128; 3]| weights.map(|weight| (weight as f64 / area as f64) as f32);
    // The varyings at the centre of a pixel, covered or not.
    let varying_at = |x: i64, y: i64| interpolate(&corners, fraction(barycentric(x, y)));
    // All four pixels of a 2 by 2 quad ask for the same three pixels, so the
    // last answer is kept instead of interpolating them again.
    let quad_cache = std::cell::RefCell::new(None);
    let quad_at = |x: i64, y: i64| -> [[f32; VARYINGS]; 3] {
        let key = (x & !1, y & !1);
        if let Some((cached, values)) = &*quad_cache.borrow()
            && *cached == key
        {
            return *values;
        }
        let (left, top) = key;
        let values = [
            varying_at(left, top),
            varying_at(left + 1, top),
            varying_at(left, top + 1),
        ];
        *quad_cache.borrow_mut() = Some((key, values));
        values
    };
    for y in y0..y1 {
        for x in x0..x1 {
            let weights = barycentric(x, y);
            if weights[0] < bias_a || weights[1] < bias_b || weights[2] < bias_c {
                continue;
            }
            let shares = fraction(weights);
            let index = (y * width + x) as usize;
            if let Some(target) = &mut targets.depth {
                let depth = shares[0] * a.z + shares[1] * b.z + shares[2] * c.z;
                if !depth_stencil(target, draw, index, depth) {
                    continue;
                }
            }
            let Some(target) = &mut targets.color else {
                continue;
            };
            let quad = || quad_at(x, y);
            let color = shade_pixel(draw, sources, interpolate(&corners, shares), quad);
            let size = target.desc.format.bytes_per_texel();
            let texel = formats::encode(target.desc.format, color);
            target.levels[0][index * size..index * size + size].copy_from_slice(&texel[..size]);
        }
    }
}

fn interpolate(corners: &[Screen; 3], barycentric: [f32; 3]) -> [f32; VARYINGS] {
    let weights: [f32; 3] = std::array::from_fn(|i| barycentric[i] * corners[i].inverse_w);
    let total = weights[0] + weights[1] + weights[2];
    std::array::from_fn(|channel| {
        (weights[0] * corners[0].varying[channel]
            + weights[1] * corners[1].varying[channel]
            + weights[2] * corners[2].varying[channel])
            / total
    })
}

#[cfg(test)]
mod tests;
