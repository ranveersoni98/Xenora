// SPDX-License-Identifier: GPL-3.0-or-later

//! The native frame backend against hand-derived texels and against the
//! software reference. Interpolated channels may differ by one step of 1/255
//! from the reference; flat colours and coverage must match exactly.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use std::sync::Arc;
use std::time::Duration;

use xenora_frame::{
    AddressMode, BorderColor, BufferSlice, CompareFunction, CullMode, DepthState, Draw, Elements,
    FilterMode, Format, FrameBackend, FrameError, Op, PipelineDesc, Program, Region, SamplerDesc,
    Scissor, SoftwareBackend, StencilMode, TextureBinding, TextureDesc, VertexStream, Viewport,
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
        pipeline: PipelineDesc::color(Program::Color, Format::Rgba8Unorm),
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
        texture: None,
        sampler: None,
        occluders: None,
        instances: None,
        instance_count: 1,
        start_instance: 0,
        stencil_reference: 0,
    }
}

fn target(width: u32, height: u32) -> TextureDesc {
    TextureDesc {
        width,
        height,
        mip_levels: 1,
        format: Format::Rgba8Unorm,
        render_target: true,
        depth_stencil: false,
    }
}

fn read_target() -> Op {
    Op::ReadTexture {
        id: TARGET,
        level: 0,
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
                color: Some(TARGET),
                depth: None,
                draws,
            },
            read_target(),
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
fn indirect_ranges_replay_in_order_and_stop_at_constant_changes() {
    use xenora_metal::indirect_commands::DEFAULT_INDIRECT_DRAW_THRESHOLD as N;
    let mut gpu = metal();
    let mut corners = Vec::new();
    for color in [[1., 0., 0., 1.], [0., 1., 0., 1.]] {
        corners.extend([
            flat(-1., -1., color),
            flat(3., -1., color),
            flat(-1., 3., color),
        ]);
    }
    let mut base = draw(8, 8, &corners);
    base.elements = Elements::Range { first: 0, count: 3 };
    let mut draws = vec![base; N];
    draws[N - 1].elements = Elements::Range { first: 3, count: 3 };
    let mut changed = draws[N - 1].clone();
    changed.pixel_constants = constants(&[0., 0., 0., 1.]);
    draws.push(changed);
    assert_eq!(
        render(&mut gpu, 8, 8, draws.clone()),
        [0, 0, 0, 255].repeat(64)
    );
    assert_eq!(gpu.indirect_draw_count(), N);
    draws.pop();
    assert_eq!(render(&mut gpu, 8, 8, draws), [0, 255, 0, 255].repeat(64));
    assert_eq!(gpu.indirect_draw_count(), 2 * N);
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
    let zero = run(&mut backend, &[read_target()]);
    assert!(zero[0].iter().all(|&byte| byte == 0), "created zeroed");
    let pattern: Vec<u8> = (0..size * size * 4).map(|index| index as u8).collect();
    run(
        &mut backend,
        &[Op::UploadTexture {
            id: TARGET,
            region: Region::whole(&target(size, size), 0),
            bytes: Arc::new(pattern.clone()),
        }],
    );
    let held = run(&mut backend, &[read_target()]);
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
                    color: Some(TARGET),
                    depth: None,
                    draws: vec![versioned(version, colour)],
                },
                read_target(),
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
            color: Some(TARGET),
            depth: None,
            draws: vec![outside],
        },
    ]);
    assert!(matches!(
        refused.map(|_| ()),
        Err(FrameError::OutOfRange(_))
    ));
    let results = run(&mut backend, &[read_target()]);
    assert!(results[0].iter().all(|&byte| byte == 0), "the clear ran");
}

const SOURCE: u64 = 2;

fn source_desc() -> TextureDesc {
    TextureDesc {
        width: 16,
        height: 8,
        mip_levels: 5,
        format: Format::Rgba8Unorm,
        render_target: false,
        depth_stencil: false,
    }
}

