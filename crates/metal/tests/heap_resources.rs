// SPDX-License-Identifier: GPL-3.0-or-later

//! GPU tests for heap-backed resident Metal buffers and textures (#2035).

use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTextureDescriptor, MTLTextureUsage,
};
use xenora_metal::{
    GuestGpuAddress, HeapArena, HeapConfig, HeapKind, HeapStorageKind, MAX_HEAP_BYTES,
    MemoryContract, MetalError, MetalRgba8TextureDesc, NativeCompute, Rgba8MipLevel,
};

const MIX_KERNEL: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void resident_mix(device const uint *input [[buffer(0)]],
                         device uint *output [[buffer(1)]],
                         uint id [[thread_position_in_grid]]) {
    output[id] = (input[id] ^ 0xa5a55a5au) + (id * 17u + 3u);
}
";

fn context() -> NativeCompute {
    NativeCompute::new().expect("native Metal device and queue")
}

fn native<T>(result: Result<T, MetalError>) -> T {
    result.unwrap_or_else(|error| {
        if error.is_capability_unavailable() {
            panic!("CAPABILITY UNAVAILABLE on this device, not an implementation failure: {error}");
        }
        panic!("IMPLEMENTATION FAILURE: {error}");
    })
}

#[test]
fn refuses_sparse_automatic_invalid_storage_bounds_and_console_abis() {
    let compute = context();

    for config in [
        HeapConfig {
            size_bytes: 64 * 1024,
            kind: HeapKind::Sparse,
            storage: HeapStorageKind::Shared,
            contract: MemoryContract::NativeMetal,
        },
        HeapConfig {
            size_bytes: 64 * 1024,
            kind: HeapKind::Automatic,
            storage: HeapStorageKind::Shared,
            contract: MemoryContract::NativeMetal,
        },
        HeapConfig {
            size_bytes: 64 * 1024,
            kind: HeapKind::Placement,
            storage: HeapStorageKind::Managed,
            contract: MemoryContract::NativeMetal,
        },
        HeapConfig {
            size_bytes: 64 * 1024,
            kind: HeapKind::Placement,
            storage: HeapStorageKind::Memoryless,
            contract: MemoryContract::NativeMetal,
        },
        HeapConfig {
            size_bytes: 64 * 1024,
            kind: HeapKind::Placement,
            storage: HeapStorageKind::Shared,
            contract: MemoryContract::ConsoleContiguous,
        },
        HeapConfig::native_shared(0),
        HeapConfig::native_shared(MAX_HEAP_BYTES + 4096),
    ] {
        assert!(
            HeapArena::new(&compute, config).is_err(),
            "expected explicit refusal for {config:?}"
        );
    }
}

