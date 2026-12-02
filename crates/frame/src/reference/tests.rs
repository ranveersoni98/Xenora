// SPDX-License-Identifier: GPL-3.0-or-later

//! Expected texels here are worked out by hand from the triangle geometry,
//! not computed by the renderer under test.

use std::sync::Arc;

use super::*;
use crate::{
    BufferSlice, Elements, Format, Region, SamplerDesc, Scissor, TextureBinding, VertexStream,
    Viewport,
};

const TARGET: u64 = 1;
const BACKGROUND: [u8; 4] = [0, 0, 0, 255];

fn floats(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn constants(values: &[f32]) -> BufferSlice {
    let mut bytes = floats(values);
    bytes.resize(256, 0);
    BufferSlice::snapshot(bytes)
}

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

fn draw(size: u32, vertices: &[([f32; 4], [f32; 4])], tint: [f32; 4]) -> Draw {
    let mut bytes = Vec::new();
    for (position, attribute) in vertices {
        bytes.extend(floats(position));
        bytes.extend(floats(attribute));
    }
    Draw {
        pipeline: PipelineDesc {
            program: Program::Color,
            color_format: Format::Rgba8Unorm,
        },
        viewport: Viewport {
            x: 0.0,
            y: 0.0,
            width: size as f32,
            height: size as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        },
        scissor: None,
        vertices: VertexStream {
            data: BufferSlice::snapshot(bytes),
            stride: 32,
        },
        elements: Elements::Range {
            first: 0,
            count: vertices.len() as u32,
        },
        vertex_constants: constants(&IDENTITY),
        pixel_constants: constants(&tint),
        texture: None,
        sampler: None,
    }
}

fn render(size: u32, draws: Vec<Draw>) -> Vec<u8> {
    let mut backend = SoftwareBackend::new();
    backend
        .create_texture(
            TARGET,
            TextureDesc {
                width: size,
                height: size,
                mip_levels: 1,
                format: Format::Rgba8Unorm,
                render_target: true,
            },
        )
        .expect("target");
    let ops = [
        Op::ClearColor {
            id: TARGET,
            color: [0.0, 0.0, 0.0, 1.0],
        },
        Op::RenderPass {
            color: TARGET,
            draws,
        },
        Op::ReadTexture {
            id: TARGET,
            level: 0,
        },
    ];
    let mut submission = backend.submit(&ops).expect("submit");
    let mut results = submission
        .wait(Duration::ZERO)
        .expect("wait")
        .expect("complete");
    assert_eq!(results.len(), 1);
    let readback = results.pop().expect("one readback");
    (*readback).as_ref().to_vec()
}

fn texel(pixels: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
    let at = ((y * size + x) * 4) as usize;
    pixels[at..at + 4].try_into().expect("texel")
}

fn flat(position: [f32; 2], colour: [f32; 4]) -> ([f32; 4], [f32; 4]) {
    ([position[0], position[1], 0.5, 1.0], colour)
}

#[test]
fn a_shared_diagonal_covers_every_pixel_exactly_once() {
    let red = [1.0, 0.0, 0.0, 1.0];
    let green = [0.0, 1.0, 0.0, 1.0];
    // The two halves of the square split along the diagonal from the top
    // left to the bottom right, which passes through pixel centres.
    let upper = [
        flat([-1.0, 1.0], red),
        flat([1.0, 1.0], red),
        flat([1.0, -1.0], red),
    ];
    let lower = [
        flat([-1.0, 1.0], green),
        flat([1.0, -1.0], green),
        flat([-1.0, -1.0], green),
    ];
    let size = 8;
    let pixels = render(
        size,
        vec![draw(size, &upper, [1.0; 4]), draw(size, &lower, [1.0; 4])],
    );
    for y in 0..size {
        for x in 0..size {
            // On the diagonal x == y. That edge is the left edge of the upper
            // triangle, so the top-left rule gives the pixel to it.
            let expected = if x >= y {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            };
            assert_eq!(texel(&pixels, size, x, y), expected, "pixel ({x}, {y})");
        }
    }
}

#[test]
fn the_vertex_matrix_and_the_pixel_tint_come_from_the_constant_buffers() {
    let white = [1.0; 4];
    let square = [
        flat([-1.0, 1.0], white),
        flat([1.0, 1.0], white),
        flat([1.0, -1.0], white),
        flat([-1.0, 1.0], white),
        flat([1.0, -1.0], white),
        flat([-1.0, -1.0], white),
    ];
    let size = 16;
    let mut call = draw(size, &square, [1.0, 0.5, 0.25, 1.0]);
    // Scale by one half and move the square into the upper right quadrant.
    call.vertex_constants = constants(&[
        0.5, 0.0, 0.0, 0.5, 0.0, 0.5, 0.0, 0.5, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]);
    let pixels = render(size, vec![call]);
    for y in 0..size {
        for x in 0..size {
            let inside = x >= 8 && y < 8;
            let expected = if inside {
                [255, 128, 64, 255]
            } else {
                BACKGROUND
            };
            assert_eq!(texel(&pixels, size, x, y), expected, "pixel ({x}, {y})");
        }
    }
}

#[test]
fn attributes_interpolate_with_perspective_correction() {
    // A full-screen triangle whose right-hand vertex is three times as far
    // away. The attribute runs from 0 at w = 1 to 1 at w = 3.
    let vertices = [
        ([-1.0, 1.0, 0.5, 1.0], [0.0, 0.0, 0.0, 1.0]),
        ([9.0, 3.0, 1.5, 3.0], [1.0, 0.0, 0.0, 1.0]),
        ([-1.0, -3.0, 0.5, 1.0], [0.0, 0.0, 0.0, 1.0]),
    ];
    // In screen space the vertices are (0, 0), (2s, 0) and (0, 2s): the middle
    // one is at ndc (3, 1) after the divide.
    let size = 64;
    let pixels = render(size, vec![draw(size, &vertices, [1.0; 4])]);
    for x in [0, 16, 32, 48, 63] {
        // Screen barycentric of the far vertex at the pixel centre.
        let screen = (x as f64 + 0.5) / f64::from(2 * size);
        let perspective = (screen / 3.0) / ((1.0 - screen) + screen / 3.0);
        let expected = (perspective * 255.0 + 0.5) as i32;
        let got = i32::from(texel(&pixels, size, x, 0)[0]);
        assert!((got - expected).abs() <= 1, "x {x}: {got} != {expected}");
        // Without correction the value would be the screen barycentric.
        let affine = (screen * 255.0 + 0.5) as i32;
        assert!(x == 0 || (affine - expected).abs() > 4);
    }
}

#[test]
fn clipping_keeps_only_the_part_in_the_depth_range() {
    // Depth runs from -0.5 at the left edge to 1.5 at the right edge, so the
    // visible columns are those whose depth is within [0, 1]: the middle half.
    let white = [1.0; 4];
    let vertices = [
        ([-1.0, 1.0, -0.5, 1.0], white),
        ([3.0, 1.0, 3.5, 1.0], white),
        ([-1.0, -3.0, -0.5, 1.0], white),
    ];
    let size = 16;
    let pixels = render(size, vec![draw(size, &vertices, [1.0; 4])]);
    for y in 0..size {
        for x in 0..size {
            let expected = if (4..12).contains(&x) {
                [255; 4]
            } else {
                BACKGROUND
            };
            assert_eq!(texel(&pixels, size, x, y), expected, "pixel ({x}, {y})");
        }
    }
}

#[test]
fn scissor_and_viewport_bound_the_covered_pixels() {
    let white = [1.0; 4];
    let cover = [
        flat([-1.0, 1.0], white),
        flat([3.0, 1.0], white),
        flat([-1.0, -3.0], white),
    ];
    let size = 8;
    let mut call = draw(size, &cover, [1.0; 4]);
    call.viewport = Viewport {
        x: 2.0,
        y: 1.0,
        width: 4.0,
        height: 5.0,
        min_depth: 0.0,
        max_depth: 1.0,
    };
    call.scissor = Some(Scissor {
        left: 0,
        top: 3,
        right: 5,
        bottom: 8,
    });
    let pixels = render(size, vec![call]);
    for y in 0..size {
        for x in 0..size {
            let expected = if (2..5).contains(&x) && (3..6).contains(&y) {
                [255; 4]
            } else {
                BACKGROUND
            };
            assert_eq!(texel(&pixels, size, x, y), expected, "pixel ({x}, {y})");
        }
    }
}

#[test]
fn indexed_elements_apply_the_base_vertex_and_discard_a_partial_triangle() {
    let red = [1.0, 0.0, 0.0, 1.0];
    let blue = [0.0, 0.0, 1.0, 1.0];
    let vertices = [
        flat([-1.0, 1.0], blue),
        flat([3.0, 1.0], blue),
        flat([-1.0, -3.0], blue),
        flat([-1.0, 1.0], red),
        flat([3.0, 1.0], red),
        flat([-1.0, -3.0], red),
    ];
    let size = 4;
    let mut call = draw(size, &vertices, [1.0; 4]);
    call.elements = Elements::Indexed {
        indices: Arc::new(vec![0, 1, 2, 0, 1]),
        base_vertex: 3,
    };
    let pixels = render(size, vec![call]);
    let (texels, _) = pixels.as_chunks::<4>();
    assert!(texels.iter().all(|texel| *texel == [255, 0, 0, 255]));
}

#[test]
fn invalid_ops_execute_nothing() {
    let mut backend = SoftwareBackend::new();
    let desc = TextureDesc {
        width: 4,
        height: 4,
        mip_levels: 1,
        format: Format::Rgba8Unorm,
        render_target: true,
    };
    backend.create_texture(TARGET, desc).expect("target");
    let white = [1.0; 4];
    let mut outside = draw(4, &[flat([0.0, 0.0], white); 3], white);
    outside.elements = Elements::Range { first: 1, count: 3 };
    let ops = [
        Op::ClearColor {
            id: TARGET,
            color: [1.0; 4],
        },
        Op::RenderPass {
            color: TARGET,
            draws: vec![outside],
        },
    ];
    assert!(matches!(
        backend.submit(&ops).map(|_| ()),
        Err(FrameError::OutOfRange(_))
    ));
    let mut submission = backend
        .submit(&[Op::ReadTexture {
            id: TARGET,
            level: 0,
        }])
        .expect("readback");
    let results = submission
        .wait(Duration::ZERO)
        .expect("wait")
        .expect("done");
    let bytes: &[u8] = (*results[0]).as_ref();
    assert!(bytes.iter().all(|&byte| byte == 0), "the clear ran");
    assert!(submission.wait(Duration::ZERO).is_err(), "results once");
    assert_eq!(
        backend.create_texture(TARGET, desc),
        Err(FrameError::Invalid("texture identity already used"))
    );
    assert!(
        backend
            .create_texture(
                2,
                TextureDesc {
                    width: crate::MAX_RENDER_WIDTH + 1,
                    ..desc
                }
            )
            .is_err()
    );
}

const SOURCE: u64 = 2;

/// A quad covering the target whose texture coordinates run from `(0, 0)` to
/// `(span, span)`, sampling `SOURCE` with the explicit level `lod`, or the
/// implicit one when `lod` is negative.
fn textured(size: u32, span: f32, lod: f32, sampler: SamplerDesc) -> Draw {
    let corner = |x: f32, y: f32| {
        let u = (x + 1.0) * 0.5 * span;
        let v = (1.0 - y) * 0.5 * span;
        ([x, y, 0.5, 1.0], [u, v, 0.0, 0.0])
    };
    let vertices = [
        corner(-1.0, 1.0),
        corner(1.0, 1.0),
        corner(1.0, -1.0),
        corner(-1.0, 1.0),
        corner(1.0, -1.0),
        corner(-1.0, -1.0),
    ];
    let mut call = draw(size, &vertices, [1.0; 4]);
    call.pipeline.program = Program::Textured;
    call.pixel_constants = constants(&[1.0, 1.0, 1.0, 1.0, lod, 0.0, 0.0, 0.0]);
    call.texture = Some(TextureBinding {
        id: SOURCE,
        first_level: 0,
        levels: 3,
    });
    call.sampler = Some(sampler);
    call
}

/// A 4 by 4 texture with three levels: a red and green checker, then solid
/// blue, then solid white.
fn sampled(draws: Vec<Draw>, size: u32, extra: &[Op]) -> Vec<u8> {
    let mut backend = SoftwareBackend::new();
    let source = TextureDesc {
        width: 4,
        height: 4,
        mip_levels: 3,
        format: Format::Rgba8Unorm,
        render_target: false,
    };
    backend.create_texture(SOURCE, source).expect("source");
    backend
        .create_texture(
            TARGET,
            TextureDesc {
                width: size,
                height: size,
                mip_levels: 1,
                format: Format::Rgba8Unorm,
                render_target: true,
            },
        )
        .expect("target");
    let checker: Vec<u8> = (0..16)
        .flat_map(|index| {
            if (index % 4 + index / 4) % 2 == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            }
        })
        .collect();
    let upload = |level: u32, bytes: Vec<u8>| Op::UploadTexture {
        id: SOURCE,
        region: Region::whole(&source, level),
        bytes: Arc::new(bytes),
    };
    let mut ops = vec![
        upload(0, checker),
        upload(1, [0, 0, 255, 255].repeat(4)),
        upload(2, [255; 4].to_vec()),
    ];
    ops.extend_from_slice(extra);
    ops.push(Op::RenderPass {
        color: TARGET,
        draws,
    });
    ops.push(Op::ReadTexture {
        id: TARGET,
        level: 0,
    });
    let mut submission = backend.submit(&ops).expect("submit");
    let results = submission
        .wait(Duration::ZERO)
        .expect("wait")
        .expect("done");
    (*results[0]).as_ref().to_vec()
}

