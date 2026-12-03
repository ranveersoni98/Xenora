// SPDX-License-Identifier: GPL-3.0-or-later

//! A multi-frame texture update and draw workload on the guest command path
//! (#151): one guest-backed RGBA8 texture and its view are reused across three
//! draws, the guest replaces the texels before each submission, and two
//! rejected submissions leave the target untouched before recovery.
//!
//! Every expected image is written from the texel formula below; the draw
//! maps pixel `(x, y)` of the 4 by 4 target to texel `(x, y)`.

use xenora_loader::graphics::{
    CommandListType, DXGI_FORMAT_R8G8B8A8_UNORM, DescriptorRange, DescriptorRangeType,
    ExecutionOutcome, GraphicsContext, GraphicsError, GraphicsHandle, ResourceDesc,
    ResourceDimension, ResourceStates, RootParameter, RootSignatureDesc, SamplerDesc,
    ShaderResourceViewDesc, ShaderVisibility, SrvDimension,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

const VERTEX_ADDRESS: u64 = 0x10_0000;
const TEXTURE_ADDRESS: u64 = 0x20_0000;
const SIZE: usize = 4;
const CLEAR: [u8; 4] = [1, 2, 3, 255];

/// Position then texture coordinate: a fullscreen triangle whose pixel
/// centres sample texel centres.
const VERTICES: [[f32; 8]; 3] = [
    [-1.0, -1.0, 0.5, 1.0, 0.0, 1.0, 0.0, 1.0],
    [3.0, -1.0, 0.5, 1.0, 2.0, 1.0, 0.0, 1.0],
    [-1.0, 3.0, 0.5, 1.0, 0.0, -1.0, 0.0, 1.0],
];

/// Texel `(x, y)` of frame `frame`.
fn texels(frame: u8) -> Vec<u8> {
    (0..16u8)
        .flat_map(|i| {
            let (x, y) = (i % 4, i / 4);
            [40 * frame + 10 * x, 20 * y + frame, 250 - 60 * frame, 255]
        })
        .collect()
}

struct Workload {
    graphics: GraphicsContext,
    memory: GuestMemory,
    queue: GraphicsHandle,
    allocator: GraphicsHandle,
    list: GraphicsHandle,
    vertices: GraphicsHandle,
    texture: GraphicsHandle,
    target: GraphicsHandle,
    views: GraphicsHandle,
    samplers: GraphicsHandle,
    root_signature: GraphicsHandle,
}

fn table(range_type: DescriptorRangeType) -> RootParameter {
    RootParameter::DescriptorTable {
        ranges: vec![DescriptorRange {
            range_type,
            num_descriptors: 1,
            base_shader_register: 0,
            register_space: 0,
            offset_in_descriptors_from_table_start: 0,
        }],
        visibility: ShaderVisibility::Pixel,
    }
}

fn vertex_bytes() -> Vec<u8> {
    VERTICES
        .as_flattened()
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn vertex_memory() -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            VERTEX_ADDRESS,
            0x1000,
            MemoryPermissions::READ_ONLY,
            &vertex_bytes(),
        )
        .expect("vertex region");
    memory
}

