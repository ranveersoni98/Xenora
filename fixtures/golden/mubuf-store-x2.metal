#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]],
    uint grid [[threads_per_grid]]) {
    uint t0 = index;
    uint t1 = 0x00000001u;
    uint t2 = t0 << (t1 & 31u);
    uint t3 = t0 + t1;
    if ((t2 + 0u) < grid) { output[(t2 + 0u)] = t0; }
    if ((t2 + 1u) < grid) { output[(t2 + 1u)] = t3; }
}