/// Every level of a gradient-and-pattern texture.
fn source_uploads() -> Vec<Op> {
    let desc = source_desc();
    (0..desc.mip_levels)
        .map(|level| {
            let (width, height) = desc.level_extent(level);
            let bytes: Vec<u8> = (0..width * height)
                .flat_map(|index| {
                    let (x, y) = (index % width, index / width);
                    [
                        (x * 255 / width.max(2)) as u8,
                        (y * 255 / height.max(2)) as u8,
                        (level * 50) as u8,
                        if (x + y) % 2 == 0 { 255 } else { 64 },
                    ]
                })
                .collect();
            Op::UploadTexture {
                id: SOURCE,
                region: Region::whole(&desc, level),
                bytes: Arc::new(bytes),
            }
        })
        .collect()
}

/// A quad over the whole target with coordinates from `(low, low)` to
/// `(high, high)`.
fn textured(size: u32, [low, high]: [f32; 2], lod: f32, sampler: SamplerDesc) -> Draw {
    let corner = |x: f32, y: f32| {
        let u = low + (x + 1.0) * 0.5 * (high - low);
        let v = low + (1.0 - y) * 0.5 * (high - low);
        ([x, y, 0.5, 1.0], [u, v, 0.0, 0.0])
    };
    let mut call = draw(
        size,
        size,
        &[
            corner(-1.0, 1.0),
            corner(1.0, 1.0),
            corner(1.0, -1.0),
            corner(-1.0, 1.0),
            corner(1.0, -1.0),
            corner(-1.0, -1.0),
        ],
    );
    call.pipeline.program = Program::Textured;
    call.pixel_constants = constants(&[1.0, 1.0, 1.0, 1.0, lod, 0.0, 0.0, 0.0]);
    call.texture = Some(TextureBinding {
        id: SOURCE,
        first_level: 0,
        levels: source_desc().mip_levels,
    });
    call.sampler = Some(sampler);
    call
}

fn sample(backend: &mut dyn FrameBackend, size: u32, draw: Draw) -> Vec<u8> {
    backend
        .create_texture(SOURCE, source_desc())
        .expect("source");
    backend
        .create_texture(TARGET, target(size, size))
        .expect("target");
    let mut ops = source_uploads();
    ops.push(Op::RenderPass {
        color: Some(TARGET),
        depth: None,
        draws: vec![draw],
    });
    ops.push(read_target());
    let mut results = run(backend, &ops);
    backend.destroy_texture(TARGET);
    backend.destroy_texture(SOURCE);
    results.pop().expect("readback")
}

fn compare(actual: &[u8], expected: &[u8], tolerance: u8, what: &str) -> u8 {
    assert_eq!(actual.len(), expected.len(), "{what}");
    let mut worst = 0;
    for (index, (a, e)) in actual.iter().zip(expected).enumerate() {
        worst = worst.max(a.abs_diff(*e));
        assert!(
            a.abs_diff(*e) <= tolerance,
            "{what}: byte {index} is {a}, reference {e}"
        );
    }
    worst
}

