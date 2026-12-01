#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]],
    uint grid [[threads_per_grid]]) {
    uint t0 = input[index];
    uint t1 = 0x00000000u;
    uint t2 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (t1 == l0) ? 1u : 0u;
        t2 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t3 = 0xffffffffu;
    uint t4 = ((t2 >> (index & 31u)) & 1u) != 0u ? t0 : t3;
    uint t5 = uint((ulong(t4) + ulong(t0) + ((t2 >> (index & 31u)) & 1u)) >> 32u);
    uint t6 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint l4 = ((t2 >> lane) & 1u) != 0u ? l0 : t3;
        uint l5 = uint((ulong(l4) + ulong(l0) + ((t2 >> lane) & 1u)) >> 32u);
        uint pass = l5;
        t6 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t7 = t4 + t0 + ((t2 >> (index & 31u)) & 1u);
    uint t8 = uint(ulong(t0) + ((t6 >> (index & 31u)) & 1u) > ulong(t7));
    uint t9 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint l4 = ((t2 >> lane) & 1u) != 0u ? l0 : t3;
        uint l7 = l4 + l0 + ((t2 >> lane) & 1u);
        uint l8 = uint(ulong(l0) + ((t6 >> lane) & 1u) > ulong(l7));
        uint pass = l8;
        t9 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t10 = t7 - t0 - ((t6 >> (index & 31u)) & 1u);
    uint t11 = uint(ulong(t10) + ((t9 >> (index & 31u)) & 1u) > ulong(t7));
    uint t12 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint l4 = ((t2 >> lane) & 1u) != 0u ? l0 : t3;
        uint l7 = l4 + l0 + ((t2 >> lane) & 1u);
        uint l10 = l7 - l0 - ((t6 >> lane) & 1u);
        uint l11 = uint(ulong(l10) + ((t9 >> lane) & 1u) > ulong(l7));
        uint pass = l11;
        t12 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t13 = t7 - t10 - ((t9 >> (index & 31u)) & 1u);
    output[index] = t12;
}
