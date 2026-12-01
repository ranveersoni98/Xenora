#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]],
    uint grid [[threads_per_grid]]) {
    uint t0 = index;
    uint t1 = 0x00000002u;
    uint t2 = t0 << (t1 & 31u);
    uint t3 = 0x00000001u;
    uint t4 = t0 + t3;
    uint t5 = 0x00000002u;
    uint t6 = t0 + t5;
    uint t7 = 0x00000003u;
    uint t8 = t0 + t7;
    if ((t2 + 0u) < grid) { output[(t2 + 0u)] = t0; }
    if ((t2 + 1u) < grid) { output[(t2 + 1u)] = t4; }
    if ((t2 + 2u) < grid) { output[(t2 + 2u)] = t6; }
    if ((t2 + 3u) < grid) { output[(t2 + 3u)] = t8; }
}
