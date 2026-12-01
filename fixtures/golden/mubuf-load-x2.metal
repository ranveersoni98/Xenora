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
    uint t3 = (t2 + 0u) < grid ? input[(t2 + 0u)] : 0u;
    uint t4 = (t2 + 1u) < grid ? input[(t2 + 1u)] : 0u;
    uint t5 = t3 + t4;
    output[index] = t5;
}
