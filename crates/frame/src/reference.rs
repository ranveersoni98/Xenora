// SPDX-License-Identifier: GPL-3.0-or-later

//! Software reference renderer.
//!
//! Rasterisation follows the Direct3D 11 rules the pipeline relies on: vertex
//! positions snap to 1/256 pixel, a pixel is covered when its centre is inside
//! the triangle or on a top or left edge, attributes interpolate with
//! perspective correction, and triangles are clipped to the depth range
//! before the perspective divide. It shares no code with the Metal backend
//! beyond the description types.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::sampling::{self, Level};
use super::{
    BackendKind, Draw, FrameBackend, FrameError, MAX_REFERENCE_FRAGMENTS, Op, PipelineCacheStats,
    PipelineDesc, Program, Readback, Region, Submission, TextureBinding, TextureDesc, validate_op,
};

/// Subpixel positions per pixel.
const SUBPIXEL: i64 = 256;
/// Guard band, in clip-space `w` multiples, within which `x` and `y` are not
/// clipped geometrically; coverage is bounded by the viewport instead.
const GUARD_BAND: f32 = 16.0;
/// Smallest clip-space `w` that survives clipping.
const MIN_W: f32 = 1.0e-6;

struct Texture {
    desc: TextureDesc,
    /// Tightly packed texels of each level.
    levels: Vec<Vec<u8>>,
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
        let levels = (0..desc.mip_levels)
            .map(|level| vec![0; desc.level_bytes(level)])
            .collect();
        self.textures.insert(id, Texture { desc, levels });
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
                    let texel = encode_color(*color);
                    let (texels, _) = texture.levels[0].as_chunks_mut::<4>();
                    texels.fill(texel);
                }
                Op::RenderPass { color, draws } => {
                    // Validation forbids sampling the target, so it can be
                    // taken out while the draws read other textures.
                    let mut target = self
                        .textures
                        .remove(color)
                        .ok_or(FrameError::Invalid("unknown texture"))?;
                    let drawn = draws.iter().try_for_each(|draw| {
                        if self.pipelines.insert(draw.pipeline) {
                            self.cache.misses += 1;
                        } else {
                            self.cache.hits += 1;
                        }
                        let view = draw.texture.map(|binding| self.view(binding)).transpose()?;
                        draw_triangles(&mut target, draw, view.as_deref())
                    });
                    self.textures.insert(*color, target);
                    drawn?;
                }
                Op::ReadTexture { id, level } => {
                    let texture = self.texture_mut(*id)?;
                    results.push(Box::new(texture.levels[*level as usize].clone()));
                }
            }
        }
        Ok(Box::new(Finished(Some(results))))
    }

    fn pipeline_cache(&self) -> PipelineCacheStats {
        self.cache
    }
}

impl SoftwareBackend {
    fn texture_mut(&mut self, id: u64) -> Result<&mut Texture, FrameError> {
        self.textures
            .get_mut(&id)
            .ok_or(FrameError::Invalid("unknown texture"))
    }