#[test]
fn point_and_linear_filters_addresses_and_levels_match_the_reference() {
    let mut native = metal();
    let mut reference = SoftwareBackend::new();
    let mut cases = 0;
    let mut worst = 0;
    for filter in [FilterMode::Nearest, FilterMode::Linear] {
        for address in [
            AddressMode::ClampToEdge,
            AddressMode::Wrap,
            AddressMode::Mirror,
            AddressMode::MirrorOnce,
            AddressMode::ClampToBorder,
        ] {
            for (mip_filter, lod) in [
                (FilterMode::Nearest, 0.0),
                (FilterMode::Nearest, 2.0),
                (FilterMode::Linear, 1.25),
            ] {
                let sampler = SamplerDesc {
                    min_filter: filter,
                    mag_filter: filter,
                    mip_filter,
                    address_u: address,
                    address_v: address,
                    border_color: BorderColor::OpaqueWhite,
                    ..SamplerDesc::nearest_clamp()
                };
                // Coordinates beyond the texture on both sides. One pixel
                // is half a texel of level 0, and no sample lands within
                // 1/64 of a texel edge on any level.
                let draw = textured(64, [-0.742_187_5, 1.257_812_5], lod, sampler);
                let expected = sample(&mut reference, 64, draw.clone());
                let actual = sample(&mut native, 64, draw);
                // Point sampling picks the same texel; filtering weights may
                // differ in their last fractional bit.
                let tolerance =
                    u8::from(filter == FilterMode::Linear || mip_filter == FilterMode::Linear);
                let what = format!("{filter:?} {address:?} {mip_filter:?} lod {lod}");
                worst = worst.max(compare(&actual, &expected, tolerance, &what));
                cases += 1;
            }
        }
    }
    println!("{cases} sampler cases, largest channel difference {worst}");
}

#[test]
fn implicit_levels_follow_the_screen_space_footprint() {
    // The 16 by 8 source mapped once across 4 pixels is 4 by 2 texels per
    // pixel: level 2, whose blue channel is 100.
    let sampler = SamplerDesc::nearest_clamp();
    let draw = textured(4, [0.0, 1.0], -1.0, sampler);
    let actual = sample(&mut metal(), 4, draw.clone());
    let expected = sample(&mut SoftwareBackend::new(), 4, draw);
    compare(&actual, &expected, 0, "implicit level");
    assert!(
        actual
            .as_chunks::<4>()
            .0
            .iter()
            .all(|texel| texel[2] == 100)
    );
}

#[test]
fn partial_uploads_and_level_views_reach_metal() {
    let mut backend = metal();
    backend
        .create_texture(SOURCE, source_desc())
        .expect("source");
    backend
        .create_texture(TARGET, target(8, 8))
        .expect("target");
    let mut ops = source_uploads();
    ops.push(Op::UploadTexture {
        id: SOURCE,
        region: Region {
            level: 1,
            x: 4,
            y: 2,
            width: 4,
            height: 2,
        },
        bytes: Arc::new([1, 2, 3, 255].repeat(8)),
    });
    // A view that starts at level 1 samples it as its level 0.
    let mut draw = textured(8, [0.0, 1.0], 0.0, SamplerDesc::nearest_clamp());
    draw.texture = Some(TextureBinding {
        id: SOURCE,
        first_level: 1,
        levels: 2,
    });
    ops.push(Op::RenderPass {
        color: Some(TARGET),
        depth: None,
        draws: vec![draw],
    });
    ops.push(read_target());
    ops.push(Op::ReadTexture {
        id: SOURCE,
        level: 1,
    });
    let results = run(&mut backend, &ops);
    let level: Vec<[u8; 4]> = results[1].as_chunks::<4>().0.to_vec();
    for (index, texel) in level.iter().enumerate() {
        let (x, y) = (index % 8, index / 8);
        if x >= 4 && y >= 2 {
            assert_eq!(*texel, [1, 2, 3, 255], "patched ({x}, {y})");
        } else {
            assert_eq!(texel[2], 50, "level 1 elsewhere ({x}, {y})");
        }
    }
    // Pixel (7, 7) samples (0.9375, 0.9375) of level 1: texel (7, 3).
    assert_eq!(results[0].as_chunks::<4>().0[63], [1, 2, 3, 255]);
    assert_eq!(results[0].as_chunks::<4>().0[0][2], 50);
}

