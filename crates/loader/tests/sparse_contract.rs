// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic sparse/coherent contract tests derived from the XCL test-title
//! checks reported by ScarlettMac (checks 39-41; check 46 and 38 are
//! summarized below but have no public-API analogue here).
//!
//! Sources, all accessed 2026-12-11:
//! - ScarlettMac `docs/compatibility.md` "Xbox system checks": check 39
//!   "Sparse GPU memory — the GPU saw a stale value after a CPU write to a
//!   mapped buffer", check 40 "Coherent memory — reading back two values
//!   from the write-back buffer returned zeros", check 41 "Sparse uploads —
//!   the first ring-buffer upload returned different bytes than expected",
//!   check 46 "DirectStorage — the read did not signal the test's D3D12
//!   fence", check 35 passing after the split draw/readback fix.
//!   https://github.com/paveledits/ScarlettMac/blob/main/docs/compatibility.md
//! - ScarlettMac issues #10 (M4 Pro) and #12 (M5 Max), which quote the
//!   test-title's own failure strings for checks 38-41 and 46 verbatim
//!   (e.g. `submit 1 buf_a readback mismatch`, `CUSTOM+WRITE_BACK COPY_DEST
//!   Map(NULL) readback mismatch: 0x0 0x0`, `submit 0 head mismatch: got
//!   0x0, want 0xa5000000`), and issue #5 for the check-35 fence stall.
//! - The XCL test-title source ScarlettMac pins (`scripts/build.sh` pins
//!   utkarshxdev/xcl-mac at `d0d9889514e94195ebcdbf86e23a60f4f5756189`),
//!   `tests/testtitle/src/gpu.rs`: functions `sparse_buffer_heap_coherence`
//!   (check 39), `coherent_window_headroom` (check 40),
//!   `sparse_async_ring_upload_stress` (check 41) and `direct_storage`
//!   (check 46).
//!
//! Honesty note: these tests assert CURRENT Xenora behavior through its
//! public loader APIs. Where Xenora lacks the XCL contract shape, the test
//! asserts the explicit named rejection Xenora returns today and the
//! comment states the gap. Nothing here claims sparse/coherent heap
//! semantics that Xenora does not implement, and nothing is an Xbox
//! hardware result: ScarlettMac's results are M3/M4/M5 Mac runs under
//! CrossOver/D3DMetal, recorded here only as the contract Xenora is
//! measured against. When a feature lands, update the named assertion in
//! the same change that implements it.

use std::time::Duration;

use xenora_loader::graphics::frame::{FrameError, HeapType};
use xenora_loader::graphics::{
    CommandListType, GraphicsContext, GraphicsError, GraphicsHandle, ResourceDesc,
    ResourceDimension, ResourceStates,
};
use xenora_loader::memory::GuestMemory;

fn buffer_desc(size: u64) -> ResourceDesc {
    ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width: size,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    }
}

fn committed(
    ctx: &mut GraphicsContext,
    device: GraphicsHandle,
    size: u64,
    state: ResourceStates,
    guest_addr: Option<u64>,
) -> Result<GraphicsHandle, GraphicsError> {
    ctx.create_committed_resource(device, buffer_desc(size), state, guest_addr)
}

