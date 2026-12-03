// SPDX-License-Identifier: GPL-3.0-or-later

//! Resource ownership across live command lists, descriptor heaps,
//! submissions and fences.
//!
//! These tests use independently authored buffers. They do not execute a
//! commercial binary and make no Xbox device-ABI claim.

use xenora_loader::graphics::{
    CommandListType, GraphicsContext, GraphicsError, GraphicsHandle, ResourceDesc,
    ResourceDimension, ResourceStates,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

const VERTEX_ADDRESS: u64 = 0x20_000;
const STRIDE: usize = 16;

fn triangle_bytes() -> Vec<u8> {
    let vertices: [[f32; 4]; 3] = [
        [-1.0, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ];
    vertices
        .as_flattened()
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn buffer(ctx: &mut GraphicsContext, device: GraphicsHandle, size: u64) -> GraphicsHandle {
    ctx.create_committed_resource(
        device,
        ResourceDesc {
            dimension: ResourceDimension::Buffer,
            width: size,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: false,
        },
        ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
        None,
    )
    .expect("buffer")
}

struct Rig {
    ctx: GraphicsContext,
    memory: GuestMemory,
    device: GraphicsHandle,
    queue: GraphicsHandle,
    allocator: GraphicsHandle,
    list: GraphicsHandle,
    vertices: GraphicsHandle,
}

fn rig() -> Rig {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let queue = ctx
        .create_command_queue(device, CommandListType::Direct)
        .unwrap();
    let allocator = ctx
        .create_command_allocator(device, CommandListType::Direct)
        .unwrap();
    let list = ctx
        .create_command_list(device, allocator, CommandListType::Direct)
        .unwrap();
    let bytes = triangle_bytes();
    let vertices = ctx
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: bytes.len() as u64,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            Some(VERTEX_ADDRESS),
        )
        .unwrap();
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(VERTEX_ADDRESS, 0x1000, MemoryPermissions::READ_ONLY, &bytes)
        .unwrap();
    Rig {
        ctx,
        memory,
        device,
        queue,
        allocator,
        list,
        vertices,
    }
}

#[test]
fn a_closed_list_holds_a_resource_until_it_is_reset_or_destroyed() {
    let mut rig = rig();
    let ctx = &mut rig.ctx;
    ctx.cmd_set_vertex_buffer(rig.list, rig.vertices, 0, STRIDE)
        .unwrap();
    ctx.close_command_list(rig.list).unwrap();
    assert_eq!(ctx.resource_reference_count(rig.vertices), 1);
    assert_eq!(
        ctx.destroy_resource(rig.vertices),
        Err(GraphicsError::ResourceLifetimeViolation)
    );

    // Reset releases the closed list's references without destroying the
    // list itself.
    ctx.reset_command_list(rig.list, rig.allocator).unwrap();
    assert_eq!(ctx.resource_reference_count(rig.vertices), 0);
    ctx.destroy_resource(rig.vertices).unwrap();

    // A second resource referenced by a destroyed list is released too.
    let other = buffer(ctx, rig.device, 64);
    ctx.cmd_set_vertex_buffer(rig.list, other, 0, STRIDE)
        .unwrap();
    ctx.close_command_list(rig.list).unwrap();
    assert_eq!(
        ctx.destroy_resource(other),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    ctx.destroy_command_list(rig.list).unwrap();
    ctx.destroy_resource(other).unwrap();
}

#[test]
fn a_descriptor_heap_slot_holds_its_sampled_resource() {
    use xenora_loader::graphics::{
        DXGI_FORMAT_R8G8B8A8_UNORM, ShaderResourceViewDesc, SrvDimension,
    };

    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let heap = ctx.create_descriptor_heap(device, 0, 1, true).unwrap();
    let start = ctx.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let first = ctx
        .create_committed_texture2d(
            device,
            2,
            2,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            ResourceStates::COMMON,
            None,
        )
        .unwrap();
    let second = ctx
        .create_committed_texture2d(
            device,
            2,
            2,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            ResourceStates::COMMON,
            None,
        )
        .unwrap();
    let desc = ShaderResourceViewDesc {
        format: DXGI_FORMAT_R8G8B8A8_UNORM,
        view_dimension: SrvDimension::Texture2D,
        most_detailed_mip: 0,
        mip_levels: 1,
    };
    ctx.create_shader_resource_view(first, &desc, start)
        .unwrap();
    assert_eq!(ctx.resource_reference_count(first), 1);
    assert_eq!(
        ctx.destroy_resource(first),
        Err(GraphicsError::ResourceLifetimeViolation)
    );

    // Rewriting the same slot releases the first texture.
    ctx.create_shader_resource_view(second, &desc, start)
        .unwrap();
    assert_eq!(ctx.resource_reference_count(first), 0);
    assert_eq!(ctx.resource_reference_count(second), 1);
    ctx.destroy_resource(first).unwrap();
}

#[test]
fn a_failed_submission_keeps_in_flight_ownership_until_reset() {
    let mut rig = rig();
    let ctx = &mut rig.ctx;
    // The barrier's "before" state does not match the resource, so execution
    // fails after the submission has started.
    ctx.cmd_resource_barrier(
        rig.list,
        rig.vertices,
        ResourceStates::RENDER_TARGET,
        ResourceStates::COMMON,
    )
    .unwrap();
    ctx.close_command_list(rig.list).unwrap();
    assert_eq!(
        ctx.execute_command_list(rig.queue, rig.list, &rig.memory),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    let references = ctx.resource_references(rig.vertices);
    assert_eq!(references.recorded, 1);
    assert_eq!(references.in_flight, 1);
    assert_eq!(references.descriptors, 0);
    assert_eq!(
        ctx.queue_in_flight_resources(rig.queue).unwrap(),
        vec![rig.vertices]
    );
    assert_eq!(ctx.queue_retired_submissions(rig.queue).unwrap(), 0);
    assert_eq!(
        ctx.destroy_command_list(rig.list),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    assert_eq!(
        ctx.destroy_resource(rig.vertices),
        Err(GraphicsError::ResourceLifetimeViolation)
    );

    // Reset abandons the failed submission and releases both attributions.
    ctx.reset_command_list(rig.list, rig.allocator).unwrap();
    assert!(ctx.resource_references(rig.vertices).is_empty());
    assert_eq!(
        ctx.queue_in_flight_resources(rig.queue).unwrap(),
        Vec::new()
    );
    ctx.destroy_resource(rig.vertices).unwrap();
    ctx.close_command_list(rig.list).unwrap();
    ctx.destroy_command_list(rig.list).unwrap();
}

#[test]
fn destroying_a_descriptor_heap_and_root_signature_releases_their_holds() {
    use xenora_loader::graphics::{
        DXGI_FORMAT_R8G8B8A8_UNORM, DescriptorRange, DescriptorRangeType, RootParameter,
        RootSignatureDesc, ShaderResourceViewDesc, ShaderVisibility, SrvDimension,
    };

    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let queue = ctx
        .create_command_queue(device, CommandListType::Direct)
        .unwrap();
    let allocator = ctx
        .create_command_allocator(device, CommandListType::Direct)
        .unwrap();
    let list = ctx
        .create_command_list(device, allocator, CommandListType::Direct)
        .unwrap();
    let texture = ctx
        .create_committed_texture2d(
            device,
            2,
            2,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            ResourceStates::COMMON,
            None,
        )
        .unwrap();
    let heap = ctx.create_descriptor_heap(device, 0, 1, true).unwrap();
    let slot = ctx.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    ctx.create_shader_resource_view(
        texture,
        &ShaderResourceViewDesc {
            format: DXGI_FORMAT_R8G8B8A8_UNORM,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        },
        slot,
    )
    .unwrap();
    let signature = ctx
        .create_root_signature(
            device,
            &RootSignatureDesc {
                parameters: vec![
                    RootParameter::DescriptorTable {
                        ranges: vec![DescriptorRange {
                            range_type: DescriptorRangeType::Srv,
                            num_descriptors: 1,
                            base_shader_register: 0,
                            register_space: 0,
                            offset_in_descriptors_from_table_start: 0,
                        }],
                        visibility: ShaderVisibility::Pixel,
                    },
                    RootParameter::DescriptorTable {
                        ranges: vec![DescriptorRange {
                            range_type: DescriptorRangeType::Sampler,
                            num_descriptors: 1,
                            base_shader_register: 0,
                            register_space: 0,
                            offset_in_descriptors_from_table_start: 0,
                        }],
                        visibility: ShaderVisibility::Pixel,
                    },
                ],
                static_sampler_count: 0,
            },
        )
        .unwrap();

    // A binding recorded by a live list holds both objects.
    ctx.cmd_set_descriptor_heaps(list, &[heap]).unwrap();
    ctx.cmd_set_graphics_root_signature(list, signature)
        .unwrap();
    assert_eq!(
        ctx.destroy_descriptor_heap(heap),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    assert_eq!(
        ctx.destroy_root_signature(signature),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    assert_eq!(
        ctx.destroy_resource(texture),
        Err(GraphicsError::ResourceLifetimeViolation)
    );

    // Reset clears the recorded bindings, so the heap and signature can be
    // released, and destroying the heap releases the SRV hold on the texture.
    ctx.reset_command_list(list, allocator).unwrap();
    ctx.destroy_descriptor_heap(heap).unwrap();
    ctx.destroy_root_signature(signature).unwrap();
    assert!(ctx.resource_references(texture).is_empty());
    ctx.destroy_resource(texture).unwrap();

    ctx.close_command_list(list).unwrap();
    ctx.destroy_command_list(list).unwrap();
    ctx.destroy_command_allocator(allocator).unwrap();
    ctx.destroy_command_queue(queue).unwrap();
    ctx.destroy_device(device).unwrap();
}

#[test]
fn submitted_work_and_fences_do_not_release_a_list_reference_early() {
    let mut rig = rig();
    let ctx = &mut rig.ctx;
    ctx.cmd_set_viewport(rig.list, 2, 2).unwrap();
    ctx.cmd_set_vertex_buffer(rig.list, rig.vertices, 0, STRIDE)
        .unwrap();
    ctx.cmd_draw_instanced(rig.list, 3, 1, 0, 0).unwrap();
    ctx.close_command_list(rig.list).unwrap();
    assert_eq!(ctx.queue_retired_submissions(rig.queue).unwrap(), 0);
    ctx.execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!(ctx.queue_retired_submissions(rig.queue).unwrap(), 1);
    assert_eq!(
        ctx.queue_in_flight_resources(rig.queue).unwrap(),
        Vec::new()
    );
    assert_eq!(
        ctx.queue_submitted_resources(rig.queue).unwrap(),
        vec![rig.vertices]
    );

    // A fence value and a completed submission do not free a resource the
    // submitted command list still names.
    let fence = ctx.create_fence(rig.device, 0).unwrap();
    ctx.queue_signal(rig.queue, fence, 1).unwrap();
    ctx.wait_for_fence(fence, 1, std::time::Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        ctx.destroy_resource(rig.vertices),
        Err(GraphicsError::ResourceLifetimeViolation)
    );

    ctx.destroy_command_list(rig.list).unwrap();
    assert_eq!(
        ctx.queue_submitted_resources(rig.queue).unwrap(),
        Vec::new()
    );
    ctx.destroy_resource(rig.vertices).unwrap();
    ctx.destroy_command_allocator(rig.allocator).unwrap();
    ctx.destroy_fence(fence).unwrap();
    ctx.destroy_command_queue(rig.queue).unwrap();
    ctx.destroy_device(rig.device).unwrap();
}
