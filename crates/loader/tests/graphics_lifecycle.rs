// SPDX-License-Identifier: GPL-3.0-or-later

//! Command allocator reset and command list lifecycle validation.
//!
//! These tests use only the public graphics contract and independently
//! authored buffers.

use xenora_loader::graphics::{
    CommandListType, GraphicsContext, GraphicsError, GraphicsHandle, ResourceDesc,
    ResourceDimension, ResourceStates,
};

fn buffer(ctx: &mut GraphicsContext, device: GraphicsHandle) -> GraphicsHandle {
    ctx.create_committed_resource(
        device,
        ResourceDesc {
            dimension: ResourceDimension::Buffer,
            width: 64,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: false,
        },
        ResourceStates::COMMON,
        None,
    )
    .unwrap()
}

#[test]
fn create_and_reset_reject_foreign_or_mistyped_allocators() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let other = ctx.create_device().unwrap();
    let foreign_allocator = ctx
        .create_command_allocator(other, CommandListType::Direct)
        .unwrap();
    let copy_allocator = ctx
        .create_command_allocator(device, CommandListType::Copy)
        .unwrap();
    let allocator = ctx
        .create_command_allocator(device, CommandListType::Direct)
        .unwrap();
    let list = ctx
        .create_command_list(device, allocator, CommandListType::Direct)
        .unwrap();

    assert_eq!(
        ctx.create_command_list(device, foreign_allocator, CommandListType::Direct),
        Err(GraphicsError::InvalidAllocatorHandle)
    );
    // The wave lineage deliberately superseded the richer typing this test
    // originally pinned: 3b8a67983 typed mismatched reset allocators as
    // invalid handles to match the compute witnesses, explicitly noting no
    // consumer pins the richer typing on this path.
    assert_eq!(
        ctx.reset_command_list(list, foreign_allocator),
        Err(GraphicsError::InvalidAllocatorHandle)
    );
    assert_eq!(
        ctx.reset_command_list(list, copy_allocator),
        Err(GraphicsError::InvalidAllocatorHandle)
    );
    assert_eq!(
        ctx.reset_command_list(
            list,
            GraphicsHandle {
                id: 999,
                generation: 1
            }
        ),
        Err(GraphicsError::InvalidAllocatorHandle)
    );

    // A successful reset adopts the allocator and reopens the list.
    ctx.close_command_list(list).unwrap();
    ctx.reset_command_list(list, allocator).unwrap();
    assert!(ctx.cmd_set_viewport(list, 2, 2).is_ok());
}

#[test]
fn allocator_reset_requires_closed_lists_and_no_in_flight_work() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let allocator = ctx
        .create_command_allocator(device, CommandListType::Direct)
        .unwrap();
    let list = ctx
        .create_command_list(device, allocator, CommandListType::Direct)
        .unwrap();
    assert!(!ctx.allocator_is_reset(allocator).unwrap());

    // A recording list keeps the allocator busy.
    assert_eq!(
        ctx.reset_command_allocator(allocator),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    ctx.close_command_list(list).unwrap();
    ctx.reset_command_allocator(allocator).unwrap();
    assert!(ctx.allocator_is_reset(allocator).unwrap());

    // A failed submission keeps the list in flight, and the allocator cannot
    // be reset until the list is reset even though it is closed.
    let resource = buffer(&mut ctx, device);
    ctx.reset_command_list(list, allocator).unwrap();
    ctx.cmd_resource_barrier(
        list,
        resource,
        ResourceStates::RENDER_TARGET,
        ResourceStates::COMMON,
    )
    .unwrap();
    ctx.close_command_list(list).unwrap();
    let queue = ctx
        .create_command_queue(device, CommandListType::Direct)
        .unwrap();
    assert!(
        ctx.execute_command_list(queue, list, &xenora_loader::memory::GuestMemory::new())
            .is_err()
    );
    assert_eq!(
        ctx.reset_command_allocator(allocator),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    ctx.reset_command_list(list, allocator).unwrap();
    assert_eq!(
        ctx.reset_command_allocator(allocator),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    ctx.close_command_list(list).unwrap();
    ctx.reset_command_allocator(allocator).unwrap();
    assert!(ctx.allocator_is_reset(allocator).unwrap());
}

#[test]
fn list_lifecycle_rejects_double_close_and_destroy_while_recording() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let allocator = ctx
        .create_command_allocator(device, CommandListType::Direct)
        .unwrap();
    let list = ctx
        .create_command_list(device, allocator, CommandListType::Direct)
        .unwrap();
    assert_eq!(
        ctx.destroy_command_list(list),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    ctx.close_command_list(list).unwrap();
    assert_eq!(
        ctx.close_command_list(list),
        Err(GraphicsError::CommandListAlreadyClosed)
    );
    let queue = ctx
        .create_command_queue(device, CommandListType::Direct)
        .unwrap();
    assert_eq!(
        ctx.execute_command_list(queue, list, &xenora_loader::memory::GuestMemory::new()),
        Err(GraphicsError::EmptyCommandList)
    );
    ctx.destroy_command_list(list).unwrap();
    ctx.destroy_command_allocator(allocator).unwrap();
    ctx.destroy_command_queue(queue).unwrap();
    ctx.destroy_device(device).unwrap();
}