/// Check 39 (XCL `sparse_buffer_heap_coherence`): a 0x40000-byte DEFAULT
/// heap, `buf_a` placed at offset 0 and `buf_b` placed at the sub-64 KiB
/// aliased offset +0x200, a persistent `Map` whose pointer equals
/// `buf_a`'s GPU virtual address, CPU writes through that pointer
/// (0x11223344 at +0, 0xCAFE_BABE at +0x200) reaching a GPU copy on
/// submit 1, a mutation through the same pointer without re-mapping
/// reaching submit 2, and an explicit `Map(Some(range))` readback on
/// submit 3.
///
/// Xenora gap: there is no public `CreateHeap`/`CreatePlacedResource`
/// buffer model. The closest public surface (`reserve_gpu_address` /
/// `map_gpu_address`, documented in `graphics/resources.rs` as an
/// explicitly neutral model) maps exactly one resource into an exact
/// reservation, so a second placed map at an aliased interior offset is
/// a named rejection today, and the aliased offset translates only to
/// the first resource. This test pins that rejection; it does not claim
/// Map coherence.
#[test]
fn check39_placed_alias_second_map_in_one_reservation_is_named_rejection() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let buf_a = committed(
        &mut ctx,
        device,
        0x4_0000,
        ResourceStates::COMMON,
        None,
    )
    .unwrap();
    let buf_b = committed(
        &mut ctx,
        device,
        0x1000,
        ResourceStates::COMMON,
        None,
    )
    .unwrap();

    let base = 0x3_0000_0000u64;
    ctx.reserve_gpu_address(device, base, 0x4_0000).unwrap();
    ctx.map_gpu_address(device, base, 0x4_0000, buf_a, 0)
        .unwrap();

    // The check-39 shape: a second resource placed at base+0x200 inside
    // the same heap range. Xenora has no reservation starting there, so
    // the exact-match model rejects it by name instead of aliasing.
    assert_eq!(
        ctx.map_gpu_address(device, base + 0x200, 0x1000, buf_b, 0),
        Err(GraphicsError::GpuAddressNotMapped)
    );
    // Re-mapping the whole reservation again conflicts: one
    // reservation owns one mapped resource.
    assert_eq!(
        ctx.map_gpu_address(device, base, 0x4_0000, buf_a, 0),
        Err(GraphicsError::GpuAddressConflict)
    );
    // The aliased offset therefore resolves to buf_a alone; there is no
    // buf_b view of the same bytes through this API.
    assert_eq!(
        ctx.translate_gpu_address(device, base + 0x200, 4),
        Ok((buf_a, 0x200))
    );
}

/// Check 39, second facet: Xenora's ordinary committed-resource path
/// accepts two guest-backed buffers at overlapping guest addresses
/// (creation only overlap-checks against native MSAA placements), but
/// each gets an independent zero-initialized shadow and creation does
/// not bind the shadow to the guest pages. CPU writes to the guest
/// address are therefore not visible through `resource_bytes` at
/// creation — the stale-value failure ScarlettMac reports for check 39
/// (`A persistent Map mutation did not reach the GPU (0x11223344)`,
/// issue #10). Pinning the zero shadows keeps that gap explicit.
#[test]
fn check39_committed_guest_backed_aliases_have_independent_zero_shadows() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let base = 0x7000_0000u64;
    let buf_a = committed(
        &mut ctx,
        device,
        0x4_0000,
        ResourceStates::COMMON,
        Some(base),
    )
    .unwrap();
    let buf_b = committed(
        &mut ctx,
        device,
        0x1000,
        ResourceStates::COMMON,
        Some(base + 0x200),
    )
    .unwrap();

    assert_ne!(buf_a, buf_b);
    let a = ctx.resource_bytes(buf_a).unwrap();
    assert_eq!(a.len(), 0x4_0000);
    assert!(
        a.iter().all(|&b| b == 0),
        "buf_a shadow is not guest-page-bound at creation"
    );
    let b = ctx.resource_bytes(buf_b).unwrap();
    assert_eq!(b.len(), 0x1000);
    assert!(b.iter().all(|&x| x == 0));
}

/// Check 40 (XCL `coherent_window_headroom`): a `CUSTOM + WRITE_BACK`
/// committed buffer and heap must not land in the coherent window;
/// a placed `GENERIC_READ` source receives 0x5EED_CAFE / 0x1234_5678
/// through `Map`, copies to a placed `COPY_DEST` buffer in the same
/// heap and to an oversized (65 MiB) READBACK buffer, and
/// `Map(0, NULL, ..)` on both destinations reads both words back
/// automatically.
///
/// Xenora gap: `HeapType::from_d3d12` has no CUSTOM variant at all
/// (D3D12_HEAP_TYPE_CUSTOM is 4), so the CUSTOM+WRITE_BACK shape is
/// unrepresentable through the public frame API today — even though
/// the guest-service `GetCustomHeapProperties` reports CUSTOM(4) /
/// WRITE_BACK properties (`services/d3d12_device/alloc.rs`). A
/// default-heap frame buffer is likewise unmappable. The READBACK
/// control below shows ordinary mapped readback storage *is* coherent
/// through guest pages, so the missing piece is specifically the
/// CUSTOM heap type, not mapped buffers in general.
#[test]
fn check40_custom_write_back_unrepresentable_readback_control_coherent() {
    assert_eq!(HeapType::from_d3d12(1), Some(HeapType::Default));
    assert_eq!(HeapType::from_d3d12(2), Some(HeapType::Upload));
    assert_eq!(HeapType::from_d3d12(3), Some(HeapType::Readback));
    // D3D12_HEAP_TYPE_CUSTOM = 4 and D3D12_HEAP_TYPE_UNKNOWN = 0.
    assert_eq!(HeapType::from_d3d12(4), None);
    assert_eq!(HeapType::from_d3d12(0), None);

    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let mut memory = GuestMemory::new();

    let readback = ctx
        .frame_create_buffer(device, HeapType::Readback, 0x1000, &mut memory)
        .unwrap();
    let addr = ctx.frame_map(readback).unwrap();
    let words = [0x5EED_CAFE_u32, 0x1234_5678_u32];
    let mut bytes = Vec::new();
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    memory.write_bytes(addr, &bytes).unwrap();
    let mut back = [0u8; 8];
    memory.read_bytes(addr, &mut back).unwrap();
    assert_eq!(back.as_slice(), bytes.as_slice());

    // The frame analogue of a placed source in a non-mappable heap:
    // a default buffer cannot be Map'd at all.
    let default = ctx
        .frame_create_buffer(device, HeapType::Default, 0x1000, &mut memory)
        .unwrap();
    assert_eq!(
        ctx.frame_map(default),
        Err(FrameError::Invalid(
            "only upload and readback buffers map"
        ))
    );
}