#[test]
fn placement_buffers_execute_through_residency_set_and_reuse_freed_space() {
    let compute = context();
    let arena = native(HeapArena::new(
        &compute,
        HeapConfig::native_shared(64 * 1024),
    ));
    let initial = arena.stats();
    assert!(initial.capacity_bytes >= 64 * 1024);
    assert_eq!(initial.used_bytes, 0);
    assert_eq!(initial.active_allocations, 0);
    assert!(initial.residency_allocated_size > 0);

    // Invalid guest virtual addresses (zero, unaligned, overflow, overlap) are rejected.
    assert!(arena.allocate_buffer(GuestGpuAddress(0), 64).is_err());
    assert!(arena.allocate_buffer(GuestGpuAddress(0x1002), 64).is_err());
    assert!(
        arena
            .allocate_buffer(GuestGpuAddress(u64::MAX - 3), 64)
            .is_err()
    );

    let mut input = native(arena.allocate_buffer(GuestGpuAddress(0x1_0000_0000), 256));
    let output = native(arena.allocate_buffer(GuestGpuAddress(0x1_0000_1000), 256));
    assert!(input.heap_offset() + input.aligned_size() <= output.heap_offset());

    // Overlapping guest virtual ranges must be refused even inside one heap.
    assert!(
        arena
            .allocate_buffer(GuestGpuAddress(0x1_0000_0080), 64)
            .is_err()
    );

    let input_words: Vec<u32> = (0_u32..64)
        .map(|i| i.wrapping_mul(0x0101_0101) ^ 7)
        .collect();
    native(input.write_words(&input_words));

    native(arena.run_compute_resident(
        &compute,
        MIX_KERNEL,
        "resident_mix",
        input.id(),
        output.id(),
        input_words.len(),
    ));

    let actual = native(output.read_words(input_words.len()));
    let expected: Vec<u32> = input_words
        .iter()
        .enumerate()
        .map(|(i, &w)| (w ^ 0xa5a5_5a5a).wrapping_add((i as u32) * 17 + 3))
        .collect();
    assert_eq!(actual, expected);

    // Aliasing the same live handle for input and output is refused.
    assert!(
        arena
            .run_compute_resident(
                &compute,
                MIX_KERNEL,
                "resident_mix",
                input.id(),
                input.id(),
                input_words.len(),
            )
            .is_err()
    );

    let released_id = input.id();
    let released_offset = input.heap_offset();
    let released_addr = input.guest_address();
    drop(input);

    // Use-after-release through the stale handle must fail explicitly.
    assert_eq!(
        arena
            .guest_address_of(released_id)
            .expect_err("use-after-release")
            .operation,
        "use-after-release"
    );
    assert_eq!(
        arena
            .run_compute_resident(
                &compute,
                MIX_KERNEL,
                "resident_mix",
                released_id,
                output.id(),
                input_words.len(),
            )
            .expect_err("compute with released buffer")
            .operation,
        "use-after-release"
    );

    // Reusing the same guest address and heap interval after drop must succeed.
    let reused = native(arena.allocate_buffer(released_addr, 256));
    assert_eq!(reused.heap_offset(), released_offset);

    drop(reused);
    drop(output);
    let after = arena.stats();
    assert_eq!(after.used_bytes, 0);
    assert_eq!(after.active_allocations, 0);
    assert_eq!(after.free_range_count, 1);
    assert_eq!(after.available_bytes, after.capacity_bytes);
}

#[test]
fn heap_exhaustion_is_explicit_and_placement_textures_roundtrip_under_residency() {
    let compute = context();
    let arena = native(HeapArena::new(
        &compute,
        HeapConfig::native_shared(64 * 1024),
    ));
    let capacity = arena.stats().capacity_bytes;

    // Asking for more than the heap capacity fails cleanly without mutating accounting.
    assert_eq!(
        arena
            .allocate_buffer(GuestGpuAddress(0x2_0000_0000), capacity + 4096)
            .err()
            .expect("oversized allocation")
            .operation,
        "heap exhausted"
    );
    assert_eq!(arena.stats().used_bytes, 0);

    let prefix = native(arena.allocate_buffer(GuestGpuAddress(0x2_0000_0000), 4));
    // Query the device independently for the descriptor used in this test.
    // SAFETY: the texture has nonzero dimensions and one level.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            4,
            4,
            false,
        )
    };
    descriptor.setStorageMode(MTLStorageMode::Shared);
    descriptor.setUsage(MTLTextureUsage::ShaderRead);
    let required = compute
        .device()
        .heapTextureSizeAndAlignWithDescriptor(&descriptor);
    let desc = MetalRgba8TextureDesc::new(4, 4, 1).expect("4x4 RGBA8 descriptor");
    let mut texture = native(arena.allocate_rgba8_texture(GuestGpuAddress(0x3_0000_0000), desc));
    assert!(texture.heap_offset() >= prefix.heap_offset() + prefix.aligned_size());
    assert!(required.align.is_power_of_two());
    assert!(texture.heap_offset().is_multiple_of(required.align));
    assert_eq!(texture.aligned_size(), required.size);
    drop(prefix);

    let mut pixels = Vec::with_capacity(16 * 4);
    for idx in 0_u8..16 {
        pixels.extend_from_slice(&[idx * 15, 255 - idx * 10, idx * 7 + 3, 255]);
    }
    let mip = Rgba8MipLevel::new_packed(0, 4, 4, &pixels);
    native(texture.upload_mip(&mip));

    let readback = native(texture.read_level_zero_rgba8(&compute, &arena));
    assert_eq!(readback, pixels);

    let tex_id = texture.id();
    drop(texture);
    assert_eq!(
        arena
            .guest_address_of(tex_id)
            .expect_err("use-after-release texture")
            .operation,
        "use-after-release"
    );
    assert_eq!(arena.stats().active_allocations, 0);
    assert_eq!(arena.stats().used_bytes, 0);
}