impl Workload {
    fn new() -> Self {
        let mut graphics = GraphicsContext::new();
        let device = graphics.create_device().expect("device");
        let queue = graphics
            .create_command_queue(device, CommandListType::Direct)
            .expect("queue");
        let allocator = graphics
            .create_command_allocator(device, CommandListType::Direct)
            .expect("allocator");
        let list = graphics
            .create_command_list(device, allocator, CommandListType::Direct)
            .expect("list");
        let mut memory = vertex_memory();
        memory
            .map_region(TEXTURE_ADDRESS, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("texture region");
        let vertices = graphics
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: vertex_bytes().len() as u64,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                Some(VERTEX_ADDRESS),
            )
            .expect("vertex buffer");
        let texture = graphics
            .create_committed_texture2d(
                device,
                SIZE as u32,
                SIZE as u32,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                ResourceStates::PIXEL_SHADER_RESOURCE,
                Some(TEXTURE_ADDRESS),
            )
            .expect("texture");
        let target = graphics
            .create_committed_texture2d(
                device,
                SIZE as u32,
                SIZE as u32,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                ResourceStates::RENDER_TARGET,
                None,
            )
            .expect("render target");
        let views = graphics
            .create_descriptor_heap(device, 0, 1, true)
            .expect("view heap");
        let start = graphics
            .cpu_descriptor_handle_for_heap_start(views)
            .expect("view handle");
        graphics
            .create_shader_resource_view(
                texture,
                &ShaderResourceViewDesc {
                    format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    view_dimension: SrvDimension::Texture2D,
                    most_detailed_mip: 0,
                    mip_levels: 1,
                },
                start,
            )
            .expect("view");
        let samplers = graphics
            .create_descriptor_heap(device, 1, 1, true)
            .expect("sampler heap");
        let start = graphics
            .cpu_descriptor_handle_for_heap_start(samplers)
            .expect("sampler handle");
        graphics
            .create_sampler(&SamplerDesc::point_clamp(), start)
            .expect("sampler");
        let root_signature = graphics
            .create_root_signature(
                device,
                &RootSignatureDesc {
                    parameters: vec![
                        table(DescriptorRangeType::Srv),
                        table(DescriptorRangeType::Sampler),
                    ],
                    static_sampler_count: 0,
                },
            )
            .expect("root signature");
        Self {
            graphics,
            memory,
            queue,
            allocator,
            list,
            vertices,
            texture,
            target,
            views,
            samplers,
            root_signature,
        }
    }

    /// The guest replaces the texels in its own memory.
    fn update(&mut self, frame: u8) {
        self.memory
            .write_bytes(TEXTURE_ADDRESS, &texels(frame))
            .expect("guest write");
    }

    /// Record one draw, optionally moving the texture into another state
    /// first.
    fn record(&mut self, barrier: Option<(ResourceStates, ResourceStates)>) {
        let graphics = &mut self.graphics;
        graphics
            .reset_command_list(self.list, self.allocator)
            .expect("reset");
        if let Some((before, after)) = barrier {
            graphics
                .cmd_resource_barrier(self.list, self.texture, before, after)
                .expect("barrier");
        }
        graphics
            .cmd_set_render_targets(self.list, Some(self.target), CLEAR)
            .expect("target");
        graphics
            .cmd_set_viewport(self.list, SIZE, SIZE)
            .expect("viewport");
        graphics
            .cmd_set_vertex_buffer(self.list, self.vertices, 0, 32)
            .expect("vertices");
        graphics
            .cmd_set_descriptor_heaps(self.list, &[self.views, self.samplers])
            .expect("heaps");
        graphics
            .cmd_set_graphics_root_signature(self.list, self.root_signature)
            .expect("root signature");
        for (parameter, heap) in [(0, self.views), (1, self.samplers)] {
            let base = graphics
                .gpu_descriptor_handle_for_heap_start(heap)
                .expect("table base");
            graphics
                .cmd_set_graphics_root_descriptor_table(self.list, parameter, base)
                .expect("table");
        }
        graphics
            .cmd_draw_instanced(self.list, 3, 1, 0, 0)
            .expect("draw");
        graphics.close_command_list(self.list).expect("close");
    }

    fn execute(&mut self) -> Result<ExecutionOutcome, GraphicsError> {
        self.graphics
            .execute_command_list(self.queue, self.list, &self.memory)
    }

    fn target_bytes(&self) -> Vec<u8> {
        self.graphics
            .resource_bytes(self.target)
            .expect("target")
            .to_vec()
    }

