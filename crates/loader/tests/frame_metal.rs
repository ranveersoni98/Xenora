// SPDX-License-Identifier: GPL-3.0-or-later

//! The guest frame runtime on native Metal: upload, default and readback
//! heaps with per-draw constant buffers. Expected pixels follow from the
//! constants this test writes.

#![cfg(all(feature = "gpu-tests", target_arch = "aarch64", target_os = "macos"))]

use xenora_loader::GuestMemory;
use xenora_loader::graphics::frame::{
    BackendKind, Command, Footprint, Format, HeapType, PipelineDesc, Program, TextureDesc,
    ViewHeapType, Viewport,
};
use xenora_loader::graphics::{CommandListType, GraphicsContext, GraphicsError, ResourceStates};
use xenora_metal::{MetalFrameBackend, NativeCompute};

const WIDTH: u32 = 512;
const HEIGHT: u32 = 256;
const PITCH: u32 = WIDTH * 4;
const VERTICES: u64 = 6 * 32;

fn floats(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

#[test]
fn upload_default_and_readback_heaps_drive_metal_draws() {
    let gpu = NativeCompute::new().expect("native Metal device");
    let mut graphics = GraphicsContext::new();
    // Configuring the context for Metal forbids the software reference.
    graphics.set_metal_backend(|_, _, _| {
        Err(GraphicsError::Unsupported("the legacy path is not used"))
    });
    graphics
        .set_frame_backend(MetalFrameBackend::new(&gpu).expect("frame backend"))
        .expect("install");
    assert_eq!(graphics.frame_backend_kind(), BackendKind::MetalNative);
    let mut memory = GuestMemory::new();
    let device = graphics.create_device().expect("device");
    let queue = graphics
        .create_command_queue(device, CommandListType::Direct)
        .expect("queue");

    let upload = graphics
        .frame_create_buffer(device, HeapType::Upload, 1024 + VERTICES, &mut memory)
        .expect("upload buffer");
    let data = graphics.frame_map(upload).expect("map");
    for (offset, scale) in [(0u64, -0.5f32), (256, 0.5)] {
        memory
            .write_bytes(
                data + offset,
                &floats(&[
                    0.5, 0.0, 0.0, scale, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0,
                    1.0,
                ]),
            )
            .expect("matrix");
    }
    let square: Vec<u8> = [
        [-1.0, 1.0],
        [1.0, 1.0],
        [1.0, -1.0],
        [-1.0, 1.0],
        [1.0, -1.0],
        [-1.0, -1.0],
    ]
    .iter()
    .flat_map(|[x, y]| floats(&[*x, *y, 0.5, 1.0, 1.0, 1.0, 1.0, 1.0]))
    .collect();
    memory.write_bytes(data + 1024, &square).expect("vertices");

    let vertices = graphics
        .frame_create_buffer(device, HeapType::Default, VERTICES, &mut memory)
        .expect("default buffer");
    let target = graphics
        .frame_create_texture(
            device,
            TextureDesc {
                width: WIDTH,
                height: HEIGHT,
                mip_levels: 1,
                format: Format::Rgba8Unorm,
                render_target: true,
                depth_stencil: false,
            },
            ResourceStates::RENDER_TARGET,
        )
        .expect("target");
    let readback = graphics
        .frame_create_buffer(
            device,
            HeapType::Readback,
            u64::from(PITCH * HEIGHT),
            &mut memory,
        )
        .expect("readback");
    let pixels = graphics.frame_map(readback).expect("map");
    let views = graphics
        .frame_create_view_heap(device, ViewHeapType::CbvSrvUav, 4)
        .expect("views");
    for (slot, offset) in [0u64, 256, 512, 768].into_iter().enumerate() {
        graphics
            .frame_create_constant_buffer_view(views, slot as u32, upload, offset, 256)
            .expect("view");
    }
    let targets = graphics
        .frame_create_view_heap(device, ViewHeapType::Rtv, 1)
        .expect("targets");
    graphics
        .frame_create_render_target_view(targets, 0, target)
        .expect("view");
    let rtv = graphics.frame_render_target(targets, 0).expect("view");
    let pipeline = graphics
        .frame_create_pipeline(
            device,
            PipelineDesc::color(Program::Color, Format::Rgba8Unorm),
        )
        .expect("pipeline");
    let list = graphics.frame_create_command_list(device).expect("list");

    let draw = Command::Draw {
        vertex_count: 6,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    for (frame, tints) in [
        ([1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0, 1.0], [1.0, 1.0, 0.0, 1.0]),
    ]
    .into_iter()
    .enumerate()
    {
        memory
            .write_bytes(data + 512, &floats(&tints.0))
            .expect("tint");
        memory
            .write_bytes(data + 768, &floats(&tints.1))
            .expect("tint");
        let mut commands = Vec::new();
        if frame == 0 {
            commands.extend([
                Command::Barrier {
                    resource: vertices,
                    before: ResourceStates::COMMON,
                    after: ResourceStates::COPY_DEST,
                },
                Command::CopyBufferRegion {
                    dst: vertices,
                    dst_offset: 0,
                    src: upload,
                    src_offset: 1024,
                    len: VERTICES,
                },
                Command::Barrier {
                    resource: vertices,
                    before: ResourceStates::COPY_DEST,
                    after: ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                },
            ]);
        } else {
            commands.push(Command::Barrier {
                resource: target,
                before: ResourceStates::COPY_SOURCE,
                after: ResourceStates::RENDER_TARGET,
            });
        }
        commands.extend([
            Command::SetRenderTargets {
                color: Some(rtv),
                depth: None,
            },
            Command::SetViewport(Viewport {
                x: 0.0,
                y: 0.0,
                width: WIDTH as f32,
                height: HEIGHT as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }),
            Command::SetPipeline(pipeline),
            Command::SetDescriptorHeaps {
                views,
                samplers: None,
            },
            Command::SetVertexBuffer {
                input: 0,
                resource: vertices,
                offset: 0,
                len: VERTICES,
                stride: 32,
            },
        ]);
        for (matrix, tint) in [(0, 2), (1, 3)] {
            commands.extend([
                Command::SetConstantBuffer {
                    parameter: 0,
                    slot: matrix,
                },
                Command::SetConstantBuffer {
                    parameter: 1,
                    slot: tint,
                },
                draw.clone(),
            ]);
        }
        commands.extend([
            Command::Barrier {
                resource: target,
                before: ResourceStates::RENDER_TARGET,
                after: ResourceStates::COPY_SOURCE,
            },
            Command::CopyTextureToBuffer(Footprint {
                buffer: readback,
                offset: 0,
                row_pitch: PITCH,
                texture: target,
                level: 0,
            }),
        ]);
        if frame > 0 {
            graphics.frame_reset_command_list(list).expect("reset");
        }
        for command in commands {
            graphics.frame_record(list, command).expect("record");
        }
        graphics.frame_close_command_list(list).expect("close");
        graphics
            .frame_execute(queue, list, &mut memory)
            .expect("execute");

        let encode = |colour: [f32; 4]| colour.map(|channel| (channel * 255.0) as u8);
        let (left, right) = (encode(tints.0), encode(tints.1));
        let mut bytes = vec![0; (PITCH * HEIGHT) as usize];
        memory.read_bytes(pixels, &mut bytes).expect("readback");
        for (index, texel) in bytes.as_chunks::<4>().0.iter().enumerate() {
            let x = index as u32 % WIDTH;
            let expected = if x < WIDTH / 2 { left } else { right };
            assert_eq!(*texel, expected, "frame {frame}, pixel {index}");
        }
    }
    let stats = graphics.frame_execution_stats();
    assert_eq!((stats.submissions, stats.draws), (2, 4));
    let cache = graphics.frame_pipeline_cache();
    assert_eq!((cache.misses, cache.hits), (1, 3));
}