#[test]
fn private_placement_heap_refuses_direct_cpu_reads_and_writes() {
    let compute = context();
    let arena = native(HeapArena::new(
        &compute,
        HeapConfig::native_private(64 * 1024),
    ));
    let mut priv_buf = native(arena.allocate_buffer(GuestGpuAddress(0x4_0000_0000), 64));
    assert!(priv_buf.write_words(&[1, 2, 3, 4]).is_err());
    assert!(priv_buf.read_words(4).is_err());
    priv_buf.release();
    assert_eq!(arena.stats().used_bytes, 0);
}

#[test]
fn guest_range_covers_each_mip_but_not_metal_placement_padding() {
    let compute = context();
    let arena = native(HeapArena::new(
        &compute,
        HeapConfig::native_shared(64 * 1024),
    ));
    let desc = MetalRgba8TextureDesc::new(5, 3, 3).unwrap();
    // Tightly packed guest levels: 5x3, 2x1, 1x1 = 60 + 8 + 4 bytes.
    let base = 0x5000;
    let texture = native(arena.allocate_rgba8_texture(GuestGpuAddress(base), desc));
    let after_texture = arena.stats();
    for offset in [60, 64, 68] {
        let error = arena
            .allocate_buffer(GuestGpuAddress(base + offset), 4)
            .err()
            .expect("live mip texel must not be available");
        assert_eq!(error.operation, "guest virtual address");
        assert_eq!(arena.stats(), after_texture);
    }
    let adjacent = native(arena.allocate_buffer(GuestGpuAddress(base + 72), 4));
    drop(texture);
    let tail = native(arena.allocate_buffer(GuestGpuAddress(base + 68), 4));
    let before = arena.stats();
    let error = arena
        .allocate_rgba8_texture(GuestGpuAddress(base), desc)
        .err()
        .expect("texture must not overrun live buffer");
    assert_eq!(error.operation, "guest virtual address");
    assert_eq!(arena.stats(), before);
    drop(tail);
    let _reused = native(arena.allocate_rgba8_texture(GuestGpuAddress(base), desc));
    drop(adjacent);
    let before = arena.stats();
    let error = arena
        .allocate_rgba8_texture(GuestGpuAddress(u64::MAX - 63), desc)
        .err()
        .expect("only the mip tail wraps");
    assert_eq!(error.operation, "guest virtual address");
    assert_eq!(arena.stats(), before);
}

#[test]
fn resident_readback_selects_mips_and_keeps_staging_in_the_owning_arena() {
    let compute = context();
    let arena = native(HeapArena::new(
        &compute,
        HeapConfig::native_shared(64 * 1024),
    ));
    let desc = MetalRgba8TextureDesc::new(5, 3, 3).unwrap();
    let mut texture = native(arena.allocate_rgba8_texture(GuestGpuAddress(0x8000), desc));
    // Specify the source extents independently; guard bytes at each row end
    // must never appear in the tightly packed result.
    let mut expected = Vec::new();
    for (level, (w, h)) in [(5, 3), (2, 1), (1, 1)].into_iter().enumerate() {
        let pitch = (w + 1) * 4;
        let mut padded = vec![0xee; pitch * h];
        let mut packed = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let pixel = [level as u8 + 1, x as u8 + 11, y as u8 + 21, 255];
                let start = y * pitch + x * 4;
                padded[start..start + 4].copy_from_slice(&pixel);
                packed.extend_from_slice(&pixel);
            }
        }
        native(texture.upload_mip(&Rgba8MipLevel {
            level: level as u32,
            width: w,
            height: h,
            row_pitch: pitch,
            bytes: &padded,
        }));
        expected.push(packed);
    }
    let before = arena.stats();
    for level in [2, 0, 1, 2] {
        assert_eq!(
            native(texture.read_mip_rgba8(&compute, &arena, level)),
            expected[level as usize]
        );
        assert_eq!(arena.stats(), before);
    }
    assert_eq!(
        texture
            .read_mip_rgba8(&compute, &arena, 3)
            .unwrap_err()
            .operation,
        "mip level bounds"
    );
    let foreign = native(HeapArena::new(
        &compute,
        HeapConfig::native_shared(64 * 1024),
    ));
    let foreign_before = foreign.stats();
    assert_eq!(
        texture
            .read_mip_rgba8(&compute, &foreign, 0)
            .unwrap_err()
            .operation,
        "heap ownership"
    );
    assert_eq!(foreign.stats(), foreign_before);
    assert_eq!(arena.stats(), before);
}