    /// Three updated frames, a draw while the texture is being copied into, a
    /// draw whose backing pages are gone, and recovery.
    fn run(&mut self) {
        for frame in 0..3 {
            self.update(frame);
            self.record(None);
            let outcome = self.execute().expect("frame");
            assert_eq!(outcome.draw_count, 1, "frame {frame}");
            assert_eq!(outcome.pixels, texels(frame), "frame {frame}");
            assert_eq!(self.target_bytes(), texels(frame), "frame {frame}");
        }

        // The texture is in the copy-destination state: the draw is refused.
        self.update(3);
        self.record(Some((
            ResourceStates::PIXEL_SHADER_RESOURCE,
            ResourceStates::COPY_DEST,
        )));
        assert_eq!(
            self.execute(),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        assert_eq!(self.target_bytes(), texels(2), "refused draw");

        // The guest memory without the texture backing: the update cannot be
        // read, so nothing is drawn.
        self.record(Some((
            ResourceStates::COPY_DEST,
            ResourceStates::PIXEL_SHADER_RESOURCE,
        )));
        let complete = std::mem::replace(&mut self.memory, vertex_memory());
        assert!(matches!(self.execute(), Err(GraphicsError::Memory(_))));
        assert_eq!(self.target_bytes(), texels(2), "unreadable update");
        self.memory = complete;

        // The barrier of the failed list already applied; draw the update.
        self.record(None);
        let outcome = self.execute().expect("recovery");
        assert_eq!(outcome.pixels, texels(3));
        assert_eq!(self.target_bytes(), texels(3));
    }
}

#[test]
fn guest_texture_updates_reach_each_software_draw() {
    Workload::new().run();
}

#[test]
#[cfg_attr(
    not(feature = "gpu-tests"),
    ignore = "needs native Metal device; run scripts/test-gpu.sh"
)]
fn guest_texture_updates_reach_each_metal_draw() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use xenora_loader::graphics::GraphicsBackendId;
    use xenora_metal::NativeCompute;
    use xenora_metal::sampler::MetalSampler;
    use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
    use xenora_shader::{Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics};

    // The translated `image_sample_lz` pixel stage over the varying vertex
    // fixture.
    const PIXEL: [u8; 36] = [
        0x00, 0x00, 0x08, 0xc8, 0x01, 0x00, 0x09, 0xc8, 0x00, 0x01, 0x0c, 0xc8, 0x01, 0x01, 0x0d,
        0xc8, 0x08, 0x0f, 0x9c, 0xf0, 0x02, 0x04, 0x40, 0x00, 0x0f, 0x18, 0x00, 0xf8, 0x04, 0x05,
        0x06, 0x07, 0x00, 0x00, 0x81, 0xbf,
    ];
    let msl = compile_graphics(
        Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin"),
        &PIXEL,
    )
    .expect("translate the sampling pair")
    .msl;
    let gpu = Arc::new(NativeCompute::new().expect("native Metal device"));
    let draws = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&draws);
    let mut workload = Workload::new();
    workload.graphics.set_metal_textured_backend(move |draw| {
        let failed =
            |error: xenora_metal::MetalError| GraphicsError::BackendError(error.to_string());
        let sampler = MetalSampler::new(gpu.device(), xenora_texture::SamplerDesc::nearest_clamp())
            .map_err(failed)?;
        let (width, height) = (draw.texture.width as usize, draw.texture.height as usize);
        let desc = Rgba8TextureDesc::new(width, height, 1).map_err(failed)?;
        let level = Rgba8MipLevel::new_packed(0, width, height, draw.texture.bytes);
        let texture = MetalRgba8Texture::upload(gpu.device(), desc, &[level]).map_err(failed)?;
        counted.fetch_add(1, Ordering::Relaxed);
        gpu.render_rgba8_sampled(
            &msl,
            [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
            &draw.positions,
            &draw.texcoords,
            [draw.viewport.0, draw.viewport.1],
            draw.clear_color,
            Some((&texture, &sampler)),
        )
        .map_err(failed)
    });
    assert_eq!(
        workload.graphics.current_backend_id(),
        GraphicsBackendId::MetalNative
    );
    workload.run();
    assert_eq!(draws.load(Ordering::Relaxed), 4, "one draw per good frame");
}
