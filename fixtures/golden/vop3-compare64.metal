#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]],
    uint grid [[threads_per_grid]]) {
    uint t0 = input[index];
    uint t1 = 0x00000000u;
    uint t2 = 0x00000007u;
    uint t3 = 0x00000000u;
    uint t4 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (as_type<long>(((ulong(t1) << 32u) | ulong(l0))) < as_type<long>(((ulong(t3) << 32u) | ulong(t2)))) ? 1u : 0u;
        t4 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t5 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (as_type<long>(((ulong(t1) << 32u) | ulong(l0))) == as_type<long>(((ulong(t3) << 32u) | ulong(t2)))) ? 1u : 0u;
        t5 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t6 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (as_type<long>(((ulong(t1) << 32u) | ulong(l0))) <= as_type<long>(((ulong(t3) << 32u) | ulong(t2)))) ? 1u : 0u;
        t6 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t7 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (as_type<long>(((ulong(t1) << 32u) | ulong(l0))) > as_type<long>(((ulong(t3) << 32u) | ulong(t2)))) ? 1u : 0u;
        t7 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t8 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (as_type<long>(((ulong(t1) << 32u) | ulong(l0))) != as_type<long>(((ulong(t3) << 32u) | ulong(t2)))) ? 1u : 0u;
        t8 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t9 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (as_type<long>(((ulong(t1) << 32u) | ulong(l0))) >= as_type<long>(((ulong(t3) << 32u) | ulong(t2)))) ? 1u : 0u;
        t9 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t10 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (((ulong(t1) << 32u) | ulong(l0)) < ((ulong(t3) << 32u) | ulong(t2))) ? 1u : 0u;
        t10 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t11 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (((ulong(t1) << 32u) | ulong(l0)) == ((ulong(t3) << 32u) | ulong(t2))) ? 1u : 0u;
        t11 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t12 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (((ulong(t1) << 32u) | ulong(l0)) <= ((ulong(t3) << 32u) | ulong(t2))) ? 1u : 0u;
        t12 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t13 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (((ulong(t1) << 32u) | ulong(l0)) > ((ulong(t3) << 32u) | ulong(t2))) ? 1u : 0u;
        t13 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t14 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (((ulong(t1) << 32u) | ulong(l0)) != ((ulong(t3) << 32u) | ulong(t2))) ? 1u : 0u;
        t14 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    uint t15 = 0u;
    for (uint lane = 0u; lane < 32u; ++lane) {
        uint lane_index = (index & ~31u) + lane;
        if (lane_index >= grid) { break; }
        uint l0 = input[lane_index];
        uint pass = (((ulong(t1) << 32u) | ulong(l0)) >= ((ulong(t3) << 32u) | ulong(t2))) ? 1u : 0u;
        t15 |= ((0xffffffffu >> lane) & pass) << lane;
    }
    output[index] = t15;
}
