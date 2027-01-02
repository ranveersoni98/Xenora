// SPDX-License-Identifier: GPL-3.0-or-later
#include <metal_stdlib>
using namespace metal;

// Depth increases away from the camera after normalization. Mirror the
// ground_shadow_candidate test before accepting unequal depths.
static float4 reconstruct(texture2d<float> oldColor, texture2d<float> color,
                          texture2d<float> oldDepth, texture2d<float> depth,
                          float2 uv, float2 motion, float t, bool reversed) {
    constexpr sampler linearFilter(coord::normalized, address::clamp_to_edge, filter::linear);
    constexpr sampler nearestFilter(coord::normalized, address::clamp_to_edge, filter::nearest);
    float2 a = uv + t * motion;
    float2 b = uv - (1.0f - t) * motion;
    if (any(a < 0) || any(a >= 1) || any(b < 0) || any(b >= 1))
        return color.sample(linearFilter, uv);
    float z = depth.sample(nearestFilter, b).x;
    float p = oldDepth.sample(nearestFilter, a).x;
    float4 side = float4(depth.sample(nearestFilter, b, int2(-1,0)).x,
                         depth.sample(nearestFilter, b, int2(1,0)).x,
                         depth.sample(nearestFilter, b, int2(0,-1)).x,
                         depth.sample(nearestFilter, b, int2(0,1)).x);
    if (!(z >= 0 && z <= 1 && p >= 0 && p <= 1 && all(side >= 0) && all(side <= 1)))
        return color.sample(linearFilter, uv);
    if (reversed) { z = 1 - z; p = 1 - p; }
    float4 now = color.sample(linearFilter, b);
    bool ground = p <= 1.3f * z + 0.0004f && abs(side.z-side.w) >= abs(side.x-side.y);
    if (abs(p-z) > 0.0004f && (!ground || z > 1.3f * p + 0.0004f))
        return now;
    return mix(oldColor.sample(linearFilter, a), now, t);
}

kernel void xenora_thirds(texture2d<float> previous [[texture(0)]],
                          texture2d<float> current [[texture(1)]],
                          texture2d<float> previousDepth [[texture(2)]],
                          texture2d<float> depth [[texture(3)]],
                          texture2d<float> flow [[texture(4)]],
                          texture2d<float, access::write> first [[texture(5)]],
                          texture2d<float, access::write> second [[texture(6)]],
                          constant float4 &params [[buffer(0)]],
                          uint2 gid [[thread_position_in_grid]]) {
    constexpr sampler point(coord::normalized, address::clamp_to_edge, filter::nearest);
    float2 uv = (float2(gid) + 0.5f) / float2(current.get_width(), current.get_height());
    float2 motion = flow.sample(point, uv).xy * params.xy / float2(flow.get_width(), flow.get_height());
    if (!all(isfinite(motion))) {
        float4 real = current.sample(point, uv);
        first.write(real, gid);
        second.write(real, gid);
        return;
    }
    first.write(reconstruct(previous, current, previousDepth, depth, uv, motion, 1.f/3.f, params.z != 0), gid);
    second.write(reconstruct(previous, current, previousDepth, depth, uv, motion, 2.f/3.f, params.z != 0), gid);
}
