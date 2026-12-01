// SPDX-License-Identifier: GPL-3.0-or-later

#include <metal_stdlib>
using namespace metal;

kernel void arithmetic_probe(device const uint2* in_buffer [[buffer(0)]],
                             device uint* out_buffer [[buffer(1)]],
                             uint gid [[thread_position_in_grid]]) {
    uint2 bits = in_buffer[gid];
    float base = as_type<float>(bits.x);
    float exponent = as_type<float>(bits.y);
    float result = precise::exp2(exponent * precise::log2(base));
    out_buffer[gid] = as_type<uint>(result);
}