    /// The levels a binding names.
    fn view(&self, binding: TextureBinding) -> Result<Vec<Level<'_>>, FrameError> {
        let texture = self
            .textures
            .get(&binding.id)
            .ok_or(FrameError::Invalid("unknown texture"))?;
        (binding.first_level..binding.first_level + binding.levels)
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
            .collect()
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

fn decode_rgba8(level: &Level<'_>, x: usize, y: usize) -> [f32; 4] {
    let at = (y * level.width as usize + x) * 4;
    std::array::from_fn(|i| f32::from(level.texels[at + i]) / 255.0)
}

/// Bound the host time of one submission before anything executes. Every
/// triangle is charged its viewport area.
fn check_fragment_budget(ops: &[Op]) -> Result<(), FrameError> {
    let mut total = 0u64;
    for op in ops {
        if let Op::RenderPass { draws, .. } = op {
            for draw in draws {
                let width = draw.viewport.width.min(f32::from(u16::MAX)) as u64;
                let height = draw.viewport.height.min(f32::from(u16::MAX)) as u64;
                let triangles = u64::from(draw.elements.count() / 3);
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
    attribute: [f32; 4],
}

impl Vertex {
    fn lerp(a: &Self, b: &Self, t: f32) -> Self {
        let mix = |x: [f32; 4], y: [f32; 4]| -> [f32; 4] {
            std::array::from_fn(|i| x[i] + (y[i] - x[i]) * t)
        };
        Self {
            clip: mix(a.clip, b.clip),
            attribute: mix(a.attribute, b.attribute),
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

fn shade_vertex(draw: &Draw, vertex: u64) -> Result<Vertex, FrameError> {
    let stream = &draw.vertices;
    if !stream.holds(vertex) {
        return Err(FrameError::OutOfRange("vertex outside its stream"));
    }
    let start = vertex as usize * stream.stride as usize;
    let bytes = stream.data.as_slice();
    let position = float4(bytes, start);
    let attribute = float4(bytes, start + 16);
    let constants = draw.vertex_constants.as_slice();
    let clip = std::array::from_fn(|row| dot(float4(constants, row * 16), position));
    Ok(Vertex { clip, attribute })
}

/// Shade a pixel whose attribute is `attribute`; `quad` returns the attribute
/// at the pixel's 2 by 2 quad: its first pixel, one right and one down.
fn shade_pixel(
    draw: &Draw,
    view: Option<&[Level<'_>]>,
    attribute: [f32; 4],
    quad: impl Fn() -> [[f32; 4]; 3],
) -> [f32; 4] {
    let constants = draw.pixel_constants.as_slice();
    let tint = float4(constants, 0);
    let color = match (draw.pipeline.program, view, draw.sampler) {
        (Program::Color, _, _) => attribute,
        (Program::Textured, Some(levels), Some(sampler)) => {
            let explicit = float4(constants, 16)[0];
            let lod = if explicit >= 0.0 {
                explicit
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
                decode_rgba8,
                &sampler,
                attribute[0],
                attribute[1],
                lod,
            )
        }
        // Validation requires a view and a sampler for this program.
        (Program::Textured, _, _) => [0.0; 4],
    };
    std::array::from_fn(|i| color[i] * tint[i])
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
    inverse_w: f32,
    attribute: [f32; 4],
}

fn project(draw: &Draw, vertex: &Vertex) -> Screen {
    let viewport = draw.viewport;
    let inverse_w = 1.0 / vertex.clip[3];
    let ndc_x = vertex.clip[0] * inverse_w;
    let ndc_y = vertex.clip[1] * inverse_w;
    let x = viewport.x + (ndc_x * 0.5 + 0.5) * viewport.width;
    let y = viewport.y + (0.5 - ndc_y * 0.5) * viewport.height;
    Screen {
        x: (f64::from(x) * SUBPIXEL as f64).round() as i64,
        y: (f64::from(y) * SUBPIXEL as f64).round() as i64,
        inverse_w,
        attribute: vertex.attribute,
    }
}

fn draw_triangles(
    target: &mut Texture,
    draw: &Draw,
    view: Option<&[Level<'_>]>,
) -> Result<(), FrameError> {
    let triangles = draw.elements.count() / 3;
    for triangle in 0..triangles {
        let mut shaded = [Vertex {
            clip: [0.0; 4],
            attribute: [0.0; 4],
        }; 3];
        for (corner, out) in shaded.iter_mut().enumerate() {
            let vertex = draw
                .elements
                .vertex(triangle * 3 + corner as u32)
                .ok_or(FrameError::OutOfRange("negative vertex"))?;
            *out = shade_vertex(draw, vertex)?;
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
                target,
                draw,
                view,
                [
                    project(draw, &polygon[0]),
                    project(draw, &polygon[corner - 1]),
                    project(draw, &polygon[corner]),
                ],
            );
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

fn rasterize(
    target: &mut Texture,
    draw: &Draw,
    view: Option<&[Level<'_>]>,
    mut corners: [Screen; 3],
) {
    let mut area = edge(&corners[0], &corners[1], corners[2].x, corners[2].y);
    if area == 0 {
        return;
    }
    if area < 0 {
        corners.swap(1, 2);
        area = -area;
    }
    let [a, b, c] = corners;

    let width = i64::from(target.desc.width);
    let height = i64::from(target.desc.height);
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
    let texel = draw.pipeline.color_format.bytes_per_texel();
    let row = target.desc.row_bytes(0);
    // The attribute at the centre of a pixel, covered or not.
    let attribute_at = |x: i64, y: i64| {
        let centre_x = x * SUBPIXEL + SUBPIXEL / 2;
        let centre_y = y * SUBPIXEL + SUBPIXEL / 2;
        let barycentric = [
            edge(&b, &c, centre_x, centre_y),
            edge(&c, &a, centre_x, centre_y),
            edge(&a, &b, centre_x, centre_y),
        ]
        .map(|weight| (weight as f64 / area as f64) as f32);
        interpolate(&corners, barycentric)
    };
    for y in y0..y1 {
        let centre_y = y * SUBPIXEL + SUBPIXEL / 2;
        for x in x0..x1 {
            let centre_x = x * SUBPIXEL + SUBPIXEL / 2;
            let weight_a = edge(&b, &c, centre_x, centre_y);
            let weight_b = edge(&c, &a, centre_x, centre_y);
            let weight_c = edge(&a, &b, centre_x, centre_y);
            if weight_a < bias_a || weight_b < bias_b || weight_c < bias_c {
                continue;
            }
            let quad = || {
                let (left, top) = (x & !1, y & !1);
                [
                    attribute_at(left, top),
                    attribute_at(left + 1, top),
                    attribute_at(left, top + 1),
                ]
            };
            let color = encode_color(shade_pixel(draw, view, attribute_at(x, y), quad));
            let at = y as usize * row + x as usize * texel;
            target.levels[0][at..at + texel].copy_from_slice(&color);
        }
    }
}

fn interpolate(corners: &[Screen; 3], barycentric: [f32; 3]) -> [f32; 4] {
    let weights: [f32; 3] = std::array::from_fn(|i| barycentric[i] * corners[i].inverse_w);
    let total = weights[0] + weights[1] + weights[2];
    std::array::from_fn(|channel| {
        (weights[0] * corners[0].attribute[channel]
            + weights[1] * corners[1].attribute[channel]
            + weights[2] * corners[2].attribute[channel])
            / total
    })
}

fn unorm8(value: f32) -> u8 {
    if value.is_nan() {
        return 0;
    }
    (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn encode_color(color: [f32; 4]) -> [u8; 4] {
    color.map(unorm8)
}

#[cfg(test)]
mod tests;
