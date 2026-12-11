// SPDX-License-Identifier: GPL-3.0-or-later

//! Failed native submission handling: the error reaches the caller, the
//! partially applied work is not retried, and a reset makes the list usable
//! again.

use xenora_loader::graphics::{
    CommandListType, GraphicsContext, GraphicsError, GraphicsHandle, ResourceDesc,
    ResourceDimension, ResourceStates,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

const VERTEX_ADDRESS: u64 = 0x20_000;
const STRIDE: usize = 16;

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
    let vertices: [[f32; 4]; 3] = [
        [-1.0, 1.0, 0.5, 1.0],
        [3.0, 1.0, 0.5, 1.0],
        [-1.0, -3.0, 0.5, 1.0],
    ];
    let bytes: Vec<u8> = vertices
        .as_flattened()
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let vertex_buffer = ctx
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
        vertices: vertex_buffer,
    }
}

fn record_draw(rig: &mut Rig) {
    let ctx = &mut rig.ctx;
    ctx.cmd_set_viewport(rig.list, 2, 2).unwrap();
    ctx.cmd_set_vertex_buffer(rig.list, rig.vertices, 0, STRIDE)
        .unwrap();
    ctx.cmd_draw_instanced(rig.list, 3, 1, 0, 0).unwrap();
    ctx.close_command_list(rig.list).unwrap();
}

#[test]
fn a_backend_error_is_propagated_and_the_list_is_not_retried() {
    let mut rig = rig();
    record_draw(&mut rig);
    rig.ctx.set_metal_backend(|_, _, _| {
        Err(GraphicsError::BackendError(
            "fixture backend failure".into(),
        ))
    });
    assert_eq!(
        rig.ctx
            .execute_command_list(rig.queue, rig.list, &rig.memory),
        Err(GraphicsError::BackendError(
            "fixture backend failure".into()
        ))
    );
    // The command list keeps the failed submission until reset, and a retry
    // does not silently run the draw twice.
    assert_eq!(
        rig.ctx
            .execute_command_list(rig.queue, rig.list, &rig.memory),
        Err(GraphicsError::SubmissionFailed)
    );
    assert_eq!(
        rig.ctx.queue_in_flight_resources(rig.queue).unwrap(),
        vec![rig.vertices]
    );

    rig.ctx.reset_command_list(rig.list, rig.allocator).unwrap();
    assert_eq!(
        rig.ctx.queue_in_flight_resources(rig.queue).unwrap(),
        Vec::new()
    );
    rig.ctx
        .set_metal_backend(|_, viewport, clear| Ok(clear.repeat(viewport.0 * viewport.1)));
    record_draw(&mut rig);
    let outcome = rig
        .ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!((outcome.width, outcome.height), (2, 2));
    assert_eq!(outcome.draw_count, 1);
}

#[test]
fn a_validation_failure_also_requires_a_reset() {
    let mut rig = rig();
    let ctx = &mut rig.ctx;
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
    assert_eq!(
        ctx.execute_command_list(rig.queue, rig.list, &rig.memory),
        Err(GraphicsError::SubmissionFailed)
    );
    ctx.reset_command_list(rig.list, rig.allocator).unwrap();
    ctx.cmd_set_viewport(rig.list, 1, 1).unwrap();
    ctx.close_command_list(rig.list).unwrap();
    let outcome = ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!((outcome.width, outcome.height), (1, 1));
}

#[test]
fn a_fence_timeout_before_submission_is_retryable() {
    let mut rig = rig();
    record_draw(&mut rig);
    let ctx = &mut rig.ctx;
    let fence = ctx.create_fence(rig.device, 0).unwrap();
    ctx.queue_wait(rig.queue, fence, 3).unwrap();
    assert_eq!(
        ctx.execute_command_list(rig.queue, rig.list, &rig.memory),
        Err(GraphicsError::FenceTimeout {
            fence,
            queue: rig.queue,
            requested: 3,
            completed: 0
        })
    );
    // No submission started, so the list is not poisoned and the same
    // dependency can be satisfied by another queue and retried.
    let producer = ctx
        .create_command_queue(rig.device, CommandListType::Direct)
        .unwrap();
    ctx.queue_signal(producer, fence, 3).unwrap();
    let outcome = ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!((outcome.width, outcome.height), (2, 2));
    ctx.destroy_fence(fence).unwrap();
    ctx.destroy_command_queue(producer).unwrap();
}
