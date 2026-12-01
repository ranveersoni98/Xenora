//! Native Metal regression for issue #654.
#![cfg(all(feature = "gpu-tests", target_os = "macos", target_arch = "aarch64"))]

use xenora_metal::NativeCompute;

const MASKED_SUM: &str = r"
#include <metal_stdlib>
using namespace metal;

kernel void masked_sum(device const uint* input [[buffer(0)]],
                       device uint* output [[buffer(1)]],
                       uint gid [[thread_position_in_grid]],
                       uint lane [[thread_index_in_simdgroup]],
                       uint width [[threads_per_simdgroup]]) {
    // A separate dispatch queries this pipeline's width without reducing.
    if (input[gid] == 0xffffffffu) {
        output[gid] = width;
        return;
    }
    float x = float(input[gid]) * 0.25f;
    float full = simd_sum(x);
    bool selected = gid / width == 0 || (lane & 1u) != 0;
    float masked = simd_sum(selected ? x : 0.0f);
    output[gid] = as_type<uint>(full + 2.0f * masked);
}
";

#[test]
fn masked_float_reductions_match_host() {
    let native = NativeCompute::new().expect("native Metal device and queue");
    let reported_width = native
        .run_words(MASKED_SUM, "masked_sum", &[u32::MAX])
        .expect("query SIMD width from the masked sum pipeline");
    assert_eq!(reported_width.len(), 1);
    let width = reported_width[0] as usize;
    eprintln!("device={} width={width}", native.device_name());
    assert!((2..=64).contains(&width), "unexpected SIMD width {width}");

    let total = width * 2;
    let input: Vec<u32> = (0..total as u32)
        .map(|index| (index * 5 + 3) % 97 + 1)
        .collect();
    let output = native
        .run_words_with_group_width(MASKED_SUM, "masked_sum", &input, width)
        .expect("completed masked Metal reduction")
        .output;
    assert_eq!(output.len(), total);

    for (group, quarters) in input.chunks_exact(width).enumerate() {
        let full: u32 = quarters.iter().sum();
        let masked: u32 = if group == 0 {
            full
        } else {
            quarters.iter().skip(1).step_by(2).sum()
        };
        // The dyadic values and all intermediate sums are exactly representable.
        let expected = ((full + 2 * masked) as f32 * 0.25).to_bits();
        for (lane, &word) in output[group * width..][..width].iter().enumerate() {
            assert_eq!(word, expected, "group {group}, lane {lane}, width {width}");
        }
    }
}
