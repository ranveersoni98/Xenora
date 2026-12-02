// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime rules of the frame pipeline on the software reference. Expected
//! pixels follow from the geometry and constants each test writes.

use super::*;

const WIDTH: u32 = 256;
const HEIGHT: u32 = 128;
const PITCH: u32 = 1024;
const RT_BYTES: u64 = PITCH as u64 * HEIGHT as u64;

const VCB: ResourceStates = ResourceStates::VERTEX_AND_CONSTANT_BUFFER;
const COPY_DEST: ResourceStates = ResourceStates::COPY_DEST;
const COPY_SOURCE: ResourceStates = ResourceStates::COPY_SOURCE;
const RENDER_TARGET: ResourceStates = ResourceStates::RENDER_TARGET;
const COMMON: ResourceStates = ResourceStates::COMMON;

struct Rig {
    graphics: GraphicsContext,
    memory: GuestMemory,
    device: GraphicsHandle,
    queue: GraphicsHandle,
    upload: GraphicsHandle,
    upload_address: u64,
    vertices: GraphicsHandle,
    target: GraphicsHandle,
    readback: GraphicsHandle,
    readback_address: u64,
    views: GraphicsHandle,
    targets: GraphicsHandle,
    pipeline: GraphicsHandle,
}

/// Upload layout: four constant buffers, then six vertices.
const LEFT_MATRIX: u64 = 0;
const RIGHT_MATRIX: u64 = 256;
const FIRST_TINT: u64 = 512;
const SECOND_TINT: u64 = 768;
const VERTEX_DATA: u64 = 1024;
const VERTEX_BYTES: u64 = 6 * 32;

