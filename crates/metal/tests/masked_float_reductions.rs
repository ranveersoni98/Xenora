// SPDX-License-Identifier: GPL-3.0-or-later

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

const HALF_MASKED_MINMAX: &str = r"
#include <metal_stdlib>
using namespace metal;

kernel void masked_half_minmax(device const uint* input [[buffer(0)]],
                               device uint* output [[buffer(1)]],
                               uint id [[thread_position_in_grid]],
                               uint width [[threads_per_simdgroup]]) {
    const uint row = input[id];
    if (row == 0xffffffffu) {
        output[id] = width;
        return;
    }
    const half v = as_type<half>(ushort(row));
    const bool active = (row & 0x10000u) != 0u;
    const bool is_min = (row & 0x20000u) == 0u;
    half inp = active ? v : (is_min ? as_type<half>(ushort(0x7c00u)) : as_type<half>(ushort(0xfc00u)));
    half r = is_min ? simd_min(inp) : simd_max(inp);
    output[id] = uint(as_type<ushort>(r));
}
";

#[test]
fn masked_half_minmax_matches_expected_words() {
    let native = NativeCompute::new().expect("native Metal device and queue");
    let width = native
        .run_words(HALF_MASKED_MINMAX, "masked_half_minmax", &[u32::MAX])
        .expect("query SIMD width from the masked half pipeline")[0] as usize;
    assert!(
        (2..=64).contains(&width),
        "width must be 2..=64, got {width}"
    );

    eprintln!("device={} width={width}", native.device_name());
    let mut input = Vec::with_capacity(4 * width);
    for group in 0..4 {
        let maximum = group >= 2;
        let (even_word, odd_word) = if maximum {
            (0x4000, 0xb800)
        } else {
            (0xc000, 0x3400)
        };
        for lane in 0..width {
            let odd = lane % 2 == 1;
            let active = group % 2 == 0 || odd;
            let word = if odd { odd_word } else { even_word };
            input.push(word | (u32::from(active) << 16) | (u32::from(maximum) << 17));
        }
    }

    let output = native
        .run_words_with_group_width(HALF_MASKED_MINMAX, "masked_half_minmax", &input, width)
        .expect("completed masked Metal half reduction")
        .output;
    assert_eq!(output.len(), input.len());
    let expected = [0xc000, 0x3400, 0x4000, 0xb800];
    for (group, (words, expected_word)) in output.chunks_exact(width).zip(expected).enumerate() {
        for (lane, &word) in words.iter().enumerate() {
            assert_eq!(
                word, expected_word,
                "group {group}, lane {lane}, width {width}"
            );
        }
    }
}

const SEGMENTED_SUM: &str = r"
#include <metal_stdlib>
using namespace metal;

kernel void segmented_sum(device const uint* input [[buffer(0)]],
                          device uint* output [[buffer(1)]],
                          uint id [[thread_position_in_grid]],
                          uint physical_width [[threads_per_simdgroup]]) {
    const uint row = input[id];
    if (row == 0xffffffffu) {
        output[id] = physical_width;
        return;
    }
    const uint lw = physical_width >> 1u;
    const bool active = (row & 0x10000u) != 0u;
    float sum = active ? float(row & 0xffffu) * 0.25f : 0.0f;
    for (uint offset = lw >> 1u; offset > 0u; offset >>= 1u) {
        sum += simd_shuffle_xor(sum, ushort(offset));
    }
    output[id] = as_type<uint>(sum);
}
";

fn segment_words(width: usize) -> (Vec<u32>, Vec<u32>) {
    let segment_width = width / 2;
    let total = 2 * width;
    let mut input = Vec::with_capacity(total);
    let mut expected = Vec::with_capacity(total);
    for i in 0..total {
        let segment = i / segment_width;
        let local = i % segment_width;
        let mut val = 3 * i + 1;
        if segment < 3 && local.is_multiple_of(2) {
            val |= 1 << 16;
        }
        input.push(val as u32);
        let count = segment_width.div_ceil(2);
        // The active quarters form an arithmetic progression with step six.
        let quarters = if segment < 3 {
            count * (3 * segment * segment_width + 1) + 3 * count * (count - 1)
        } else {
            0
        };
        expected.push((quarters as f32 * 0.25).to_bits());
    }
    (input, expected)
}

#[test]
fn masked_logical_groups_keep_separate_sums() {
    let native = NativeCompute::new().expect("native Metal device and queue");
    let probe = native
        .run_words(SEGMENTED_SUM, "segmented_sum", &[u32::MAX])
        .expect("query SIMD width from the segmented reduction pipeline");
    assert_eq!(probe.len(), 1);
    let width = probe[0] as usize;
    assert!(
        (2..=64).contains(&width) && width.is_power_of_two(),
        "unexpected SIMD width {width}"
    );
    eprintln!("device={} width={width}", native.device_name());

    let (input, expected) = segment_words(width);
    let output = native
        .run_words_with_group_width(SEGMENTED_SUM, "segmented_sum", &input, width)
        .expect("completed logical segment reduction")
        .output;
    assert_eq!(output, expected);
}