#[test]
fn readback_scratch_does_not_borrow_a_guest_address() {
    let compute = context();
    let arena = native(HeapArena::new(
        &compute,
        HeapConfig::native_shared(64 * 1024),
    ));
    let mut texture = native(arena.allocate_rgba8_texture(
        GuestGpuAddress(0x8000),
        MetalRgba8TextureDesc::new(1, 1, 1).unwrap(),
    ));
    let pixel = [3, 9, 17, 241];
    native(texture.upload_mip(&Rgba8MipLevel::new_packed(0, 1, 1, &pixel)));
    // With the first texture handle, the old implementation used this address
    // for staging. It is a valid address for a caller-owned resource.
    let mut guest = native(arena.allocate_buffer(GuestGpuAddress(0x7000_0000_1000_0000), 4));
    native(guest.write_words(&[0xfeed_face]));
    let before = arena.stats();
    assert_eq!(
        native(texture.read_level_zero_rgba8(&compute, &arena)),
        pixel
    );
    assert_eq!(native(guest.read_words(1)), [0xfeed_face]);
    assert_eq!(arena.stats(), before);
}

#[test]
fn readback_staging_obeys_the_same_placement_budget_as_guest_buffers() {
    let compute = context();
    let arena = native(HeapArena::new(
        &compute,
        HeapConfig::native_shared(64 * 1024),
    ));
    let mut texture = native(arena.allocate_rgba8_texture(
        GuestGpuAddress(0x2000),
        MetalRgba8TextureDesc::new(4, 4, 1).unwrap(),
    ));
    let pixels = [17; 64];
    native(texture.upload_mip(&Rgba8MipLevel::new_packed(0, 4, 4, &pixels)));
    let mut held = Vec::new();
    let exhausted = loop {
        let addr = GuestGpuAddress(0x10000 + held.len() as u64 * 64);
        match arena.allocate_buffer(addr, 64) {
            Ok(buffer) => held.push(buffer),
            Err(error) => break error.operation,
        }
    };
    assert!(matches!(exhausted, "heap exhausted" | "allocation limit"));
    let before = arena.stats();
    assert_eq!(
        texture
            .read_level_zero_rgba8(&compute, &arena)
            .unwrap_err()
            .operation,
        exhausted
    );
    assert_eq!(arena.stats(), before);
    drop(held.pop().expect("one staging-sized placement"));
    let before = arena.stats();
    assert_eq!(
        native(texture.read_level_zero_rgba8(&compute, &arena)),
        pixels
    );
    assert_eq!(arena.stats(), before);
}