fn floats(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn square() -> Vec<u8> {
    [
        [-1.0, 1.0],
        [1.0, 1.0],
        [1.0, -1.0],
        [-1.0, 1.0],
        [1.0, -1.0],
        [-1.0, -1.0],
    ]
    .iter()
    .flat_map(|[x, y]| floats(&[*x, *y, 0.5, 1.0, 1.0, 1.0, 1.0, 1.0]))
    .collect()
}

/// A matrix that squeezes the square into one half of the target.
fn half(offset: f32) -> Vec<u8> {
    floats(&[
        0.5, 0.0, 0.0, offset, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ])
}

impl Rig {
    fn new() -> Self {
        let mut graphics = GraphicsContext::new();
        let mut memory = GuestMemory::new();
        let device = graphics.create_device().expect("device");
        let queue = graphics
            .create_command_queue(device, crate::graphics::CommandListType::Direct)
            .expect("queue");
        let upload = graphics
            .frame_create_buffer(device, HeapType::Upload, 1024 + VERTEX_BYTES, &mut memory)
            .expect("upload buffer");
        let upload_address = graphics.frame_map(upload).expect("map upload");
        for (offset, bytes) in [
            (LEFT_MATRIX, half(-0.5)),
            (RIGHT_MATRIX, half(0.5)),
            (FIRST_TINT, floats(&[1.0, 0.0, 0.0, 1.0])),
            (SECOND_TINT, floats(&[0.0, 1.0, 0.0, 1.0])),
            (VERTEX_DATA, square()),
        ] {
            memory
                .write_bytes(upload_address + offset, &bytes)
                .expect("guest write");
        }
        let vertices = graphics
            .frame_create_buffer(device, HeapType::Default, VERTEX_BYTES, &mut memory)
            .expect("vertex buffer");
        let target = graphics
            .frame_create_texture(
                device,
                TextureDesc {
                    width: WIDTH,
                    height: HEIGHT,
                    mip_levels: 1,
                    format: Format::Rgba8Unorm,
                    render_target: true,
                },
                COMMON,
            )
            .expect("render target");
        let readback = graphics
            .frame_create_buffer(device, HeapType::Readback, RT_BYTES, &mut memory)
            .expect("readback buffer");
        let readback_address = graphics.frame_map(readback).expect("map readback");
        let views = graphics
            .frame_create_view_heap(device, ViewHeapType::CbvSrvUav, 4)
            .expect("view heap");
        for (slot, offset) in [LEFT_MATRIX, RIGHT_MATRIX, FIRST_TINT, SECOND_TINT]
            .into_iter()
            .enumerate()
        {
            graphics
                .frame_create_constant_buffer_view(views, slot as u32, upload, offset, 256)
                .expect("constant buffer view");
        }
        let targets = graphics
            .frame_create_view_heap(device, ViewHeapType::Rtv, 1)
            .expect("render target heap");
        graphics
            .frame_create_render_target_view(targets, 0, target)
            .expect("render target view");
        let pipeline = graphics
            .frame_create_pipeline(
                device,
                PipelineDesc {
                    program: Program::Color,
                    color_format: Format::Rgba8Unorm,
                },
            )
            .expect("pipeline");
        Self {
            graphics,
            memory,
            device,
            queue,
            upload,
            upload_address,
            vertices,
            target,
            readback,
            readback_address,
            views,
            targets,
            pipeline,
        }
    }

    fn list(&mut self, commands: &[Command]) -> GraphicsHandle {
        let list = self
            .graphics
            .frame_create_command_list(self.device)
            .expect("list");
        for command in commands {
            self.graphics
                .frame_record(list, command.clone())
                .unwrap_or_else(|error| panic!("record {command:?}: {error}"));
        }
        self.graphics.frame_close_command_list(list).expect("close");
        list
    }

    fn execute(&mut self, list: GraphicsHandle) -> Result<(), FrameError> {
        self.graphics
            .frame_execute(self.queue, list, &mut self.memory)
    }

    /// Fill the default vertex buffer and leave it readable.
    fn setup(&self) -> Vec<Command> {
        vec![
            barrier(self.vertices, COMMON, COPY_DEST),
            Command::CopyBufferRegion {
                dst: self.vertices,
                dst_offset: 0,
                src: self.upload,
                src_offset: VERTEX_DATA,
                len: VERTEX_BYTES,
            },
            barrier(self.vertices, COPY_DEST, VCB),
        ]
    }

    /// Two draws with their own constants, then a copy to the readback.
    fn frame(&self, from: ResourceStates) -> Vec<Command> {
        let rtv = self
            .graphics
            .frame_render_target(self.targets, 0)
            .expect("view");
        let draw = Command::Draw {
            vertex_count: 6,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        };
        vec![
            barrier(self.target, from, RENDER_TARGET),
            Command::SetRenderTarget { target: rtv },
            Command::ClearRenderTarget {
                target: rtv,
                color: [0.0, 0.0, 0.0, 1.0],
            },
            Command::SetViewport(Viewport {
                x: 0.0,
                y: 0.0,
                width: WIDTH as f32,
                height: HEIGHT as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }),
            Command::SetPipeline(self.pipeline),
            Command::SetDescriptorHeaps {
                views: self.views,
                samplers: None,
            },
            Command::SetVertexBuffer {
                resource: self.vertices,
                offset: 0,
                len: VERTEX_BYTES,
                stride: 32,
            },
            Command::SetConstantBuffer {
                parameter: 0,
                slot: 0,
            },
            Command::SetConstantBuffer {
                parameter: 1,
                slot: 2,
            },
            draw.clone(),
            Command::SetConstantBuffer {
                parameter: 0,
                slot: 1,
            },
            Command::SetConstantBuffer {
                parameter: 1,
                slot: 3,
            },
            draw,
            barrier(self.target, RENDER_TARGET, COPY_SOURCE),
            Command::CopyTextureToBuffer(Footprint {
                buffer: self.readback,
                offset: 0,
                row_pitch: PITCH,
                texture: self.target,
                level: 0,
            }),
        ]
    }

    fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let mut texel = [0; 4];
        self.memory
            .read_bytes(
                self.readback_address + u64::from(y * PITCH + x * 4),
                &mut texel,
            )
            .expect("readback");
        texel
    }

    fn assert_halves(&self, left: [u8; 4], right: [u8; 4]) {
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let expected = if x < WIDTH / 2 { left } else { right };
                assert_eq!(self.pixel(x, y), expected, "pixel ({x}, {y})");
            }
        }
    }
}

fn barrier(resource: GraphicsHandle, before: ResourceStates, after: ResourceStates) -> Command {
    Command::Barrier {
        resource,
        before,
        after,
    }
}

