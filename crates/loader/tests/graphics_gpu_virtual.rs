// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded guest GPU virtual address reservations, mappings and translations.
//!
//! The address space is caller-chosen and neutral. These tests do not claim
//! the Xbox GPU page-table layout.

use xenora_loader::graphics::{
    GraphicsContext, GraphicsError, ResourceDesc, ResourceDimension, ResourceStates,
};

fn buffer(
    ctx: &mut GraphicsContext,
    device: xenora_loader::graphics::GraphicsHandle,
    size: u64,
) -> xenora_loader::graphics::GraphicsHandle {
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

#[test]
fn reservations_validate_alignment_bounds_and_overlap() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let base = 0x1_0000_0000u64;
    ctx.reserve_gpu_address(device, base, 0x2000).unwrap();

    assert_eq!(
        ctx.reserve_gpu_address(device, 0, 0x1000),
        Err(GraphicsError::InvalidGpuAddress)
    );
    assert_eq!(
        ctx.reserve_gpu_address(device, base + 2, 0x1000),
        Err(GraphicsError::InvalidGpuAddress)
    );
    assert_eq!(
        ctx.reserve_gpu_address(device, base, 0),
        Err(GraphicsError::InvalidGpuAddress)
    );
    assert_eq!(
        ctx.reserve_gpu_address(device, u64::MAX - 3, 0x1000),
        Err(GraphicsError::InvalidGpuAddress)
    );
    assert_eq!(
        ctx.reserve_gpu_address(device, base + 0x1000, 0x1000),
        Err(GraphicsError::GpuAddressConflict)
    );
    // A range that starts before the reservation but overlaps it is refused.
    assert_eq!(
        ctx.reserve_gpu_address(device, base - 0x1000, 0x2000),
        Err(GraphicsError::GpuAddressConflict)
    );
    // A non-overlapping neighbour is allowed.
    ctx.reserve_gpu_address(device, base + 0x2000, 0x1000)
        .unwrap();
}

#[test]
fn mapping_translates_within_one_reservation_and_owns_the_resource() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let other = ctx.create_device().unwrap();
    let resource = buffer(&mut ctx, device, 0x2000);
    let foreign = buffer(&mut ctx, other, 0x2000);
    let base = 0x2_0000_0000u64;

    ctx.reserve_gpu_address(device, base, 0x1000).unwrap();
    // A mapping needs an exact reservation and an in-range resource slice.
    assert_eq!(
        ctx.map_gpu_address(device, base + 0x1000, 0x1000, resource, 0),
        Err(GraphicsError::GpuAddressNotMapped)
    );
    assert_eq!(
        ctx.map_gpu_address(device, base, 0x1000, resource, 0x1800),
        Err(GraphicsError::InvalidGpuAddress)
    );
    assert_eq!(
        ctx.map_gpu_address(device, base, 0x1000, resource, 2),
        Err(GraphicsError::InvalidGpuAddress)
    );
    assert_eq!(
        ctx.map_gpu_address(device, base, 0x1000, foreign, 0),
        Err(GraphicsError::Unsupported(
            "mapped resource belongs to another device"
        ))
    );
    ctx.map_gpu_address(device, base, 0x1000, resource, 0x100)
        .unwrap();
    assert_eq!(
        ctx.map_gpu_address(device, base, 0x1000, resource, 0),
        Err(GraphicsError::GpuAddressConflict)
    );

    assert_eq!(
        ctx.translate_gpu_address(device, base + 0x124, 4),
        Ok((resource, 0x224))
    );
    assert_eq!(
        ctx.translate_gpu_address(device, base + 0x1000, 4),
        Err(GraphicsError::GpuAddressNotMapped)
    );
    // The range must fit in the mapped reservation.
    assert_eq!(
        ctx.translate_gpu_address(device, base + 0xffc, 8),
        Err(GraphicsError::GpuAddressNotMapped)
    );
    assert_eq!(
        ctx.translate_gpu_address(other, base + 0x124, 4),
        Err(GraphicsError::GpuAddressNotMapped)
    );

    // A mapped resource cannot be destroyed.
    assert_eq!(
        ctx.destroy_resource(resource),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    // A device with a live reservation cannot be destroyed.
    assert_eq!(
        ctx.destroy_device(device),
        Err(GraphicsError::ResourceLifetimeViolation)
    );
    // A mapped reservation cannot be released either.
    assert_eq!(
        ctx.release_gpu_address(device, base),
        Err(GraphicsError::ResourceLifetimeViolation)
    );

    ctx.unmap_gpu_address(device, base).unwrap();
    assert_eq!(
        ctx.translate_gpu_address(device, base, 4),
        Err(GraphicsError::GpuAddressNotMapped)
    );
    ctx.release_gpu_address(device, base).unwrap();
    ctx.destroy_resource(resource).unwrap();
    ctx.destroy_device(device).unwrap();
}

#[test]
fn unmapping_an_unmapped_range_and_releasing_an_unknown_range_are_errors() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    assert_eq!(
        ctx.unmap_gpu_address(device, 0x1000),
        Err(GraphicsError::GpuAddressNotMapped)
    );
    assert_eq!(
        ctx.release_gpu_address(device, 0x1000),
        Err(GraphicsError::GpuAddressNotMapped)
    );
    ctx.reserve_gpu_address(device, 0x1000, 0x1000).unwrap();
    assert_eq!(
        ctx.unmap_gpu_address(device, 0x1000),
        Err(GraphicsError::GpuAddressNotMapped)
    );
    ctx.release_gpu_address(device, 0x1000).unwrap();
    ctx.destroy_device(device).unwrap();
}