#[test]
fn fragment_samples_live_placement_texture_after_mip_update() {
    use xenora_shader::{Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics};
    // Interpolate U,V; sample RGBA at LOD zero; export the sample to MRT0.
    let pixel: Vec<u8> = [
        0xc8080000u32,
        0xc8090001,
        0xc80c0100,
        0xc80d0101,
        0xf09c0f08,
        0x00400402,
        0xf800180f,
        0x07060504,
        0xbf810000,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    let shader = compile_graphics(
        Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin"),
        &pixel,
    )
    .unwrap();
    let gpu = context();
    let arena = native(HeapArena::new(&gpu, HeapConfig::native_shared(64 * 1024)));
    let mut texture = native(arena.allocate_rgba8_texture(
        GuestGpuAddress(0xc000),
        MetalRgba8TextureDesc::new(2, 1, 2).unwrap(),
    ));
    let nearest = xenora_texture::SamplerDesc::nearest_clamp();
    let base = native(xenora_metal::MetalSampler::new(gpu.device(), nearest));
    let tail = native(xenora_metal::MetalSampler::new(
        gpu.device(),
        nearest.with_lod_range(1., 1.),
    ));
    let positions = [[-1., -1., 0., 1.], [3., -1., 0., 1.], [-1., 3., 0., 1.]];
    let uv = [[0., 0.5, 0., 1.], [2., 0.5, 0., 1.], [0., 0.5, 0., 1.]];
    let draw = |tex: &xenora_metal::HeapTexture, sampler: &xenora_metal::MetalSampler| {
        native(gpu.render_rgba8_sampled_heap(
            &shader.msl,
            [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
            &positions,
            &uv,
            [2, 1],
            [0; 4],
            tex,
            sampler,
        ))
    };
    let colors = [11, 21, 31, 41, 51, 61, 71, 81];
    native(texture.upload_mip(&Rgba8MipLevel::new_packed(0, 2, 1, &colors)));
    let before = arena.stats();
    for rgba in [[17, 53, 91, 137], [201, 151, 101, 51]] {
        native(texture.upload_mip(&Rgba8MipLevel::new_packed(1, 1, 1, &rgba)));
        assert_eq!(draw(&texture, &tail), rgba.repeat(2));
        assert_eq!(draw(&texture, &base), colors);
        assert_eq!(arena.stats(), before);
    }
}

#[test]
fn resource_ids_cannot_select_another_arenas_live_buffer() {
    let gpu = context();
    let make = || native(HeapArena::new(&gpu, HeapConfig::native_shared(64 * 1024)));
    let a = make();
    let b = make();
    let mut a_in = native(a.allocate_buffer(GuestGpuAddress(0x1000), 4));
    let mut a_out = native(a.allocate_buffer(GuestGpuAddress(0x2000), 4));
    let b_in = native(b.allocate_buffer(GuestGpuAddress(0x3000), 4));
    let b_out = native(b.allocate_buffer(GuestGpuAddress(0x4000), 4));
    native(a_in.write_words(&[7]));
    native(a_out.write_words(&[0xfeed_face]));
    // Both arenas have issued the same ordinals, but not the same handles.
    assert_eq!(
        a.guest_address_of(b_in.id()).unwrap_err().operation,
        "unknown resource"
    );
    let run =
        |input, output| a.run_compute_resident(&gpu, MIX_KERNEL, "resident_mix", input, output, 1);
    for (input, output) in [(b_in.id(), a_out.id()), (a_in.id(), b_out.id())] {
        assert_eq!(
            run(input, output).unwrap_err().operation,
            "unknown resource"
        );
        assert_eq!(native(a_out.read_words(1)), [0xfeed_face]);
    }
    native(run(a_in.id(), a_out.id()));
    assert_eq!(
        native(a_out.read_words(1)),
        [(7 ^ 0xa5a5_5a5au32).wrapping_add(3)]
    );
    let stale = b_in.id();
    drop(b_in);
    let addr = GuestGpuAddress(0x3000);
    for _ in 0..128 {
        let reused = native(b.allocate_buffer(addr, 4));
        assert_ne!(reused.id(), stale);
        assert_eq!(native(b.guest_address_of(reused.id())), addr);
        assert_eq!(
            b.guest_address_of(stale).unwrap_err().operation,
            "use-after-release"
        );
    }
    assert_eq!(
        b.guest_address_of(stale).unwrap_err().operation,
        "use-after-release"
    );
    assert_eq!(
        a.guest_address_of(stale).unwrap_err().operation,
        "unknown resource"
    );
    drop(b_out);
    drop(b);
    let c = make();
    let _first = native(c.allocate_buffer(addr, 4));
    assert_eq!(
        c.guest_address_of(stale).unwrap_err().operation,
        "unknown resource"
    );
}

#[test]
fn resident_grid_leaves_every_word_after_the_requested_extent_untouched() {
    let gpu = context();
    let arena = native(HeapArena::new(&gpu, HeapConfig::native_shared(64 * 1024)));
    let input_words: Vec<u32> = (0..128).collect();
    let guard = [0xfeedface; 128];
    let mut input = native(arena.allocate_buffer(GuestGpuAddress(0x8000), 512));
    let mut output = native(arena.allocate_buffer(GuestGpuAddress(0x9000), 512));
    native(input.write_words(&input_words));
    for count in [1, 31, 32, 33, 63, 64, 65, 127, 128] {
        native(output.write_words(&guard));
        native(arena.run_compute_resident(
            &gpu,
            MIX_KERNEL,
            "resident_mix",
            input.id(),
            output.id(),
            count,
        ));
        let actual = native(output.read_words(128));
        let expected: Vec<u32> = input_words[..count]
            .iter()
            .map(|&v| (v ^ 0xa5a55a5a).wrapping_add(v * 17 + 3))
            .collect();
        assert_eq!(&actual[..count], expected, "active grid {count}");
        assert_eq!(&actual[count..], &guard[count..], "words past grid {count}");
    }
    assert_eq!(
        arena
            .run_compute_resident(
                &gpu,
                MIX_KERNEL,
                "resident_mix",
                input.id(),
                output.id(),
                129
            )
            .unwrap_err()
            .operation,
        "buffer bounds"
    );
}