#[test]
fn each_draw_reads_its_constant_buffers_and_later_frames_see_guest_updates() {
    let mut rig = Rig::new();
    let mut commands = rig.setup();
    commands.extend(rig.frame(COMMON));
    let first = rig.list(&commands);
    rig.execute(first).expect("first frame");
    rig.assert_halves([255, 0, 0, 255], [0, 255, 0, 255]);

    // The guest rewrites both tints in its mapped upload buffer.
    rig.memory
        .write_bytes(
            rig.upload_address + FIRST_TINT,
            &floats(&[0.0, 0.0, 1.0, 1.0]),
        )
        .expect("update");
    rig.memory
        .write_bytes(
            rig.upload_address + SECOND_TINT,
            &floats(&[1.0, 1.0, 0.0, 1.0]),
        )
        .expect("update");
    let commands = rig.frame(COPY_SOURCE);
    let second = rig.list(&commands);
    rig.execute(second).expect("second frame");
    rig.assert_halves([0, 0, 255, 255], [255, 255, 0, 255]);

    let stats = rig.graphics.frame_execution_stats();
    assert_eq!((stats.submissions, stats.passes, stats.draws), (2, 2, 4));
    assert_eq!(stats.bytes_read_back, 2 * RT_BYTES);
    // Each draw snapshots two upload constant buffers; the first frame also
    // copies the vertices out of the upload buffer.
    assert_eq!(stats.bytes_uploaded, 4 * 512 + VERTEX_BYTES);
    let cache = rig.graphics.frame_pipeline_cache();
    assert_eq!((cache.misses, cache.hits), (1, 3));
}

#[test]
fn a_list_that_fails_to_plan_changes_nothing() {
    let mut rig = Rig::new();
    let mut commands = rig.setup();
    commands.extend(rig.frame(COMMON));
    // The last draw's pixel constants were never bound in a new list: drop
    // both pixel bindings.
    commands.retain(|command| !matches!(command, Command::SetConstantBuffer { parameter: 1, .. }));
    let broken = rig.list(&commands);
    assert_eq!(
        rig.execute(broken),
        Err(FrameError::Invalid("a constant buffer is not bound"))
    );
    assert_eq!(rig.pixel(0, 0), [0; 4], "nothing was read back");
    assert_eq!(rig.graphics.frame_execution_stats().submissions, 0);

    // Every state is still the initial one.
    let mut commands = rig.setup();
    commands.extend(rig.frame(COMMON));
    let valid = rig.list(&commands);
    rig.execute(valid).expect("the original states hold");
    rig.assert_halves([255, 0, 0, 255], [0, 255, 0, 255]);
}

#[test]
fn barriers_must_name_the_current_state() {
    let mut rig = Rig::new();
    let commands = vec![barrier(rig.target, COPY_SOURCE, RENDER_TARGET)];
    let list = rig.list(&commands);
    assert_eq!(
        rig.execute(list),
        Err(FrameError::Invalid("barrier from another state"))
    );
    // A draw into a target that is not in the render-target state.
    let mut commands = rig.setup();
    commands.extend(rig.frame(COMMON));
    commands.remove(3);
    commands.retain(|command| {
        !matches!(
            command,
            Command::ClearRenderTarget { .. }
                | Command::CopyTextureToBuffer(_)
                | Command::Barrier {
                    after: COPY_SOURCE,
                    ..
                }
        )
    });
    let list = rig.list(&commands);
    assert_eq!(
        rig.execute(list),
        Err(FrameError::Invalid("resource is not in the write state"))
    );
}

