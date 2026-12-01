// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use xenora_metal::{APPLE_VM_PAGE_SIZE, MAX_UMA_BUFFER_BYTES, NativeCompute, UmaSharedBuffer};

const SCALE_ADD_KERNEL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void scale_add(device const uint *input [[buffer(0)]],
                      device uint *output [[buffer(1)]],
                      uint index [[thread_position_in_grid]]) {
    output[index] = input[index] * 3u + 7u;
}
"#;

#[test]
fn zero_copy_uma_buffer_shares_host_and_metal_virtual_address() {
    let ctx = NativeCompute::new().expect("Metal context should open");
    let mut input = ctx
        .allocate_uma_buffer(256 * std::mem::size_of::<u32>())
        .expect("allocate page-rounded UMA input buffer");
    let mut output = ctx
        .allocate_uma_exact_pages(APPLE_VM_PAGE_SIZE)
        .expect("allocate 16 KiB exact-page UMA output buffer");

    assert_eq!(input.logical_bytes(), 1024);
    assert_eq!(input.aligned_bytes(), APPLE_VM_PAGE_SIZE);
    assert_eq!(output.logical_bytes(), APPLE_VM_PAGE_SIZE);
    assert_eq!(output.aligned_bytes(), APPLE_VM_PAGE_SIZE);

    assert!(
        input.is_zero_copy(),
        "Metal must wrap host page without copy"
    );
    assert!(
        output.is_zero_copy(),
        "Metal must wrap output host page without copy"
    );
    assert_eq!(input.host_address() % APPLE_VM_PAGE_SIZE, 0);
    assert_eq!(output.host_address() % APPLE_VM_PAGE_SIZE, 0);

    // Populate input directly via CPU pointer with no Metal upload call.
    for (idx, word) in input
        .as_u32_slice_mut()
        .expect("u32 slice")
        .iter_mut()
        .enumerate()
    {
        *word = (idx as u32).wrapping_mul(17).wrapping_add(1);
    }

    ctx.dispatch_uma_words(SCALE_ADD_KERNEL, "scale_add", &input, &mut output, 256)
        .expect("execute synchronous UMA compute kernel");

    // Read GPU results directly from the CPU pointer with no Metal blit/copy.
    let in_words = input.as_u32_slice().expect("input u32 slice");
    let out_words = output.as_u32_slice().expect("output u32 slice");
    for idx in 0..256 {
        assert_eq!(
            out_words[idx],
            in_words[idx].wrapping_mul(3).wrapping_add(7)
        );
    }

    // Mutate one host word directly in unified memory and verify GPU sees the update.
    input.as_u32_slice_mut().expect("mut slice")[42] = 0x1234;
    ctx.dispatch_uma_words(SCALE_ADD_KERNEL, "scale_add", &input, &mut output, 256)
        .expect("re-dispatch after direct CPU write");
    assert_eq!(
        output.as_u32_slice().expect("out")[42],
        0x1234u32.wrapping_mul(3).wrapping_add(7)
    );
}

#[test]
fn rejects_invalid_sizes_misaligned_exact_pages_and_oob_dispatches() {
    let ctx = NativeCompute::new().expect("Metal context should open");
    assert!(ctx.allocate_uma_buffer(0).is_err());
    assert!(ctx.allocate_uma_buffer(MAX_UMA_BUFFER_BYTES + 1).is_err());
    assert!(ctx.allocate_uma_exact_pages(0).is_err());
    assert!(ctx.allocate_uma_exact_pages(4096).is_err());
    assert!(
        ctx.allocate_uma_exact_pages(APPLE_VM_PAGE_SIZE + 4)
            .is_err()
    );

    let odd = UmaSharedBuffer::from_bytes(ctx.device(), &[1, 2, 3]).expect("3-byte UMA");
    assert!(odd.as_u32_slice().is_err());

    let input = ctx.allocate_uma_buffer(16).expect("4 words");
    let mut output = ctx.allocate_uma_buffer(16).expect("4 words");
    assert!(
        ctx.dispatch_uma_words(SCALE_ADD_KERNEL, "scale_add", &input, &mut output, 0)
            .is_err()
    );
    assert!(
        ctx.dispatch_uma_words(SCALE_ADD_KERNEL, "scale_add", &input, &mut output, 5)
            .is_err()
    );
}
