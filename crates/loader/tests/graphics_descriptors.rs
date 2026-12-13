// SPDX-License-Identifier: GPL-3.0-or-later

//! Descriptor heap copies, handle arithmetic and execution-time
//! invalidation for rewritten shader resource views.
//!
//! The tests use independently authored guest buffers and textures. They do
//! not execute a commercial binary and make no Xbox device-ABI claim.

use xenora_loader::graphics::{
    CommandListType, DXGI_FORMAT_R8G8B8A8_UNORM, DescriptorRange, DescriptorRangeType,
    GraphicsContext, GraphicsError, GraphicsHandle, ResourceDesc, ResourceDimension,
    ResourceStates, RootParameter, RootSignatureDesc, SamplerDesc, ShaderResourceViewDesc,
    ShaderVisibility, SrvDimension,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

const CBV_SRV_UAV: u32 = 0;
const SAMPLER: u32 = 1;
const VB_ADDRESS: u64 = 0x20_000;
const TEX_A_ADDRESS: u64 = 0x30_000;
const TEX_B_ADDRESS: u64 = 0x31_000;
const STRIDE: usize = 32;

fn srv_desc() -> ShaderResourceViewDesc {
    ShaderResourceViewDesc {
        format: DXGI_FORMAT_R8G8B8A8_UNORM,
        view_dimension: SrvDimension::Texture2D,
        most_detailed_mip: 0,
        mip_levels: 1,
    }
}

fn root_signature_desc() -> RootSignatureDesc {
    let table = |range_type| RootParameter::DescriptorTable {
        ranges: vec![DescriptorRange {
            range_type,
            num_descriptors: 1,
            base_shader_register: 0,
            register_space: 0,
            offset_in_descriptors_from_table_start: 0,
        }],
        visibility: ShaderVisibility::Pixel,
    };
    RootSignatureDesc {
        parameters: vec![
            table(DescriptorRangeType::Srv),
            table(DescriptorRangeType::Sampler),
        ],
        static_sampler_count: 0,
    }
}

fn vertex_bytes() -> Vec<u8> {
    // A full-target triangle in clip space; every vertex samples the centre
    // of the bound texture so the test checks descriptor identity, not
    // interpolation.
    let vertices: [[f32; 8]; 3] = [
        [-1.0, 1.0, 0.0, 1.0, 0.5, 0.5, 0.0, 0.0],
        [3.0, 1.0, 0.0, 1.0, 0.5, 0.5, 0.0, 0.0],
        [-1.0, -3.0, 0.0, 1.0, 0.5, 0.5, 0.0, 0.0],
    ];
    vertices
        .as_flattened()
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

struct Rig {
    ctx: GraphicsContext,
    memory: GuestMemory,
    device: GraphicsHandle,
    queue: GraphicsHandle,
    _allocator: GraphicsHandle,
    list: GraphicsHandle,
    vertex_buffer: GraphicsHandle,
    srv_heap: GraphicsHandle,
    sampler_heap: GraphicsHandle,
    root_signature: GraphicsHandle,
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
    let vertex_buffer = ctx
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
            Some(VB_ADDRESS),
        )
        .unwrap();
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            VB_ADDRESS,
            0x1000,
            MemoryPermissions::READ_ONLY,
            &vertex_bytes(),
        )
        .unwrap();
    let red = [255u8, 0, 0, 255].repeat(4);
    let green = [0u8, 255, 0, 255].repeat(4);
    memory
        .map_region_with_data(TEX_A_ADDRESS, 0x1000, MemoryPermissions::READ_ONLY, &red)
        .unwrap();
    memory
        .map_region_with_data(TEX_B_ADDRESS, 0x1000, MemoryPermissions::READ_ONLY, &green)
        .unwrap();
    let srv_heap = ctx
        .create_descriptor_heap(device, CBV_SRV_UAV, 2, true)
        .unwrap();
    let start = ctx.cpu_descriptor_handle_for_heap_start(srv_heap).unwrap();
    for slot in 0..2u32 {
        let address = if slot == 0 {
            TEX_A_ADDRESS
        } else {
            TEX_B_ADDRESS
        };
        let texture = ctx
            .create_committed_texture2d(
                device,
                2,
                2,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                ResourceStates::COMMON,
                Some(address),
            )
            .unwrap();
        ctx.create_shader_resource_view(texture, &srv_desc(), start.offset(slot).unwrap())
            .unwrap();
    }
    let sampler_heap = ctx
        .create_descriptor_heap(device, SAMPLER, 1, true)
        .unwrap();
    let sampler_start = ctx
        .cpu_descriptor_handle_for_heap_start(sampler_heap)
        .unwrap();
    ctx.create_sampler(&SamplerDesc::point_clamp(), sampler_start)
        .unwrap();
    let root_signature = ctx
        .create_root_signature(device, &root_signature_desc())
        .unwrap();
    Rig {
        ctx,
        memory,
        device,
        queue,
        _allocator: allocator,
        list,
        vertex_buffer,
        srv_heap,
        sampler_heap,
        root_signature,
    }
}