#[test]
fn heaps_fix_what_a_buffer_may_do() {
    let mut rig = Rig::new();
    let device = rig.device;
    assert!(rig.graphics.frame_map(rig.vertices).is_err());
    assert!(rig.graphics.frame_map(rig.target).is_err());
    rig.graphics.frame_unmap(rig.upload).expect("first unmap");
    assert!(rig.graphics.frame_unmap(rig.upload).is_err());

    let list = rig
        .graphics
        .frame_create_command_list(device)
        .expect("list");
    let refused = [
        barrier(rig.upload, GENERIC_READ, COPY_SOURCE),
        barrier(rig.vertices, COMMON, COMMON),
        barrier(rig.vertices, COMMON, RENDER_TARGET),
        Command::CopyBufferRegion {
            dst: rig.upload,
            dst_offset: 0,
            src: rig.vertices,
            src_offset: 0,
            len: 4,
        },
        Command::CopyBufferRegion {
            dst: rig.vertices,
            dst_offset: VERTEX_BYTES - 2,
            src: rig.upload,
            src_offset: 0,
            len: 4,
        },
        Command::CopyTextureToBuffer(Footprint {
            buffer: rig.readback,
            offset: 0,
            row_pitch: PITCH + 4,
            texture: rig.target,
            level: 0,
        }),
        Command::CopyTextureToBuffer(Footprint {
            buffer: rig.readback,
            offset: 256,
            row_pitch: PITCH,
            texture: rig.target,
            level: 0,
        }),
        Command::CopyTextureToBuffer(Footprint {
            buffer: rig.readback,
            offset: 0,
            row_pitch: PITCH,
            texture: rig.target,
            level: 1,
        }),
        Command::SetVertexBuffer {
            resource: rig.vertices,
            offset: 0,
            len: VERTEX_BYTES + 4,
            stride: 32,
        },
        Command::Draw {
            vertex_count: 3,
            instance_count: 2,
            start_vertex: 0,
            start_instance: 0,
        },
    ];
    for command in refused {
        assert!(
            rig.graphics.frame_record(list, command.clone()).is_err(),
            "{command:?} was recorded"
        );
    }
    for (offset, len) in [(128, 256), (0, 128), (0, 8192), (1024, 256)] {
        assert!(
            rig.graphics
                .frame_create_constant_buffer_view(rig.views, 0, rig.upload, offset, len)
                .is_err(),
            "view of {len} bytes at {offset}"
        );
    }
    assert!(
        rig.graphics
            .frame_create_constant_buffer_view(rig.views, 0, rig.readback, 0, 256)
            .is_err()
    );
    assert!(
        rig.graphics
            .frame_create_render_target_view(rig.views, 0, rig.target)
            .is_err(),
        "a render target view in a constant buffer heap"
    );
}