#[test]
fn repeated_subresource_bindings_reuse_one_texture_view() {
    let mut backend = metal();
    backend
        .create_texture(SOURCE, source_desc())
        .expect("source");
    backend
        .create_texture(TARGET, target(8, 8))
        .expect("target");
    let level_view = || {
        let mut draw = textured(8, [0.0, 1.0], 0.0, SamplerDesc::nearest_clamp());
        draw.texture = Some(TextureBinding {
            id: SOURCE,
            first_level: 1,
            levels: 2,
        });
        draw
    };
    let mut ops = source_uploads();
    for _ in 0..3 {
        ops.push(Op::RenderPass {
            color: Some(TARGET),
            depth: None,
            draws: vec![level_view()],
        });
    }
    ops.push(read_target());
    let _ = run(&mut backend, &ops);
    // One Metal view object served all three identical bindings.
    assert_eq!(backend.texture_view_cache_stats(), (1, 2));

    // Destroying the texture drops its cached views: a texture recreated
    // under the same id must never bind a view of the destroyed one.
    backend.destroy_texture(SOURCE);
    backend
        .create_texture(SOURCE, source_desc())
        .expect("source again");
    let mut ops = source_uploads();
    ops.push(Op::RenderPass {
        color: Some(TARGET),
        depth: None,
        draws: vec![level_view()],
    });
    ops.push(read_target());
    let _ = run(&mut backend, &ops);
    assert_eq!(backend.texture_view_cache_stats(), (2, 2));
    backend.destroy_texture(TARGET);
    backend.destroy_texture(SOURCE);
}

const DEPTH: u64 = 3;
const SHADOW: u64 = 4;
const ALBEDO: u64 = 5;

fn surface(width: u32, height: u32, format: Format) -> TextureDesc {
    TextureDesc {
        width,
        height,
        mip_levels: 1,
        format,
        render_target: !format.is_depth(),
        depth_stencil: format.is_depth(),
    }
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

/// A small triangle soup of overlapping, sloped triangles at distinct depths.
fn soup() -> Vec<Corner> {
    let mut corners = Vec::new();
    for (index, [x, y, z]) in [
        [-0.8f32, -0.7, 0.2],
        [-0.3, -0.2, 0.55],
        [0.1, -0.5, 0.35],
        [0.2, 0.1, 0.7],
        [-0.5, 0.2, 0.45],
    ]
    .into_iter()
    .enumerate()
    {
        let shade = index as f32 * 0.2 + 0.1;
        corners.push(([x, y, z, 1.0], [shade, 1.0 - shade, 0.25, 1.0]));
        corners.push(([x + 0.9, y + 0.15, z + 0.2, 1.0], [shade, 0.5, shade, 1.0]));
        corners.push((
            [x + 0.35, y + 0.85, z - 0.1, 1.0],
            [0.25, shade, 1.0 - shade, 1.0],
        ));
    }
    corners
}

/// Run the same ops on a backend that owns `textures`.
fn passes(
    backend: &mut dyn FrameBackend,
    textures: &[(u64, TextureDesc)],
    ops: &[Op],
) -> Vec<Vec<u8>> {
    for &(id, desc) in textures {
        backend.create_texture(id, desc).expect("texture");
    }
    let results = run(backend, ops);
    for &(id, _) in textures {
        backend.destroy_texture(id);
    }
    results
}

/// Depth bytes as floats.
fn depths(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| f32::from_le_bytes(*word))
        .collect()
}

