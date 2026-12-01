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
    uint t3 = (t2 + 0u) < grid ? input[(t2 + 0u)] : 0u;
    uint t4 = (t2 + 1u) < grid ? input[(t2 + 1u)] : 0u;
    uint t5 = (t2 + 2u) < grid ? input[(t2 + 2u)] : 0u;
    uint t6 = (t2 + 3u) < grid ? input[(t2 + 3u)] : 0u;
    uint t7 = t3 + t4;
    uint t8 = t5 + t6;
    uint t9 = t7 + t8;
    output[index] = t9;
}
