// SPDX-License-Identifier: GPL-3.0-or-later

//! The native frame backend against hand-derived texels and against the
//! software reference. Interpolated channels may differ by one step of 1/255
//! from the reference; flat colours and coverage must match exactly.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use std::sync::Arc;
use std::time::Duration;

use xenora_frame::{
    BufferSlice, Draw, Elements, Format, FrameBackend, FrameError, Op, PipelineDesc, Program,
    Scissor, SoftwareBackend, TextureDesc, VertexStream, Viewport,
};
use xenora_metal::{MetalFrameBackend, NativeCompute};

const TARGET: u64 = 1;
const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

fn metal() -> MetalFrameBackend {
    let gpu = NativeCompute::new().expect("native Metal device");
    MetalFrameBackend::new(&gpu).expect("frame backend")
}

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

type Corner = ([f32; 4], [f32; 4]);

fn stream(vertices: &[Corner], stride: u32) -> VertexStream {
    let mut bytes = Vec::new();
    for (position, attribute) in vertices {
        let start = bytes.len();
        bytes.extend(floats(position));
        bytes.extend(floats(attribute));
        bytes.resize(start + stride as usize, 0xee);
    }
    VertexStream {
        data: BufferSlice::snapshot(bytes),
        stride,
    }
}

fn draw(width: u32, height: u32, vertices: &[Corner]) -> Draw {
    Draw {
        pipeline: PipelineDesc {
            program: Program::Color,
            color_format: Format::Rgba8Unorm,
        },
        viewport: Viewport {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        },
        scissor: None,
        vertices: stream(vertices, 32),
        elements: Elements::Range {
            first: 0,
            count: vertices.len() as u32,
        },
        vertex_constants: constants(&IDENTITY),
        pixel_constants: constants(&[1.0; 4]),
    }
}

fn target(width: u32, height: u32) -> TextureDesc {
    TextureDesc {
        width,
        height,
        format: Format::Rgba8Unorm,
        render_target: true,
    }
}

fn run(backend: &mut dyn FrameBackend, ops: &[Op]) -> Vec<Vec<u8>> {
    let mut submission = backend.submit(ops).expect("submit");
    submission
        .wait(Duration::from_secs(20))
        .expect("execution")
        .expect("completion")
        .iter()
        .map(|readback| (**readback).as_ref().to_vec())
        .collect()
}

fn render(backend: &mut dyn FrameBackend, width: u32, height: u32, draws: Vec<Draw>) -> Vec<u8> {
    backend
        .create_texture(TARGET, target(width, height))
        .expect("target");
    let mut results = run(
        backend,
        &[
            Op::ClearColor {
                id: TARGET,
                color: [0.0, 0.0, 0.0, 1.0],
            },
            Op::RenderPass {
                color: TARGET,
                draws,
            },
            Op::ReadTexture { id: TARGET },
        ],
    );
    backend.destroy_texture(TARGET);
    results.pop().expect("readback")
}

fn texel(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let at = ((y * width + x) * 4) as usize;
    pixels[at..at + 4].try_into().expect("texel")
}

fn flat(x: f32, y: f32, colour: [f32; 4]) -> Corner {
    ([x, y, 0.5, 1.0], colour)
}

