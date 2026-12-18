// SPDX-License-Identifier: GPL-3.0-or-later

//! Software reference renderer microbenchmark.
//!
//! Renders a fixed scene (instanced shaded geometry with depth, then a
//! textured composite that exercises implicit mip selection) and reports the
//! median wall time of each pass. Every pass prints a checksum of its
//! readback so a run can be compared for bit-identical output.
//!
//! Run with `cargo bench -p xenora-frame --bench reference`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use xenora_frame::{
    BufferSlice, CompareFunction, CullMode, DepthState, Draw, Elements, Format, FrameBackend, Op,
    PipelineDesc, Program, Readback, SamplerDesc, SoftwareBackend, StencilMode, Submission,
    TextureBinding, TextureDesc, VertexStream, Viewport,
};

const SCENE: u64 = 1;
const DEPTH: u64 = 2;
const SOURCE: u64 = 3;
const SCREEN: u64 = 4;

const WARMUPS: usize = 3;
const SAMPLES: usize = 15;

fn floats(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn block(values: &[f32]) -> BufferSlice {
    let mut bytes = floats(values);
    bytes.resize(256, 0);
    BufferSlice::snapshot(bytes)
}

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

fn stream(vertices: &[[f32; 8]]) -> VertexStream {
    VertexStream {
        data: BufferSlice::snapshot(floats(vertices.as_flattened())),
        stride: 32,
    }
}

fn quad(corners: [[f32; 3]; 4], colour: [f32; 4]) -> Vec<[f32; 8]> {
    [0, 1, 2, 0, 2, 3]
        .map(|index| {
            let [x, y, z] = corners[index];
            [x, y, z, 1.0, colour[0], colour[1], colour[2], colour[3]]
        })
        .to_vec()
}

/// The six faces of a unit cube, clockwise from outside.
fn cube() -> Vec<[f32; 8]> {
    let p = |x: f32, y: f32, z: f32| [x, y, z];
    let faces = [
        [
            p(1., 1., -1.),
            p(1., 1., 1.),
            p(1., -1., 1.),
            p(1., -1., -1.),
        ],
        [
            p(-1., 1., 1.),
            p(-1., 1., -1.),
            p(-1., -1., -1.),
            p(-1., -1., 1.),
        ],
        [
            p(-1., 1., 1.),
            p(1., 1., 1.),
            p(1., 1., -1.),
            p(-1., 1., -1.),
        ],
        [
            p(-1., -1., -1.),
            p(1., -1., -1.),
            p(1., -1., 1.),
            p(-1., -1., 1.),
        ],
        [
            p(1., 1., 1.),
            p(-1., 1., 1.),
            p(-1., -1., 1.),
            p(1., -1., 1.),
        ],
        [
            p(-1., 1., -1.),
            p(1., 1., -1.),
            p(1., -1., -1.),
            p(-1., -1., -1.),
        ],
    ];
    faces
        .into_iter()
        .enumerate()
        .flat_map(|(index, corners)| {
            let shade = 0.35 + index as f32 * 0.1;
            quad(corners, [shade, 1.0 - shade, 0.5, 1.0])
        })
        .collect()
}

fn instances() -> VertexStream {
    let records: Vec<[f32; 8]> = (0..32)
        .map(|index| {
            let (column, row) = ((index % 8) as f32, (index / 8) as f32);
            [
                column - 3.5,
                0.3 + (index % 5) as f32 * 0.12,
                row - 1.5,
                0.22,
                1.0,
                1.0,
                1.0,
                1.0,
            ]
        })
        .collect();
    stream(&records)
}

fn draw(
    program: Program,
    color: Option<Format>,
    depth: bool,
    size: (f32, f32),
    vertices: &[[f32; 8]],
) -> Draw {
    Draw {
        pipeline: PipelineDesc {
            program,
            color_format: color,
            depth: depth.then_some(DepthState {
                format: Format::D32Float,
                test: true,
                write: true,
                compare: CompareFunction::Less,
                stencil: StencilMode::Disabled,
            }),
            cull: CullMode::None,
            front_counter_clockwise: false,
        },
        viewport: Viewport {
            x: 0.0,
            y: 0.0,
            width: size.0,
            height: size.1,
            min_depth: 0.0,
            max_depth: 1.0,
        },
        scissor: None,
        vertices: stream(vertices),
        elements: Elements::Range {
            first: 0,
            count: vertices.len() as u32,
        },
        vertex_constants: block(&IDENTITY),
        pixel_constants: block(&[1.0, 1.0, 1.0, 1.0, 0.0, 0.01, 0.5, 0.0]),
        texture: None,
        sampler: None,
        occluders: None,
        instances: None,
        instance_count: 1,
        start_instance: 0,
        stencil_reference: 0,
    }
}

fn cubes(mut call: Draw) -> Draw {
    call.pipeline.cull = CullMode::Back;
    call.instances = Some(instances());
    call.instance_count = 32;
    call
}

fn view(id: u64, levels: u32) -> Option<TextureBinding> {
    Some(TextureBinding {
        id,
        first_level: 0,
        levels,
    })
}

fn textures() -> [(u64, TextureDesc); 3] {
    [
        (
            SCENE,
            TextureDesc {
                width: 320,
                height: 180,
                mip_levels: 1,
                format: Format::Rgba8Unorm,
                render_target: true,
                depth_stencil: false,
            },
        ),
        (
            DEPTH,
            TextureDesc {
                width: 320,
                height: 180,
                mip_levels: 1,
                format: Format::D32Float,
                render_target: false,
                depth_stencil: true,
            },
        ),
        (
            SOURCE,
            TextureDesc {
                width: 64,
                height: 64,
                mip_levels: 7,
                format: Format::Rgba8Unorm,
                render_target: false,
                depth_stencil: false,
            },
        ),
    ]
}

fn source_levels() -> Vec<Op> {
    let desc = textures()[2].1;
    (0..desc.mip_levels)
        .map(|level| {
            let (width, height) = desc.level_extent(level);
            let bytes: Vec<u8> = (0..width * height)
                .flat_map(|index| {
                    let value = ((index % width) * 255 / width.max(1)) as u8;
                    [value, value.wrapping_mul(3), value.wrapping_mul(7), 255]
                })
                .collect();
            Op::UploadTexture {
                id: SOURCE,
                region: xenora_frame::Region::whole(&desc, level),
                bytes: Arc::new(bytes),
            }
        })
        .collect()
}

fn scene() -> Vec<Op> {
    let mesh = cube();
    let mut rotated = cube();
    for vertex in &mut rotated {
        let (x, y) = (vertex[0], vertex[1]);
        vertex[0] = x * 0.7 - y * 0.7;
        vertex[1] = x * 0.7 + y * 0.7;
    }
    let solid = cubes(draw(
        Program::Color,
        Some(Format::Rgba8Unorm),
        true,
        (320.0, 180.0),
        &mesh,
    ));
    let tilted = cubes(draw(
        Program::Color,
        Some(Format::Rgba8Unorm),
        true,
        (320.0, 180.0),
        &rotated,
    ));
    let mut screen_vertices = quad(
        [
            [-1., 1., 0.5],
            [1., 1., 0.5],
            [1., -1., 0.5],
            [-1., -1., 0.5],
        ],
        [0.0; 4],
    );
    for vertex in &mut screen_vertices {
        vertex[4] = (vertex[0] + 1.0) * 0.5;
        vertex[5] = (1.0 - vertex[1]) * 0.5;
    }
    let mut textured = draw(
        Program::Textured,
        Some(Format::Rgba8Unorm),
        false,
        (320.0, 180.0),
        &screen_vertices,
    );
    textured.texture = view(SOURCE, 7);
    textured.sampler = Some(SamplerDesc {
        mip_filter: xenora_frame::FilterMode::Linear,
        ..SamplerDesc::nearest_clamp()
    });
    let mut ops = source_levels();
    ops.extend([
        Op::ClearColor {
            id: SCENE,
            color: [0.1, 0.2, 0.3, 1.0],
        },
        Op::ClearDepthStencil {
            id: DEPTH,
            depth: Some(1.0),
            stencil: None,
        },
        Op::RenderPass {
            color: Some(SCENE),
            depth: Some(DEPTH),
            draws: vec![solid, tilted],
        },
        Op::ReadTexture {
            id: SCENE,
            level: 0,
        },
        Op::RenderPass {
            color: Some(SCREEN),
            depth: None,
            draws: vec![textured],
        },
        Op::ReadTexture {
            id: SCREEN,
            level: 0,
        },
    ]);
    ops
}

fn create_textures(backend: &mut SoftwareBackend) {
    for (id, desc) in textures().into_iter().chain([(
        SCREEN,
        TextureDesc {
            width: 320,
            height: 180,
            mip_levels: 1,
            format: Format::Rgba8Unorm,
            render_target: true,
            depth_stencil: false,
        },
    )]) {
        backend.create_texture(id, desc).expect("texture");
    }
}

fn finish(mut submission: Box<dyn Submission>) -> Vec<Readback> {
    submission
        .wait(Duration::from_secs(60))
        .expect("execution")
        .expect("completion")
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn main() {
    let mut backend = SoftwareBackend::new();
    create_textures(&mut backend);
    let mut ops = scene();
    match std::env::args().nth(1).as_deref() {
        // Keep only the instanced geometry pass and its readback.
        Some("raster") => ops.retain(|op| {
            matches!(
                op,
                Op::ClearColor { .. }
                    | Op::ClearDepthStencil { .. }
                    | Op::RenderPass { depth: Some(_), .. }
                    | Op::ReadTexture { id: SCENE, .. }
            )
        }),
        // Keep only the textured composite pass and its readback.
        Some("texture") => ops.retain(|op| {
            matches!(
                op,
                Op::UploadTexture { .. }
                    | Op::RenderPass { depth: None, .. }
                    | Op::ReadTexture { id: SCREEN, .. }
            )
        }),
        _ => {}
    }
    let checksum = |results: &[Readback]| -> (u64, u64) {
        results.iter().fold((0, 0), |(left, right), readback| {
            let hash = fnv((**readback).as_ref());
            (left ^ hash.rotate_left(7), right.wrapping_add(hash))
        })
    };
    for _ in 0..WARMUPS {
        finish(backend.submit(&ops).expect("warm-up"));
    }
    let expected = checksum(&finish(backend.submit(&ops).expect("expected")));
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let started = Instant::now();
        let results = finish(backend.submit(&ops).expect("sample"));
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(checksum(&results), expected, "output changed between runs");
    }
    samples.sort_by(f64::total_cmp);
    let cache = backend.pipeline_cache();
    println!(
        "reference scene: min {:.3} ms, median {:.3} ms, max {:.3} ms; \
         hashes {:#018x}/{:#018x}; pipeline cache {} hits, {} misses",
        samples[0],
        samples[samples.len() / 2],
        samples[samples.len() - 1],
        expected.0,
        expected.1,
        cache.hits,
        cache.misses,
    );
}