#[test]
fn depth_tested_instances_match_the_reference_at_720p() {
    let (width, height) = (1280, 720);
    let textures = [
        (TARGET, surface(width, height, Format::Bgra8Unorm)),
        (DEPTH, surface(width, height, Format::D32Float)),
    ];
    let corners = soup();
    let mut call = draw(width, height, &corners);
    call.pipeline.color_format = Some(Format::Bgra8Unorm);
    call.pipeline.depth = Some(depth_state(
        Format::D32Float,
        CompareFunction::Less,
        StencilMode::Disabled,
    ));
    call.elements = Elements::Indexed {
        indices: Arc::new((0..corners.len() as u32 - 3).collect()),
        base_vertex: 3,
    };
    // Three instances from record 1 on, each stepped by its SV_InstanceID.
    let mut vertex_constants = IDENTITY.to_vec();
    vertex_constants.extend([0.11, -0.07, 0.013, 0.0]);
    call.vertex_constants = constants(&vertex_constants);
    let records: [[f32; 8]; 4] = [
        [5.0, 5.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0],
        [-0.2, 0.1, 0.0, 0.9, 1.0, 1.0, 1.0, 1.0],
        [0.15, 0.05, 0.05, 0.8, 0.5, 1.0, 1.0, 1.0],
        [0.0, -0.15, 0.1, 0.7, 1.0, 0.5, 1.0, 1.0],
    ];
    call.instances = Some(VertexStream {
        data: BufferSlice::snapshot(floats(records.as_flattened())),
        stride: 32,
    });
    call.instance_count = 3;
    call.start_instance = 1;
    let ops = [
        Op::ClearColor {
            id: TARGET,
            color: [0.0, 0.0, 0.25, 1.0],
        },
        Op::ClearDepthStencil {
            id: DEPTH,
            depth: Some(1.0),
            stencil: None,
        },
        Op::RenderPass {
            color: Some(TARGET),
            depth: Some(DEPTH),
            draws: vec![call],
        },
        read_target(),
        Op::ReadTexture {
            id: DEPTH,
            level: 0,
        },
    ];
    let expected = passes(&mut SoftwareBackend::new(), &textures, &ops);
    let mut gpu = metal();
    let actual = passes(&mut gpu, &textures, &ops);
    assert_eq!(gpu.last_render_encoder_count(), 1);
    // Interpolated channels within one step; pixels on an edge may differ in
    // coverage by the rasteriser's subpixel precision, so count them.
    let mut off = 0usize;
    for (a, e) in actual[0].iter().zip(&expected[0]) {
        off += usize::from(a.abs_diff(*e) > 1);
    }
    let (native_depth, reference_depth) = (depths(&actual[1]), depths(&expected[1]));
    let mut deep = 0usize;
    let mut covered = 0usize;
    for (a, e) in native_depth.iter().zip(&reference_depth) {
        covered += usize::from(*e < 1.0);
        deep += usize::from((a - e).abs() > 1.0e-5);
    }
    println!("{covered} covered pixels; {off} colour bytes and {deep} depths differ");
    assert!(covered > 150_000, "only {covered} pixels were covered");
    assert_eq!((off, deep), (0, 0));
}

#[test]
fn stencil_half_floats_and_culling_match_the_reference() {
    let size = 32;
    let textures = [
        (TARGET, surface(size, size, Format::Rgba16Float)),
        (DEPTH, surface(size, size, Format::D24UnormS8Uint)),
    ];
    let staged = |corners: &[Corner], stencil, reference, cull| {
        let mut call = draw(size, size, corners);
        call.pipeline.color_format = Some(Format::Rgba16Float);
        call.pipeline.depth = Some(depth_state(
            Format::D24UnormS8Uint,
            CompareFunction::LessEqual,
            stencil,
        ));
        call.pipeline.cull = cull;
        call.stencil_reference = reference;
        call
    };
    // Clockwise on screen, over the left half.
    let left = [
        flat(-1.0, 1.0, [1.0; 4]),
        flat(0.0, 1.0, [1.0; 4]),
        flat(0.0, -1.0, [1.0; 4]),
        flat(-1.0, 1.0, [1.0; 4]),
        flat(0.0, -1.0, [1.0; 4]),
        flat(-1.0, -1.0, [1.0; 4]),
    ];
    let values = [0.5, -2.0, 4.0, 1.0];
    let cover = [
        flat(-1.0, 1.0, values),
        flat(3.0, 1.0, values),
        flat(-1.0, -3.0, values),
    ];
    let ops = [
        Op::ClearDepthStencil {
            id: DEPTH,
            depth: Some(0.75),
            stencil: Some(1),
        },
        Op::RenderPass {
            color: Some(TARGET),
            depth: Some(DEPTH),
            draws: vec![
                // Culled: the front face is clockwise.
                staged(&cover, StencilMode::Replace, 99, CullMode::Front),
                staged(&left, StencilMode::Replace, 7, CullMode::Back),
                staged(&cover, StencilMode::TestEqual, 7, CullMode::None),
            ],
        },
        read_target(),
        Op::ReadTexture {
            id: DEPTH,
            level: 0,
        },
    ];
    let expected = passes(&mut SoftwareBackend::new(), &textures, &ops);
    let actual = passes(&mut metal(), &textures, &ops);
    assert_eq!(actual[0], expected[0], "binary16 colour");
    assert_eq!(actual[1], expected[1], "24-bit depth and stencil");
    // Binary16 of 0.5, -2, 4 and 1 on the left, nothing on the right.
    assert_eq!(
        actual[0][..8],
        [0x00, 0x38, 0x00, 0xc0, 0x00, 0x44, 0x00, 0x3c]
    );
    assert_eq!(
        actual[0][(size as usize - 1) * 8..size as usize * 8],
        [0; 8]
    );
    // Depth 0.5 with stencil 7 on the left, 0.75 with stencil 1 on the right.
    assert_eq!(actual[1][..4], 0x0780_0000u32.to_le_bytes());
    assert_eq!(
        actual[1][(size as usize - 1) * 4..size as usize * 4],
        0x01bf_ffffu32.to_le_bytes()
    );
}

