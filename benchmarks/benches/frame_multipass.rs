// SPDX-License-Identifier: GPL-3.0-or-later

//! Multi-pass frame pipeline timing on native Metal.
//!
//! A frame draws 64 instanced cubes into a 512 by 512 shadow map, draws a
//! shadowed ground and the cubes into a 640 by 360 target with depth, and
//! composites that into a 1280 by 720 target which is read back. Before any
//! timing the Metal frame must match the software reference: no more than
//! [`MAX_DIVERGENT`] pixels may differ by more than two steps of 1/255.
//!
//! Two submission styles are timed: waiting for every frame, and keeping up
//! to four frames in flight on the backend's timeline.

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn main() {
    native::run();
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
fn main() {
    println!("frame_multipass requires Apple Silicon macOS; skipped");
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod native {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use xenora_frame::{
        BufferSlice, CompareFunction, CullMode, DepthState, Draw, Elements, Format, FrameBackend,
        Op, PipelineDesc, Program, SamplerDesc, SoftwareBackend, StencilMode, Submission,
        TextureBinding, TextureDesc, VertexStream, Viewport,
    };
    use xenora_metal::{MetalFrameBackend, NativeCompute};

    /// Pixels that may differ from the reference before timing.
    const MAX_DIVERGENT: usize = 200;
    const WARMUPS: usize = 5;
    const SAMPLES: usize = 40;
    const FRAMES_IN_FLIGHT: usize = 4;
    const WAIT: Duration = Duration::from_secs(30);

    const SHADOW: u64 = 1;
    const SCENE: u64 = 2;
    const DEPTH: u64 = 3;
    const SCREEN: u64 = 4;
    const CHECKER: u64 = 5;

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

    fn textures() -> [(u64, TextureDesc); 5] {
        let surface = |width, height, format: Format| TextureDesc {
            width,
            height,
            mip_levels: 1,
            format,
            render_target: !format.is_depth(),
            depth_stencil: format.is_depth(),
        };
        [
            (SHADOW, surface(512, 512, Format::D32Float)),
            (SCENE, surface(640, 360, Format::Rgba8Unorm)),
            (DEPTH, surface(640, 360, Format::D32Float)),
            (SCREEN, surface(1280, 720, Format::Rgba8Unorm)),
            (
                CHECKER,
                TextureDesc {
                    render_target: false,
                    ..surface(8, 8, Format::Rgba8Unorm)
                },
            ),
        ]
    }

    /// A camera 4 up and 7 back looking down at the origin.
    const CAMERA: [f32; 16] = [
        1.206_285_1,
        0.0,
        0.0,
        0.0,
        0.0,
        1.890_339_9,
        1.012_682_1,
        -0.472_585,
        0.0,
        -0.480_225_2,
        0.896_420_3,
        7.687_368,
        0.0,
        -0.472_221_4,
        0.881_48,
        8.059_245,
    ];
    /// An orthographic light looking down.
    const LIGHT: [f32; 16] = [
        0.2, 0.0, 0.0, 0.0, 0.0, 0.0, 0.2, 0.0, 0.0, -0.125, 0.0, 0.5, 0.0, 0.0, 0.0, 1.0,
    ];
    const IDENTITY: [f32; 16] = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];

    fn matrix(rows: [f32; 16]) -> BufferSlice {
        let mut values = rows.to_vec();
        values.extend([0.0; 4]);
        values.extend(LIGHT);
        block(&values)
    }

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
        let records: Vec<[f32; 8]> = (0..64)
            .map(|index| {
                let (column, row) = ((index % 8) as f32, (index / 8) as f32);
                [
                    column - 3.5,
                    0.3 + (index % 5) as f32 * 0.12,
                    row - 3.5,
                    0.22,
                    1.0,
                    1.0,
                    1.0,
                    1.0,
                ]
            })
            .chain([[0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0]])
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
            vertex_constants: matrix(CAMERA),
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
        call.instance_count = 64;
        call
    }

    fn view(id: u64) -> Option<TextureBinding> {
        Some(TextureBinding {
            id,
            first_level: 0,
            levels: 1,
        })
    }

    fn frame() -> Vec<Op> {
        let mesh = cube();
        let mut shadow = cubes(draw(Program::Color, None, true, (512.0, 512.0), &mesh));
        shadow.vertex_constants = matrix(LIGHT);
        let ground_corners = [[-5., 0., 5.], [5., 0., 5.], [5., 0., -5.], [-5., 0., -5.]];
        let mut ground_vertices = quad(ground_corners, [0.0; 4]);
        for vertex in &mut ground_vertices {
            vertex[4] = (vertex[0] + 5.0) / 10.0;
            vertex[5] = (vertex[2] + 5.0) / 10.0;
        }
        let colour = Some(Format::Rgba8Unorm);
        let mut ground = draw(
            Program::Shadowed,
            colour,
            true,
            (640.0, 360.0),
            &ground_vertices,
        );
        ground.texture = view(CHECKER);
        ground.sampler = Some(SamplerDesc::nearest_clamp());
        ground.occluders = view(SHADOW);
        let solid = cubes(draw(Program::Color, colour, true, (640.0, 360.0), &mesh));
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
        let mut composite = draw(
            Program::Textured,
            colour,
            false,
            (1280.0, 720.0),
            &screen_vertices,
        );
        composite.vertex_constants = matrix(IDENTITY);
        composite.texture = view(SCENE);
        composite.sampler = Some(SamplerDesc::nearest_clamp());
        let checker: Vec<u8> = (0..64)
            .flat_map(|index| {
                if (index % 8 + index / 8) % 2 == 0 {
                    [230, 230, 230, 255]
                } else {
                    [60, 60, 60, 255]
                }
            })
            .collect();
        let checker_desc = textures()[4].1;
        vec![
            Op::UploadTexture {
                id: CHECKER,
                region: xenora_frame::Region::whole(&checker_desc, 0),
                bytes: Arc::new(checker),
            },
            Op::ClearDepthStencil {
                id: SHADOW,
                depth: Some(1.0),
                stencil: None,
            },
            Op::RenderPass {
                color: None,
                depth: Some(SHADOW),
                draws: vec![shadow],
            },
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
                draws: vec![ground, solid],
            },
            Op::RenderPass {
                color: Some(SCREEN),
                depth: None,
                draws: vec![composite],
            },
            Op::ReadTexture {
                id: SCREEN,
                level: 0,
            },
        ]
    }

    fn create(backend: &mut dyn FrameBackend) {
        for (id, desc) in textures() {
            backend.create_texture(id, desc).expect("texture");
        }
    }

    fn finish(mut submission: Box<dyn Submission>) -> Vec<u8> {
        let results = submission
            .wait(WAIT)
            .expect("execution")
            .expect("completion");
        (*results[0]).as_ref().to_vec()
    }

    fn gate(backend: &mut MetalFrameBackend, ops: &[Op]) -> usize {
        let mut reference = SoftwareBackend::new();
        create(&mut reference);
        let expected = finish(reference.submit(ops).expect("reference"));
        let actual = finish(backend.submit(ops).expect("Metal"));
        let divergent = actual
            .as_chunks::<4>()
            .0
            .iter()
            .zip(expected.as_chunks::<4>().0)
            .filter(|(a, e)| (0..4).any(|i| a[i].abs_diff(e[i]) > 2))
            .count();
        assert!(
            divergent <= MAX_DIVERGENT,
            "{divergent} pixels differ from the reference; nothing is timed"
        );
        divergent
    }

    fn report(label: &str, mut samples: Vec<f64>, frames_per_sample: usize) {
        samples.sort_by(f64::total_cmp);
        let at = |quantile: f64| samples[((samples.len() - 1) as f64 * quantile) as usize];
        println!(
            "{label}: min {:.3} ms, median {:.3} ms, p95 {:.3} ms per frame over {} samples of {frames_per_sample} frames",
            samples[0],
            at(0.5),
            at(0.95),
            samples.len()
        );
    }

    pub fn run() {
        let gpu = NativeCompute::new().expect("native Metal device");
        let environment = |name| std::env::var(name).unwrap_or_else(|_| "unset".into());
        println!(
            "device {}; MTL_DEBUG_LAYER={}; MTL_SHADER_VALIDATION={}; warm-ups {WARMUPS}",
            gpu.device_name(),
            environment("MTL_DEBUG_LAYER"),
            environment("MTL_SHADER_VALIDATION")
        );
        let mut backend = MetalFrameBackend::new(&gpu).expect("frame backend");
        create(&mut backend);
        let ops = frame();
        let divergent = gate(&mut backend, &ops);
        println!("correctness gate passed: {divergent} pixels differ by more than two steps");
        for _ in 0..WARMUPS {
            finish(backend.submit(&ops).expect("warm-up"));
        }
        let expected = finish(backend.submit(&ops).expect("expected"));

        let synchronous = (0..SAMPLES)
            .map(|_| {
                let started = Instant::now();
                let pixels = finish(backend.submit(&ops).expect("frame"));
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                assert!(pixels == expected, "a timed frame changed");
                elapsed
            })
            .collect();
        report("one frame at a time", synchronous, 1);

        const BATCH: usize = 16;
        let overlapped = (0..SAMPLES / 4)
            .map(|_| {
                let mut finished = Vec::with_capacity(BATCH);
                let started = Instant::now();
                let mut flying: VecDeque<Box<dyn Submission>> = VecDeque::new();
                for _ in 0..BATCH {
                    if flying.len() == FRAMES_IN_FLIGHT
                        && let Some(oldest) = flying.pop_front()
                    {
                        finished.push(finish(oldest));
                    }
                    flying.push_back(backend.submit(&ops).expect("frame"));
                }
                finished.extend(flying.into_iter().map(finish));
                let elapsed = started.elapsed().as_secs_f64() * 1000.0 / BATCH as f64;
                // As above, the comparison is outside the timed region.
                assert!(
                    finished.iter().all(|pixels| *pixels == expected),
                    "a timed frame changed"
                );
                elapsed
            })
            .collect();
        report("four frames in flight", overlapped, BATCH);
        let cache = backend.pipeline_cache();
        println!(
            "pipeline cache: {} misses, {} hits",
            cache.misses, cache.hits
        );
    }
}