fn record(rig: &mut Rig) -> Result<(), GraphicsError> {
    let ctx = &mut rig.ctx;
    ctx.cmd_set_viewport(rig.list, 2, 2)?;
    ctx.cmd_set_vertex_buffer(rig.list, rig.vertex_buffer, 0, STRIDE)?;
    ctx.cmd_set_descriptor_heaps(rig.list, &[rig.srv_heap, rig.sampler_heap])?;
    ctx.cmd_set_graphics_root_signature(rig.list, rig.root_signature)?;
    let srv = ctx
        .gpu_descriptor_handle_for_heap_start(rig.srv_heap)?
        .offset(0)
        .unwrap();
    let sampler = ctx
        .gpu_descriptor_handle_for_heap_start(rig.sampler_heap)?
        .offset(0)
        .unwrap();
    ctx.cmd_set_graphics_root_descriptor_table(rig.list, 0, srv)?;
    ctx.cmd_set_graphics_root_descriptor_table(rig.list, 1, sampler)?;
    ctx.cmd_draw_instanced(rig.list, 3, 1, 0, 0)?;
    Ok(())
}

#[test]
fn descriptor_handles_use_the_documented_increment_and_stay_inside_the_heap() {
    let mut ctx = GraphicsContext::new();
    for heap_type in [CBV_SRV_UAV, SAMPLER] {
        assert_eq!(ctx.descriptor_handle_increment_size(heap_type).unwrap(), 32);
    }
    assert!(ctx.descriptor_handle_increment_size(2).is_err());
    assert!(ctx.descriptor_handle_increment_size(3).is_err());

    let device = ctx.create_device().unwrap();
    let heap = ctx
        .create_descriptor_heap(device, CBV_SRV_UAV, 3, true)
        .unwrap();
    let cpu = ctx.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    let gpu = ctx.gpu_descriptor_handle_for_heap_start(heap).unwrap();
    assert_eq!(cpu.offset(0), Some(cpu));
    assert_eq!(cpu.offset(2).unwrap().0 - cpu.0, 64);
    assert_eq!(gpu.offset(2).unwrap().0 - gpu.0, 64);
    assert_ne!(cpu.0, gpu.0);
    // The synthetic handles reserve the 32-bit offset field, so an offset
    // that would leave it is refused rather than carrying into the heap ID.
    let near_end = xenora_loader::graphics::CpuDescriptorHandle(
        ((u64::from(heap.id)) << 32) | (u64::from(u32::MAX) - 31),
    );
    assert!(near_end.offset(2).is_none());
}

#[test]
fn copy_descriptors_validates_bounds_types_and_advances_the_revision() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let srvs = ctx
        .create_descriptor_heap(device, CBV_SRV_UAV, 4, true)
        .unwrap();
    let samplers = ctx
        .create_descriptor_heap(device, SAMPLER, 4, true)
        .unwrap();
    let start = ctx.cpu_descriptor_handle_for_heap_start(srvs).unwrap();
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
    ctx.create_shader_resource_view(texture, &srv_desc(), start)
        .unwrap();
    let after_write = ctx.descriptor_heap_revision(srvs).unwrap();
    assert_eq!(after_write, 1);

    ctx.copy_descriptors_simple(srvs, 1, 0, 1).unwrap();
    assert_eq!(ctx.descriptor_heap_revision(srvs).unwrap(), 2);
    ctx.copy_descriptors(srvs, 2, srvs, 0, 2).unwrap();
    assert_eq!(ctx.descriptor_heap_revision(srvs).unwrap(), 3);
    // A zero-length copy succeeds and does not change the revision.
    ctx.copy_descriptors_simple(srvs, 3, 0, 0).unwrap();
    assert_eq!(ctx.descriptor_heap_revision(srvs).unwrap(), 3);

    assert_eq!(
        ctx.copy_descriptors_simple(srvs, 3, 0, 2),
        Err(GraphicsError::InvalidDescriptor)
    );
    assert_eq!(
        ctx.copy_descriptors(srvs, 0, samplers, 0, 1),
        Err(GraphicsError::InvalidDescriptor)
    );
    assert_eq!(
        ctx.copy_descriptors_simple(srvs, 0, 4, 1),
        Err(GraphicsError::InvalidDescriptor)
    );
}