#[test]
fn a_shadow_map_rendered_on_the_gpu_darkens_the_floor() {
    let size = 256;
    let textures = [
        (SHADOW, surface(128, 128, Format::D32Float)),
        (TARGET, surface(size, size, Format::Rgba8Unorm)),
        (
            ALBEDO,
            TextureDesc {
                render_target: false,
                ..surface(1, 1, Format::Rgba8Unorm)
            },
        ),
    ];
    let mut occluder = draw(
        128,
        128,
        &[
            ([-1.0, 1.0, 0.25, 1.0], [1.0; 4]),
            ([0.0, 1.0, 0.25, 1.0], [1.0; 4]),
            ([0.0, -1.0, 0.25, 1.0], [1.0; 4]),
            ([-1.0, 1.0, 0.25, 1.0], [1.0; 4]),
            ([0.0, -1.0, 0.25, 1.0], [1.0; 4]),
            ([-1.0, -1.0, 0.25, 1.0], [1.0; 4]),
        ],
    );
    occluder.pipeline.color_format = None;
    occluder.pipeline.depth = Some(depth_state(
        Format::D32Float,
        CompareFunction::Less,
        StencilMode::Disabled,
    ));
    let mut floor = draw(
        size,
        size,
        &[
            flat(-1.0, 1.0, [0.0; 4]),
            flat(3.0, 1.0, [0.0; 4]),
            flat(-1.0, -3.0, [0.0; 4]),
        ],
    );
    floor.pipeline.program = Program::Shadowed;
    let mut vertex_constants = IDENTITY.to_vec();
    vertex_constants.extend([0.0; 4]);
    vertex_constants.extend(IDENTITY);
    floor.vertex_constants = constants(&vertex_constants);
    floor.pixel_constants = constants(&[1.0, 1.0, 1.0, 1.0, 0.0, 0.01, 0.25, 0.0]);
    floor.texture = Some(TextureBinding {
        id: ALBEDO,
        first_level: 0,
        levels: 1,
    });
    floor.sampler = Some(SamplerDesc::nearest_clamp());
    floor.occluders = Some(TextureBinding {
        id: SHADOW,
        first_level: 0,
        levels: 1,
    });
    let ops = [
        Op::UploadTexture {
            id: ALBEDO,
            region: Region::whole(&surface(1, 1, Format::Rgba8Unorm), 0),
            bytes: Arc::new(vec![200, 100, 40, 255]),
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
        read_target(),
        Op::ReadTexture {
            id: SHADOW,
            level: 0,
        },
    ];
    let results = passes(&mut metal(), &textures, &ops);
    for (index, texel) in results[0].as_chunks::<4>().0.iter().enumerate() {
        let x = index as u32 % size;
        let expected = if x < size / 2 {
            [50, 25, 10, 255]
        } else {
            [200, 100, 40, 255]
        };
        assert_eq!(*texel, expected, "pixel {index}");
    }
    for (index, depth) in depths(&results[1]).iter().enumerate() {
        let expected = if index % 128 < 64 { 0.25 } else { 1.0 };
        assert_eq!(*depth, expected, "occluder depth {index}");
    }
}

#[test]
fn submissions_stay_ordered_on_the_timeline_and_poll_without_blocking() {
    let mut backend = metal();
    let (width, height) = (1920, 1080);
    backend
        .create_texture(TARGET, target(width, height))
        .expect("target");
    let clear = |shade: f32| Op::ClearColor {
        id: TARGET,
        color: [shade, 0.0, 0.0, 1.0],
    };
    let mut first = backend
        .submit(&[clear(0.25), read_target()])
        .expect("first");
    let mut second = backend
        .submit(&[clear(0.75), read_target()])
        .expect("second");
    // Waiting on the later submission first still sees both in order.
    let later = second
        .wait(Duration::from_secs(20))
        .expect("execution")
        .expect("complete");
    let earlier = loop {
        if let Some(results) = first.wait(Duration::ZERO).expect("execution") {
            break results;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    for (results, red) in [(&earlier, 64u8), (&later, 191)] {
        let bytes: &[u8] = (*results[0]).as_ref();
        assert!(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .all(|t| *t == [red, 0, 0, 255])
        );
    }
    assert!(first.wait(Duration::ZERO).is_err(), "results once");
}

#[test]
fn adjacent_passes_merge_but_readback_splits_the_encoder() {
    let mut gpu = metal();
    let mut reference = SoftwareBackend::default();
    let red = [1.0, 0.0, 0.0, 1.0];
    let green = [0.0, 1.0, 0.0, 1.0];
    let triangle = |color| {
        draw(
            16,
            16,
            &[
                flat(-1.0, 1.0, color),
                flat(1.0, 1.0, color),
                flat(1.0, -1.0, color),
            ],
        )
    };
    let pass = |color| Op::RenderPass {
        color: Some(TARGET),
        depth: None,
        draws: vec![triangle(color)],
    };
    let ops = [
        Op::ClearColor {
            id: TARGET,
            color: [0.0, 0.0, 1.0, 1.0],
        },
        pass(red),
        pass(green),
        read_target(),
        pass(red),
        read_target(),
    ];
    gpu.set_pipeline_prewarming(true);
    gpu.prepare_pipeline(triangle(red).pipeline).unwrap();
    assert_eq!(gpu.pipeline_cache().misses, 1);
    reference.create_texture(TARGET, target(16, 16)).unwrap();
    gpu.create_texture(TARGET, target(16, 16)).unwrap();
    let expected = run(&mut reference, &ops);
    assert_ne!(expected[0], expected[1]);
    assert_eq!(run(&mut gpu, &ops), expected);
    assert_eq!(gpu.last_render_encoder_count(), 2);
    assert_eq!(gpu.pipeline_cache().misses, 1);
    assert_eq!(gpu.pipeline_cache().hits, 3);
}

#[test]
fn prewarming_reuses_native_state_across_dynamic_raster_settings() {
    let mut gpu = metal();
    gpu.set_pipeline_prewarming(true);
    let mut desc = PipelineDesc::color(Program::Color, Format::Rgba8Unorm);
    gpu.prepare_pipeline(desc).unwrap();
    desc.cull = CullMode::Front;
    desc.front_counter_clockwise = true;
    gpu.prepare_pipeline(desc).unwrap();
    assert_eq!(gpu.pipeline_cache().misses, 1);
    desc.color_format = Some(Format::Bgra8Unorm);
    gpu.prepare_pipeline(desc).unwrap();
    assert_eq!(gpu.pipeline_cache().misses, 2);
}