#[test]
fn objects_hold_their_device_and_recording_lists_hold_their_objects() {
    let mut rig = Rig::new();
    let list = rig
        .graphics
        .frame_create_command_list(rig.device)
        .expect("list");
    rig.graphics
        .frame_record(list, Command::SetPipeline(rig.pipeline))
        .expect("record");
    rig.graphics
        .frame_record(
            list,
            Command::SetDescriptorHeaps {
                views: rig.views,
                samplers: None,
            },
        )
        .expect("record");
    rig.graphics
        .frame_record(list, barrier(rig.vertices, COMMON, COPY_DEST))
        .expect("record");
    assert!(matches!(
        rig.graphics
            .frame_destroy_resource(rig.vertices, &mut rig.memory),
        Err(FrameError::Lifetime(_))
    ));
    assert!(matches!(
        rig.graphics.frame_destroy_view_heap(rig.views),
        Err(FrameError::Lifetime(_))
    ));
    assert!(matches!(
        rig.graphics.frame_destroy_pipeline(rig.pipeline),
        Err(FrameError::Lifetime(_))
    ));
    assert!(matches!(
        rig.graphics.frame_destroy_command_list(list),
        Err(FrameError::Lifetime(_))
    ));
    rig.graphics.frame_close_command_list(list).expect("close");

    rig.graphics
        .destroy_command_queue(rig.queue)
        .expect("queue");
    assert_eq!(
        rig.graphics.destroy_device(rig.device),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    rig.graphics.frame_destroy_command_list(list).expect("list");
    for resource in [rig.upload, rig.vertices, rig.target, rig.readback] {
        rig.graphics
            .frame_destroy_resource(resource, &mut rig.memory)
            .expect("resource");
    }
    assert_eq!(
        rig.graphics.destroy_device(rig.device),
        Err(GraphicsError::ResourceLifetimeViolation),
        "heaps and the pipeline remain"
    );
    for heap in [rig.views, rig.targets] {
        rig.graphics.frame_destroy_view_heap(heap).expect("heap");
    }
    rig.graphics
        .frame_destroy_pipeline(rig.pipeline)
        .expect("pipeline");
    let usage = rig.graphics.frame_memory_usage();
    assert_eq!((usage.total(), usage.resources), (0, 0));
    rig.graphics.destroy_device(rig.device).expect("device");
    assert!(
        rig.memory
            .read_bytes(rig.upload_address, &mut [0; 4])
            .is_err(),
        "the mapped pages were released"
    );
}

#[test]
fn a_view_of_a_destroyed_resource_fails_the_list() {
    let mut rig = Rig::new();
    let constants = rig
        .graphics
        .frame_create_buffer(rig.device, HeapType::Upload, 256, &mut rig.memory)
        .expect("constants");
    rig.graphics
        .frame_create_constant_buffer_view(rig.views, 0, constants, 0, 256)
        .expect("view");
    rig.graphics
        .frame_destroy_resource(constants, &mut rig.memory)
        .expect("destroy");
    let mut commands = rig.setup();
    commands.extend(rig.frame(COMMON));
    let list = rig.list(&commands);
    assert_eq!(
        rig.execute(list),
        Err(FrameError::InvalidHandle("resource"))
    );
}

#[test]
fn byte_budgets_refuse_and_count_what_does_not_fit() {
    let mut graphics = GraphicsContext::new();
    let mut memory = GuestMemory::new();
    let device = graphics.create_device().expect("device");
    let big = MAX_FRAME_BUFFER_BYTES;
    assert!(
        graphics
            .frame_create_buffer(device, HeapType::Default, big + 1, &mut memory)
            .is_err()
    );
    let held: Vec<_> = (0..MAX_FRAME_BYTES / big)
        .map(|_| {
            graphics
                .frame_create_buffer(device, HeapType::Default, big, &mut memory)
                .expect("within budget")
        })
        .collect();
    assert_eq!(
        graphics.frame_create_buffer(device, HeapType::Default, 1, &mut memory),
        Err(FrameError::OutOfMemory("resource bytes"))
    );
    let usage = graphics.frame_memory_usage();
    assert_eq!(usage.default_buffers, MAX_FRAME_BYTES);
    assert_eq!((usage.peak, usage.rejected), (MAX_FRAME_BYTES, 1));
    for buffer in held {
        graphics
            .frame_destroy_resource(buffer, &mut memory)
            .expect("destroy");
    }
    // Mapped buffers also fit in the guest pages reserved for them.
    let mapped: Vec<_> = std::iter::from_fn(|| {
        graphics
            .frame_create_buffer(device, HeapType::Upload, big, &mut memory)
            .ok()
    })
    .take(8)
    .collect();
    assert_eq!(mapped.len(), 4);
    assert_eq!(graphics.frame_memory_usage().upload, 4 * big);
    assert_eq!(graphics.frame_memory_usage().rejected, 2);
}

#[test]
fn a_native_context_without_a_native_frame_backend_refuses_frame_work() {
    let mut graphics = GraphicsContext::new();
    graphics.set_require_metal_without_backend();
    let device = graphics.create_device().expect("device");
    let desc = TextureDesc {
        width: 4,
        height: 4,
        mip_levels: 1,
        format: Format::Rgba8Unorm,
        render_target: true,
    };
    assert_eq!(
        graphics.frame_create_texture(device, desc, COMMON),
        Err(FrameError::NativeRequired)
    );
}

/// A 4 by 4 texture with three levels, filled from an upload buffer, and the
/// views a textured draw needs.
struct Texturing {
    texture: GraphicsHandle,
    staging: GraphicsHandle,
    staging_address: u64,
    vertices: GraphicsHandle,
    samplers: GraphicsHandle,
    pipeline: GraphicsHandle,
}

/// Placed offsets of the three levels in the staging buffer.
const LEVEL_OFFSETS: [u64; 3] = [0, 1024, 1536];

fn level_footprint(texturing: &Texturing, level: u32) -> Footprint {
    Footprint {
        buffer: texturing.staging,
        offset: LEVEL_OFFSETS[level as usize],
        row_pitch: 256,
        texture: texturing.texture,
        level,
    }
}

impl Rig {
    /// Levels: red, green, blue. Slots 0 and 1 of the view heap are the
    /// identity matrix and white constants; slot 2 views every level.
    fn texturing(&mut self) -> Texturing {
        let graphics = &mut self.graphics;
        let texture = graphics
            .frame_create_texture(
                self.device,
                TextureDesc {
                    width: 4,
                    height: 4,
                    mip_levels: 3,
                    format: Format::Rgba8Unorm,
                    render_target: false,
                },
                COMMON,
            )
            .expect("texture");
        let staging = graphics
            .frame_create_buffer(self.device, HeapType::Upload, 2048, &mut self.memory)
            .expect("staging");
        let staging_address = graphics.frame_map(staging).expect("map");
        for (level, colour) in [[255u8, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]]
            .into_iter()
            .enumerate()
        {
            for row in 0..4 >> level {
                self.memory
                    .write_bytes(
                        staging_address + LEVEL_OFFSETS[level] + row * 256,
                        &colour.repeat(4 >> level),
                    )
                    .expect("texels");
            }
        }
        let vertices = graphics
            .frame_create_buffer(
                self.device,
                HeapType::Upload,
                VERTEX_BYTES,
                &mut self.memory,
            )
            .expect("vertices");
        let data = graphics.frame_map(vertices).expect("map");
        let quad: Vec<u8> = [
            [-1.0f32, 1.0],
            [1.0, 1.0],
            [1.0, -1.0],
            [-1.0, 1.0],
            [1.0, -1.0],
            [-1.0, -1.0],
        ]
        .iter()
        .flat_map(|[x, y]| floats(&[*x, *y, 0.5, 1.0, (x + 1.0) * 0.5, (1.0 - y) * 0.5, 0.0, 0.0]))
        .collect();
        self.memory.write_bytes(data, &quad).expect("quad");
        // The identity matrix and a white tint sampling level zero.
        let mut identity = [0.0f32; 16];
        for row in 0..4 {
            identity[row * 5] = 1.0;
        }
        self.memory
            .write_bytes(self.upload_address + LEFT_MATRIX, &floats(&identity))
            .expect("identity");
        self.memory
            .write_bytes(
                self.upload_address + FIRST_TINT,
                &floats(&[1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
            )
            .expect("constants");
        graphics
            .frame_create_shader_resource_view(
                self.views,
                1,
                texture,
                Format::Rgba8Unorm,
                0,
                u32::MAX,
            )
            .expect("view");
        let samplers = graphics
            .frame_create_view_heap(self.device, ViewHeapType::Sampler, 1)
            .expect("sampler heap");
        graphics
            .frame_create_sampler(samplers, 0, SamplerDesc::nearest_clamp())
            .expect("sampler");
        let pipeline = graphics
            .frame_create_pipeline(
                self.device,
                PipelineDesc {
                    program: Program::Textured,
                    color_format: Format::Rgba8Unorm,
                },
            )
            .expect("pipeline");
        Texturing {
            texture,
            staging,
            staging_address,
            vertices,
            samplers,
            pipeline,
        }
    }

    fn textured_frame(&self, texturing: &Texturing, from: ResourceStates) -> Vec<Command> {
        let rtv = self
            .graphics
            .frame_render_target(self.targets, 0)
            .expect("view");
        vec![
            barrier(self.target, from, RENDER_TARGET),
            Command::SetRenderTarget { target: rtv },
            Command::SetViewport(Viewport {
                x: 0.0,
                y: 0.0,
                width: WIDTH as f32,
                height: HEIGHT as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }),
            Command::SetPipeline(texturing.pipeline),
            Command::SetDescriptorHeaps {
                views: self.views,
                samplers: Some(texturing.samplers),
            },
            Command::SetConstantBuffer {
                parameter: 0,
                slot: 0,
            },
            Command::SetConstantBuffer {
                parameter: 1,
                slot: 2,
            },
            Command::SetShaderResource {
                register: 0,
                slot: 1,
            },
            Command::SetSampler {
                register: 0,
                slot: 0,
            },
            Command::SetVertexBuffer {
                resource: texturing.vertices,
                offset: 0,
                len: VERTEX_BYTES,
                stride: 32,
            },
            Command::Draw {
                vertex_count: 6,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            barrier(self.target, RENDER_TARGET, COPY_SOURCE),
            Command::CopyTextureToBuffer(Footprint {
                buffer: self.readback,
                offset: 0,
                row_pitch: PITCH,
                texture: self.target,
                level: 0,
            }),
        ]
    }

    fn set_lod(&mut self, lod: f32) {
        self.memory
            .write_bytes(self.upload_address + FIRST_TINT + 16, &floats(&[lod]))
            .expect("lod");
    }

    fn assert_all(&self, expected: [u8; 4]) {
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                assert_eq!(self.pixel(x, y), expected, "pixel ({x}, {y})");
            }
        }
    }
}

const PSR: ResourceStates = ResourceStates::PIXEL_SHADER_RESOURCE;

#[test]
fn mip_levels_upload_from_a_buffer_and_update_incrementally() {
    let mut rig = Rig::new();
    let texturing = rig.texturing();
    let texture = texturing.texture;
    let mut commands = vec![barrier(texture, COMMON, COPY_DEST)];
    commands.extend(
        (0..3).map(|level| Command::CopyBufferToTexture(level_footprint(&texturing, level))),
    );
    commands.push(barrier(texture, COPY_DEST, PSR));
    commands.extend(rig.textured_frame(&texturing, COMMON));
    let list = rig.list(&commands);
    rig.execute(list).expect("first frame");
    rig.assert_all([255, 0, 0, 255]);

    // Explicit level 2 reads the blue level.
    rig.set_lod(2.0);
    let commands = rig.textured_frame(&texturing, COPY_SOURCE);
    let list = rig.list(&commands);
    rig.execute(list).expect("level two");
    rig.assert_all([0, 0, 255, 255]);

    // The guest rewrites the 2 by 2 level and copies only its right column.
    for row in 0..2 {
        rig.memory
            .write_bytes(
                texturing.staging_address + LEVEL_OFFSETS[1] + row * 256,
                &[255u8, 255, 255, 255, 9, 9, 9, 255],
            )
            .expect("texels");
    }
    rig.set_lod(1.0);
    let mut commands = vec![
        barrier(texture, PSR, COPY_DEST),
        Command::CopyBufferToTextureRegion {
            footprint: Footprint {
                offset: 1024,
                ..level_footprint(&texturing, 1)
            },
            x: 1,
            y: 0,
            width: 1,
            height: 2,
        },
        barrier(texture, COPY_DEST, PSR),
    ];
    commands.extend(rig.textured_frame(&texturing, COPY_SOURCE));
    let list = rig.list(&commands);
    rig.execute(list).expect("partial update");
    // The left column keeps its texels; the right column received the first
    // texel of each staged row.
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let expected = if x < WIDTH / 2 {
                [0, 255, 0, 255]
            } else {
                [255, 255, 255, 255]
            };
            assert_eq!(rig.pixel(x, y), expected, "pixel ({x}, {y})");
        }
    }
}