#[test]
fn a_descriptor_copied_after_recording_is_the_one_the_draw_uses() {
    let mut rig = rig();
    let rig = &mut rig;
    record(rig).expect("record textured draw");
    // The table now names heap slot 0, which held the red texture when the
    // command list was recorded. Overwrite it through CopyDescriptors before
    // execution, exactly as a guest refreshing a descriptor would.
    rig.ctx
        .copy_descriptors_simple(rig.srv_heap, 0, 1, 1)
        .expect("copy green SRV over the bound slot");
    assert_eq!(rig.ctx.descriptor_heap_revision(rig.srv_heap).unwrap(), 3);
    rig.ctx.close_command_list(rig.list).expect("close");
    let outcome = rig
        .ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .expect("execute");
    assert_eq!(outcome.width, 2);
    assert_eq!(outcome.height, 2);
    assert_eq!(outcome.pixels, [0u8, 255, 0, 255].repeat(4));
}

#[test]
fn rewriting_the_srv_slot_after_recording_is_observed_at_execution() {
    let mut rig = rig();
    let rig = &mut rig;
    record(rig).expect("record textured draw");
    let start = rig
        .ctx
        .cpu_descriptor_handle_for_heap_start(rig.srv_heap)
        .unwrap();
    let green = 0x31_000u64;
    let texture = rig
        .ctx
        .create_committed_texture2d(
            rig.device,
            2,
            2,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            ResourceStates::COMMON,
            Some(green),
        )
        .unwrap();
    rig.ctx
        .create_shader_resource_view(texture, &srv_desc(), start)
        .unwrap();
    rig.ctx.close_command_list(rig.list).expect("close");
    let outcome = rig
        .ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .expect("execute");
    assert_eq!(outcome.pixels, [0u8, 255, 0, 255].repeat(4));
}

#[test]
fn null_srv_copied_after_recording_reads_zero_without_a_resource() {
    let mut rig = rig();
    record(&mut rig).expect("record textured draw");
    let start = rig
        .ctx
        .cpu_descriptor_handle_for_heap_start(rig.srv_heap)
        .unwrap();
    rig.ctx
        .create_null_shader_resource_view(
            SrvDimension::Texture2D,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            start.offset(1).unwrap(),
        )
        .unwrap();
    rig.ctx
        .copy_descriptors_simple(rig.srv_heap, 0, 1, 1)
        .unwrap();
    rig.ctx.close_command_list(rig.list).unwrap();
    let outcome = rig
        .ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!(outcome.pixels, [0u8, 0, 0, 0].repeat(4));
}

#[test]
fn null_srv_of_incompatible_dimension_is_rejected_at_execution() {
    let mut rig = rig();
    record(&mut rig).expect("record textured draw");
    let start = rig
        .ctx
        .cpu_descriptor_handle_for_heap_start(rig.srv_heap)
        .unwrap();
    // Descriptor creation accepts every documented dimension. Binding it to
    // the executing Texture2D.Sample contract must fail instead.
    rig.ctx
        .create_null_shader_resource_view(
            SrvDimension::Texture2DArray,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            start.offset(1).unwrap(),
        )
        .unwrap();
    rig.ctx
        .copy_descriptors_simple(rig.srv_heap, 0, 1, 1)
        .unwrap();
    rig.ctx.close_command_list(rig.list).unwrap();
    let error = rig
        .ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap_err();
    assert!(
        matches!(error, GraphicsError::Unsupported(_)),
        "expected an explicit unsupported binding error, got {error:?}"
    );
}

#[test]
fn null_srv_of_integer_format_is_rejected_at_execution() {
    let mut rig = rig();
    record(&mut rig).expect("record textured draw");
    let start = rig
        .ctx
        .cpu_descriptor_handle_for_heap_start(rig.srv_heap)
        .unwrap();
    // R32_UINT is a valid null descriptor, but an integer view is not
    // interchangeable with the float sample contract the shader executes.
    rig.ctx
        .create_null_shader_resource_view(SrvDimension::Texture2D, 42, start.offset(1).unwrap())
        .unwrap();
    rig.ctx
        .copy_descriptors_simple(rig.srv_heap, 0, 1, 1)
        .unwrap();
    rig.ctx.close_command_list(rig.list).unwrap();
    let error = rig
        .ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap_err();
    assert!(
        matches!(error, GraphicsError::Unsupported(_)),
        "expected an explicit unsupported binding error, got {error:?}"
    );
}

