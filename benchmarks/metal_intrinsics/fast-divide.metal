// SPDX-License-Identifier: GPL-3.0-or-later

#include <metal_stdlib>
using namespace metal;

kernel void arithmetic_probe(device const uint2* in [[buffer(0)]],
                             device uint* out [[buffer(1)]],
                             uint gid [[thread_position_in_grid]]) {
    uint2 pair = in[gid];
    float result = fast::divide(as_type<float>(pair.x), as_type<float>(pair.y));
    out[gid] = as_type<uint>(result);
}