/// Check 40, destination facet: the XCL destination is a `COPY_DEST`
/// buffer in the CUSTOM heap whose contents are read back with
/// `Map(0, NULL, ..)`. Through Xenora's public recorded-copy API, a
/// guest-backed destination is refused by name ("copy into a
/// guest-backed buffer"); the live guest placement path uses a
/// separate crate-internal recording variant that integration tests
/// cannot reach. Pin the named rejection so the gap stays visible
/// instead of silently dropping the copy.
#[test]
fn check40_guest_backed_copy_dest_recorded_copy_is_named_rejection() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let allocator = ctx
        .create_command_allocator(device, CommandListType::Direct)
        .unwrap();
    let list = ctx
        .create_command_list(device, allocator, CommandListType::Direct)
        .unwrap();
    let src = committed(
        &mut ctx,
        device,
        0x1000,
        ResourceStates::COPY_SOURCE,
        None,
    )
    .unwrap();
    let dst = committed(
        &mut ctx,
        device,
        0x1000,
        ResourceStates::COPY_DEST,
        Some(0x7100_0000),
    )
    .unwrap();

    assert_eq!(
        ctx.cmd_copy_buffer_region(list, dst, 0, src, 0, 16),
        Err(GraphicsError::Unsupported(
            "copy into a guest-backed buffer"
        ))
    );
}

/// Check 41 (XCL `sparse_async_ring_upload_stress`): 80 MiB uploaded
/// as disjoint 4 MiB slices across 20 back-to-back submits with no CPU
/// waits between submits, wrapping a 64 MiB staging ring and 16 upload
/// slots; each submit's head word is `0xA500_0000 | s` and its tail
/// word is that tag XOR the last word offset, verified after one final
/// fence wait; then a reused tile must read back zeroed where the new
/// buffer did not write.
///
/// Xenora gap: there is no staging-ring or upload-slot API, and the
/// frame async path caps pending submissions
/// (`MAX_PENDING_SUBMISSIONS = 8`; `frame_execute_async` polls once and
/// then fails with `OutOfMemory("pending submissions")`). The test
/// below is only the small synchronous fence-ordering analogue that
/// Xenora's public classic queue path does support: sequential submits
/// signal strictly increasing fence values and each wait completes.
/// It makes no ring-wrap, reused-tile, or 80 MiB claim.
#[test]
fn check41_sequential_submits_signal_fence_in_order() {
    let mut ctx = GraphicsContext::new();
    let device = ctx.create_device().unwrap();
    let queue = ctx
        .create_command_queue(device, CommandListType::Direct)
        .unwrap();
    let fence = ctx.create_fence(device, 0).unwrap();
    let memory = GuestMemory::new();

    for value in 1..=4u64 {
        let allocator = ctx
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = ctx
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        ctx.close_command_list(list).unwrap();
        let outcome = ctx.execute_command_list(queue, list, &memory).unwrap();
        assert_eq!(outcome.draw_count, 0);
        ctx.queue_signal(queue, fence, value).unwrap();
        ctx.wait_for_fence(fence, value, Duration::from_secs(1))
            .unwrap();
        assert_eq!(ctx.fence_completed_value(fence).unwrap(), value);
    }
}