/// A descriptor materialised from one heap into another keeps its
/// identity: the draw bound to the destination heap's slot samples the
/// source heap's texture, not the destination slot's previous (or empty)
/// contents.
#[test]
fn descriptor_copied_across_heaps_keeps_its_identity_at_the_draw() {
    let mut rig = rig();
    let staging = rig
        .ctx
        .create_descriptor_heap(rig.device, CBV_SRV_UAV, 1, true)
        .unwrap();
    let staging_start = rig
        .ctx
        .cpu_descriptor_handle_for_heap_start(staging)
        .unwrap();
    let green_texture = rig
        .ctx
        .create_committed_texture2d(
            rig.device,
            2,
            2,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            ResourceStates::COMMON,
            Some(TEX_B_ADDRESS),
        )
        .unwrap();
    rig.ctx
        .create_shader_resource_view(green_texture, &srv_desc(), staging_start)
        .unwrap();
    rig.ctx
        .copy_descriptors_multi(&[(rig.srv_heap, 0, staging, 0)])
        .unwrap();
    record(&mut rig).expect("record textured draw");
    rig.ctx.close_command_list(rig.list).unwrap();
    let outcome = rig
        .ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    assert_eq!(outcome.pixels, [0u8, 255, 0, 255].repeat(4));
}

/// An overlapping batch observes the pre-copy snapshot: swapping two
/// slots through one batch leaves each destination with the other's
/// original descriptor, never with a partially overwritten copy.
#[test]
fn overlapping_multi_copy_observes_the_pre_copy_snapshot() {
    let mut rig = rig();
    record(&mut rig).expect("record textured draw");
    rig.ctx
        .copy_descriptors_multi(&[
            (rig.srv_heap, 1, rig.srv_heap, 0),
            (rig.srv_heap, 0, rig.srv_heap, 1),
        ])
        .unwrap();
    rig.ctx.close_command_list(rig.list).unwrap();
    let outcome = rig
        .ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    // Slot 0 must hold the green descriptor that slot 1 held before the
    // batch; a sequential copy would have overwritten it with red first.
    assert_eq!(outcome.pixels, [0u8, 255, 0, 255].repeat(4));
}

/// Heap kinds never mix: a sampler record cannot be materialised into a
/// view heap, and a batch containing such a pair writes nothing at all,
/// including its valid pairs.
#[test]
fn multi_copy_rejects_mixed_kinds_and_writes_nothing() {
    let mut rig = rig();
    assert_eq!(
        rig.ctx
            .copy_descriptors_multi(&[(rig.srv_heap, 0, rig.sampler_heap, 0)]),
        Err(GraphicsError::InvalidDescriptor)
    );
    assert_eq!(
        rig.ctx.copy_descriptors_multi(&[
            (rig.srv_heap, 0, rig.srv_heap, 1),
            (rig.srv_heap, 0, rig.sampler_heap, 0),
        ]),
        Err(GraphicsError::InvalidDescriptor)
    );
    record(&mut rig).expect("record textured draw");
    rig.ctx.close_command_list(rig.list).unwrap();
    let outcome = rig
        .ctx
        .execute_command_list(rig.queue, rig.list, &rig.memory)
        .unwrap();
    // Slot 0 still holds the original red view: neither rejected batch
    // wrote the green view over it.
    assert_eq!(outcome.pixels, [255u8, 0, 0, 255].repeat(4));
}

/// One batch advances a touched destination heap's revision exactly
/// once, however many pairs it writes there.
#[test]
fn multi_copy_advances_the_destination_revision_once() {
    let mut rig = rig();
    let before = rig.ctx.descriptor_heap_revision(rig.srv_heap).unwrap();
    rig.ctx
        .copy_descriptors_multi(&[
            (rig.srv_heap, 0, rig.srv_heap, 1),
            (rig.srv_heap, 1, rig.srv_heap, 0),
        ])
        .unwrap();
    assert_eq!(
        rig.ctx.descriptor_heap_revision(rig.srv_heap).unwrap(),
        before + 1
    );
    // An empty batch is a no-op and does not advance any revision.
    rig.ctx.copy_descriptors_multi(&[]).unwrap();
    assert_eq!(
        rig.ctx.descriptor_heap_revision(rig.srv_heap).unwrap(),
        before + 1
    );
}
