// SPDX-License-Identifier: GPL-3.0-or-later

//! Expected texels here are worked out by hand from the triangle geometry,
//! not computed by the renderer under test.

use std::sync::Arc;

use super::*;
use crate::{
    BufferSlice, CompareFunction, DepthState, Elements, Format, Region, SamplerDesc, Scissor,
    TextureBinding, VertexStream, Viewport,
};
use crate::{CullMode, StencilMode};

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
        pipeline: PipelineDesc::color(Program::Color, Format::Rgba8Unorm),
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
        occluders: None,
        instances: None,
        instance_count: 1,
        start_instance: 0,
        stencil_reference: 0,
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
                depth_stencil: false,
            },
        )
        .expect("target");
    let ops = [
        Op::ClearColor {
            id: TARGET,
            color: [0.0, 0.0, 0.0, 1.0],
        },
        Op::RenderPass {
            color: Some(TARGET),
            depth: None,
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
        depth_stencil: false,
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
            color: Some(TARGET),
            depth: None,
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
        depth_stencil: false,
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
                depth_stencil: false,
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
        color: Some(TARGET),
        depth: None,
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
        depth_stencil: false,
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

const DEPTH: u64 = 3;
const SHADOW: u64 = 4;

fn target_desc(size: u32, format: Format) -> TextureDesc {
    TextureDesc {
        width: size,
        height: size,
        mip_levels: 1,
        format,
        render_target: !format.is_depth(),
        depth_stencil: format.is_depth(),
    }
}

fn execute(backend: &mut SoftwareBackend, ops: &[Op]) -> Vec<Vec<u8>> {
    let mut submission = backend.submit(ops).expect("submit");
    submission
        .wait(Duration::ZERO)
        .expect("wait")
        .expect("done")
        .iter()
        .map(|readback| (**readback).as_ref().to_vec())
        .collect()
}

fn depth_state(format: Format, compare: CompareFunction, stencil: StencilMode) -> DepthState {
    DepthState {
        format,
        test: true,
        write: true,
        compare,
        stencil,
    }
}

/// A triangle covering the whole viewport at depth `z`.
fn cover(size: u32, z: f32, colour: [f32; 4]) -> Draw {
    draw(
        size,
        &[
            ([-1.0, 1.0, z, 1.0], colour),
            ([3.0, 1.0, z, 1.0], colour),
            ([-1.0, -3.0, z, 1.0], colour),
        ],
        [1.0; 4],
    )
}

#[test]
fn the_depth_test_keeps_the_nearer_surface_in_either_order() {
    let size = 4;
    let mut backend = SoftwareBackend::new();
    backend
        .create_texture(TARGET, target_desc(size, Format::Bgra8Unorm))
        .expect("colour");
    backend
        .create_texture(DEPTH, target_desc(size, Format::D32Float))
        .expect("depth");
    let with_depth = |mut call: Draw| {
        call.pipeline.color_format = Some(Format::Bgra8Unorm);
        call.pipeline.depth = Some(depth_state(
            Format::D32Float,
            CompareFunction::Less,
            StencilMode::Disabled,
        ));
        call
    };
    let results = execute(
        &mut backend,
        &[
            Op::ClearColor {
                id: TARGET,
                color: [0.0; 4],
            },
            Op::ClearDepthStencil {
                id: DEPTH,
                depth: Some(1.0),
                stencil: None,
            },
            Op::RenderPass {
                color: Some(TARGET),
                depth: Some(DEPTH),
                draws: vec![
                    with_depth(cover(size, 0.25, [1.0, 0.0, 0.0, 1.0])),
                    with_depth(cover(size, 0.75, [0.0, 1.0, 0.0, 1.0])),
                ],
            },
            Op::ReadTexture {
                id: TARGET,
                level: 0,
            },
            Op::ReadTexture {
                id: DEPTH,
                level: 0,
            },
        ],
    );
    // BGRA order: red is the third byte.
    assert!(
        results[0]
            .as_chunks::<4>()
            .0
            .iter()
            .all(|t| *t == [0, 0, 255, 255])
    );
    assert!(
        results[1]
            .as_chunks::<4>()
            .0
            .iter()
            .all(|t| f32::from_le_bytes(*t) == 0.25)
    );
}

#[test]
fn stencil_values_gate_later_draws() {
    let size = 4;
    let mut backend = SoftwareBackend::new();
    backend
        .create_texture(TARGET, target_desc(size, Format::Rgba16Float))
        .expect("colour");
    backend
        .create_texture(DEPTH, target_desc(size, Format::D24UnormS8Uint))
        .expect("depth");
    let staged = |mut call: Draw, stencil, reference| {
        call.pipeline.color_format = Some(Format::Rgba16Float);
        call.pipeline.depth = Some(depth_state(
            Format::D24UnormS8Uint,
            CompareFunction::Always,
            stencil,
        ));
        call.stencil_reference = reference;
        call
    };
    let mut mark = staged(cover(size, 0.5, [1.0; 4]), StencilMode::Replace, 7);
    mark.scissor = Some(Scissor {
        left: 0,
        top: 0,
        right: 2,
        bottom: 4,
    });
    let gated = staged(
        cover(size, 1.0, [0.5, -2.0, 4.0, 1.0]),
        StencilMode::TestEqual,
        7,
    );
    let results = execute(
        &mut backend,
        &[
            Op::ClearDepthStencil {
                id: DEPTH,
                depth: Some(1.0),
                stencil: Some(1),
            },
            Op::RenderPass {
                color: Some(TARGET),
                depth: Some(DEPTH),
                draws: vec![mark, gated],
            },
            Op::ReadTexture {
                id: TARGET,
                level: 0,
            },
            Op::ReadTexture {
                id: DEPTH,
                level: 0,
            },
        ],
    );
    for (index, texel) in results[0].as_chunks::<8>().0.iter().enumerate() {
        let expected = if index % 4 < 2 {
            // Binary16 of 0.5, -2.0, 4.0 and 1.0.
            [0x00, 0x38, 0x00, 0xc0, 0x00, 0x44, 0x00, 0x3c]
        } else {
            [0; 8]
        };
        assert_eq!(*texel, expected, "texel {index}");
    }
    for (index, texel) in results[1].as_chunks::<4>().0.iter().enumerate() {
        let expected = if index % 4 < 2 {
            0x07ff_ffff
        } else {
            0x01ff_ffff
        };
        assert_eq!(u32::from_le_bytes(*texel), expected, "depth texel {index}");
    }
}

#[test]
fn culling_follows_the_screen_winding() {
    let size = 4;
    for (cull, counter_clockwise_front, drawn) in [
        (CullMode::None, false, true),
        // The covering triangle is clockwise on screen.
        (CullMode::Back, false, true),
        (CullMode::Front, false, false),
        (CullMode::Back, true, false),
        (CullMode::Front, true, true),
    ] {
        let mut call = cover(size, 0.5, [1.0; 4]);
        call.pipeline.cull = cull;
        call.pipeline.front_counter_clockwise = counter_clockwise_front;
        let pixels = render(size, vec![call]);
        let expected = if drawn { [255; 4] } else { BACKGROUND };
        assert_eq!(texel(&pixels, size, 1, 1), expected, "{cull:?}");
    }
}

#[test]
fn instances_read_their_records_and_count_from_zero() {
    let size = 8;
    // A quad over the left quarter of the target.
    let quad = [
        flat([-1.0, 1.0], [1.0; 4]),
        flat([-0.5, 1.0], [1.0; 4]),
        flat([-0.5, -1.0], [1.0; 4]),
        flat([-1.0, 1.0], [1.0; 4]),
        flat([-0.5, -1.0], [1.0; 4]),
        flat([-1.0, -1.0], [1.0; 4]),
    ];
    let mut call = draw(size, &quad, [1.0; 4]);
    // Each instance moves half a unit right for every SV_InstanceID, and its
    // record, which starts at record 1, sets its tint.
    let mut vertex_constants = IDENTITY.to_vec();
    vertex_constants.extend([0.5, 0.0, 0.0, 0.0]);
    call.vertex_constants = constants(&vertex_constants);
    let records = [
        [0.0, 0.0, 0.0, 1.0, 9.0, 9.0, 9.0, 9.0],
        [0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0],
        [0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
        // The third instance is also moved right by its record.
        [0.5, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0],
    ];
    call.instances = Some(VertexStream {
        data: BufferSlice::snapshot(floats(records.as_flattened())),
        stride: 32,
    });
    call.instance_count = 3;
    call.start_instance = 1;
    let pixels = render(size, vec![call.clone()]);
    for y in 0..size {
        for x in 0..size {
            let expected = match x {
                0 | 1 => [255, 0, 0, 255],
                2 | 3 => [0, 255, 0, 255],
                // Instance 2: step 1.0 plus offset 0.5.
                6 | 7 => [0, 0, 255, 255],
                _ => BACKGROUND,
            };
            assert_eq!(texel(&pixels, size, x, y), expected, "pixel ({x}, {y})");
        }
    }
    call.instance_count = 4;
    let mut backend = SoftwareBackend::new();
    backend
        .create_texture(TARGET, target_desc(size, Format::Rgba8Unorm))
        .expect("target");
    assert!(
        backend
            .submit(&[Op::RenderPass {
                color: Some(TARGET),
                depth: None,
                draws: vec![call],
            }])
            .is_err(),
        "the fourth record is past the stream"
    );
}

#[test]
fn a8_clear_and_read_keep_one_alpha_byte_per_texel() {
    let mut backend = SoftwareBackend::new();
    backend
        .create_texture(
            TARGET,
            TextureDesc {
                width: 2,
                height: 1,
                mip_levels: 1,
                format: Format::A8Unorm,
                render_target: true,
                depth_stencil: false,
            },
        )
        .expect("target");
    let ops = [
        Op::ClearColor {
            id: TARGET,
            // Only alpha is stored; RGB must not leak into the byte.
            color: [1.0, 0.5, 0.0, 0.25],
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
    let readback = results.pop().expect("one readback");
    // 0.25 unorm8 is 64, one byte per texel.
    assert_eq!((*readback).as_ref(), &[64, 64]);
}

#[test]
fn a_depth_only_pass_shadows_the_next_pass() {
    let size = 8;
    let mut backend = SoftwareBackend::new();
    backend
        .create_texture(SHADOW, target_desc(4, Format::D32Float))
        .expect("shadow map");
    backend
        .create_texture(TARGET, target_desc(size, Format::Rgba8Unorm))
        .expect("colour");
    backend
        .create_texture(SOURCE, target_desc(1, Format::Rgba8Unorm))
        .expect("albedo");
    // The occluder covers the left half of the light's view at depth 0.25.
    let mut occluder = draw(
        4,
        &[
            flat([-1.0, 1.0], [1.0; 4]),
            flat([0.0, 1.0], [1.0; 4]),
            flat([0.0, -1.0], [1.0; 4]),
            flat([-1.0, 1.0], [1.0; 4]),
            flat([0.0, -1.0], [1.0; 4]),
            flat([-1.0, -1.0], [1.0; 4]),
        ],
        [1.0; 4],
    );
    occluder.pipeline.color_format = None;
    occluder.pipeline.depth = Some(depth_state(
        Format::D32Float,
        CompareFunction::Less,
        StencilMode::Disabled,
    ));
    for position in 0..6 {
        // Depth 0.25 for the occluder.
        let bytes = std::sync::Arc::make_mut(&mut occluder.vertices.data.bytes);
        bytes[position * 32 + 8..position * 32 + 12].copy_from_slice(&0.25f32.to_le_bytes());
    }
    // The floor fills the view at depth 0.5, lit from the same direction.
    let mut floor = cover(size, 0.5, [0.0; 4]);
    floor.pipeline.program = Program::Shadowed;
    let mut vertex_constants = IDENTITY.to_vec();
    vertex_constants.extend([0.0; 4]);
    vertex_constants.extend(IDENTITY);
    floor.vertex_constants = constants(&vertex_constants);
    // White tint, level zero, bias 0.01 and shadow factor 0.25.
    floor.pixel_constants = constants(&[1.0, 1.0, 1.0, 1.0, 0.0, 0.01, 0.25, 0.0]);
    floor.texture = Some(TextureBinding {
        id: SOURCE,
        first_level: 0,
        levels: 1,
    });
    floor.sampler = Some(SamplerDesc::nearest_clamp());
    floor.occluders = Some(TextureBinding {
        id: SHADOW,
        first_level: 0,
        levels: 1,
    });
    let results = execute(
        &mut backend,
        &[
            Op::UploadTexture {
                id: SOURCE,
                region: Region::whole(&target_desc(1, Format::Rgba8Unorm), 0),
                bytes: std::sync::Arc::new(vec![200, 100, 40, 255]),
            },
            Op::ClearDepthStencil {
                id: SHADOW,
                depth: Some(1.0),
                stencil: None,
            },
            Op::RenderPass {
                color: None,
                depth: Some(SHADOW),
                draws: vec![occluder],
            },
            Op::RenderPass {
                color: Some(TARGET),
                depth: None,
                draws: vec![floor],
            },
            Op::ReadTexture {
                id: TARGET,
                level: 0,
            },
        ],
    );
    for y in 0..size {
        for x in 0..size {
            let expected = if x < 4 {
                [50, 25, 10, 255]
            } else {
                [200, 100, 40, 255]
            };
            assert_eq!(texel(&results[0], size, x, y), expected, "pixel ({x}, {y})");
        }
    }
}