#[test]
fn explicit_and_implicit_levels_sample_the_mip_chain() {
    let point = SamplerDesc::nearest_clamp();
    let red = [255, 0, 0, 255];
    let green = [0, 255, 0, 255];
    // One texel per two pixels: level 0 shows the checker.
    let pixels = sampled(vec![textured(8, 1.0, 0.0, point)], 8, &[]);
    for y in 0..8 {
        for x in 0..8 {
            let expected = if (x / 2 + y / 2) % 2 == 0 { red } else { green };
            assert_eq!(texel(&pixels, 8, x, y), expected, "pixel ({x}, {y})");
        }
    }
    for (lod, expected) in [(1.0, [0, 0, 255, 255]), (2.0, [255; 4])] {
        let pixels = sampled(vec![textured(8, 1.0, lod, point)], 8, &[]);
        assert!(pixels.as_chunks::<4>().0.iter().all(|t| *t == expected));
    }
    // Two texels per pixel: the implicit level is 1.
    let pixels = sampled(vec![textured(2, 1.0, -1.0, point)], 2, &[]);
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|t| *t == [0, 0, 255, 255])
    );
}

#[test]
fn a_partial_upload_replaces_only_its_rectangle() {
    let patch = Op::UploadTexture {
        id: SOURCE,
        region: Region {
            level: 0,
            x: 2,
            y: 1,
            width: 2,
            height: 3,
        },
        bytes: Arc::new([9, 8, 7, 255].repeat(6)),
    };
    let pixels = sampled(
        vec![textured(4, 1.0, 0.0, SamplerDesc::nearest_clamp())],
        4,
        &[patch],
    );
    for y in 0..4 {
        for x in 0..4 {
            let expected = if x >= 2 && y >= 1 {
                [9, 8, 7, 255]
            } else if (x + y) % 2 == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            };
            assert_eq!(texel(&pixels, 4, x, y), expected, "pixel ({x}, {y})");
        }
    }
}

#[test]
fn uploads_and_views_outside_the_texture_are_refused() {
    let desc = TextureDesc {
        width: 5,
        height: 3,
        mip_levels: 3,
        format: Format::Rgba8Unorm,
        render_target: false,
    };
    assert_eq!(desc.level_extent(1), (2, 1));
    assert_eq!(desc.level_extent(2), (1, 1));
    assert_eq!(desc.byte_len(), (15 + 2 + 1) * 4);
    assert!(
        TextureDesc {
            mip_levels: 4,
            ..desc
        }
        .validate()
        .is_err()
    );
    let mut backend = SoftwareBackend::new();
    backend.create_texture(SOURCE, desc).expect("source");
    let bad = Region {
        level: 1,
        x: 1,
        y: 0,
        width: 2,
        height: 1,
    };
    let op = Op::UploadTexture {
        id: SOURCE,
        region: bad,
        bytes: Arc::new(vec![0; 8]),
    };
    assert!(backend.submit(&[op]).is_err());
    assert!(
        backend
            .submit(&[Op::ReadTexture {
                id: SOURCE,
                level: 3
            }])
            .is_err()
    );
}