#[test]
fn sampled_draws_need_readable_views_and_bound_samplers() {
    let mut rig = Rig::new();
    let texturing = rig.texturing();
    // Not yet a shader resource.
    let commands = rig.textured_frame(&texturing, COMMON);
    let list = rig.list(&commands);
    assert_eq!(
        rig.execute(list),
        Err(FrameError::Invalid("resource is not in the read state"))
    );
    let mut commands = vec![barrier(texturing.texture, COMMON, PSR)];
    commands.extend(rig.textured_frame(&texturing, COMMON));
    commands.retain(|command| !matches!(command, Command::SetSampler { .. }));
    let list = rig.list(&commands);
    assert_eq!(
        rig.execute(list),
        Err(FrameError::Invalid("no sampler is bound"))
    );
    for (first, levels, ok) in [(0, 3, true), (2, 1, true), (3, 1, false), (1, 3, false)] {
        let made = rig.graphics.frame_create_shader_resource_view(
            rig.views,
            3,
            texturing.texture,
            Format::Rgba8Unorm,
            first,
            levels,
        );
        assert_eq!(made.is_ok(), ok, "levels {levels} from {first}");
    }
    assert!(
        rig.graphics
            .frame_create_sampler(rig.views, 3, SamplerDesc::nearest_clamp())
            .is_err(),
        "a sampler in a view heap"
    );
}