#[test]
fn a_shared_diagonal_follows_the_top_left_rule_on_the_gpu() {
    let red = [1.0, 0.0, 0.0, 1.0];
    let green = [0.0, 1.0, 0.0, 1.0];
    let size = 64;
    let draws = vec![
        draw(
            size,
            size,
            &[
                flat(-1.0, 1.0, red),
                flat(1.0, 1.0, red),
                flat(1.0, -1.0, red),
            ],
        ),
        draw(
            size,
            size,
            &[
                flat(-1.0, 1.0, green),
                flat(1.0, -1.0, green),
                flat(-1.0, -1.0, green),
            ],
        ),
    ];
    let pixels = render(&mut metal(), size, size, draws);
    for y in 0..size {
        for x in 0..size {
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
fn perspective_clipping_viewports_and_indices_match_the_reference() {
    let (width, height) = (640, 360);
    // A perspective triangle that also crosses the near plane.
    let slanted = [
        ([-1.5, 1.2, -0.2, 1.0], [1.0, 0.0, 0.0, 1.0]),
        ([6.0, 2.0, 1.4, 2.5], [0.0, 1.0, 0.0, 1.0]),
        ([-0.5, -3.0, 0.9, 1.5], [0.0, 0.0, 1.0, 1.0]),
    ];
    // An indexed quad behind a base vertex, in an offset viewport with a
    // scissor rectangle, and a vertex stride larger than a record.
    let corners = [
        flat(0.0, 0.0, [0.0; 4]),
        flat(-1.0, 1.0, [1.0, 1.0, 0.0, 1.0]),
        flat(1.0, 1.0, [0.0, 1.0, 1.0, 1.0]),
        flat(1.0, -1.0, [1.0, 0.0, 1.0, 1.0]),
        flat(-1.0, -1.0, [1.0, 1.0, 1.0, 1.0]),
    ];
    let mut quad = draw(width, height, &corners);
    quad.vertices = stream(&corners, 48);
    quad.elements = Elements::Indexed {
        indices: Arc::new(vec![0, 1, 2, 0, 2, 3, 1]),
        base_vertex: 1,
    };
    quad.viewport = Viewport {
        x: 300.0,
        y: 40.0,
        width: 320.0,
        height: 256.0,
        min_depth: 0.0,
        max_depth: 1.0,
    };
    quad.scissor = Some(Scissor {
        left: 320,
        top: 0,
        right: 600,
        bottom: 280,
    });
    quad.pixel_constants = constants(&[0.5, 1.0, 1.0, 1.0]);
    let draws = vec![draw(width, height, &slanted), quad];

    let expected = render(&mut SoftwareBackend::new(), width, height, draws.clone());
    let actual = render(&mut metal(), width, height, draws);
    let mut worst = 0;
    let mut covered = 0;
    for (index, (a, e)) in actual.iter().zip(&expected).enumerate() {
        let difference = a.abs_diff(*e);
        worst = worst.max(difference);
        assert!(
            difference <= 1,
            "byte {index} at ({}, {}): {a} against {e}",
            index / 4 % width as usize,
            index / 4 / width as usize
        );
        covered += usize::from(index % 4 == 0 && (*e != 0 || expected[index + 1] != 0));
    }
    assert!(covered > 40_000, "only {covered} pixels were drawn");
    println!("largest channel difference: {worst}");
    // Hand-derived texels of the quad: its centre pixel averages the colours
    // of the diagonal corners (top left and bottom right), halved in red.
    let centre = texel(&actual, width, 460, 168);
    for (channel, wanted) in [128_i32, 128, 128, 255].into_iter().enumerate() {
        assert!(
            (i32::from(centre[channel]) - wanted).abs() <= 2,
            "centre {centre:?}"
        );
    }
}

#[test]
fn textures_keep_their_texels_between_submissions_and_buffers_follow_versions() {
    let mut backend = metal();
    let size = 32;
    backend
        .create_texture(TARGET, target(size, size))
        .expect("target");
    let zero = run(&mut backend, &[Op::ReadTexture { id: TARGET }]);
    assert!(zero[0].iter().all(|&byte| byte == 0), "created zeroed");
    let pattern: Vec<u8> = (0..size * size * 4).map(|index| index as u8).collect();
    run(
        &mut backend,
        &[Op::UploadTexture {
            id: TARGET,
            bytes: Arc::new(pattern.clone()),
        }],
    );
    let held = run(&mut backend, &[Op::ReadTexture { id: TARGET }]);
    assert_eq!(held[0], pattern);

    let cover = |colour| {
        [
            flat(-1.0, 1.0, colour),
            flat(3.0, 1.0, colour),
            flat(-1.0, -3.0, colour),
        ]
    };
    let versioned = |version, colour| {
        let mut call = draw(size, size, &cover(colour));
        call.vertices.data.cache_key = Some((77, version));
        call
    };
    for (version, colour, expected) in [
        (1, [1.0, 0.0, 0.0, 1.0], [255, 0, 0, 255]),
        (1, [1.0, 0.0, 0.0, 1.0], [255, 0, 0, 255]),
        (2, [0.0, 0.0, 1.0, 1.0], [0, 0, 255, 255]),
    ] {
        let results = run(
            &mut backend,
            &[
                Op::RenderPass {
                    color: TARGET,
                    draws: vec![versioned(version, colour)],
                },
                Op::ReadTexture { id: TARGET },
            ],
        );
        let (texels, _) = results[0].as_chunks::<4>();
        assert!(texels.iter().all(|texel| *texel == expected));
    }
    let cache = backend.pipeline_cache();
    assert_eq!((cache.misses, cache.hits), (1, 2));
}

#[test]
fn an_invalid_op_stops_the_whole_submission_before_the_gpu() {
    let mut backend = metal();
    backend
        .create_texture(TARGET, target(8, 8))
        .expect("target");
    let mut outside = draw(8, 8, &[flat(-1.0, 1.0, [1.0; 4]); 3]);
    outside.elements = Elements::Range { first: 1, count: 3 };
    let refused = backend.submit(&[
        Op::ClearColor {
            id: TARGET,
            color: [1.0; 4],
        },
        Op::RenderPass {
            color: TARGET,
            draws: vec![outside],
        },
    ]);
    assert!(matches!(
        refused.map(|_| ()),
        Err(FrameError::OutOfRange(_))
    ));
    let results = run(&mut backend, &[Op::ReadTexture { id: TARGET }]);
    assert!(results[0].iter().all(|&byte| byte == 0), "the clear ran");
}
