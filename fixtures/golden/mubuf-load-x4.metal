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
    uint t3 = (ulong(t2) + 0ul) < grid ? input[(ulong(t2) + 0ul)] : 0u;
    uint t4 = (ulong(t2) + 1ul) < grid ? input[(ulong(t2) + 1ul)] : 0u;
    uint t5 = (ulong(t2) + 2ul) < grid ? input[(ulong(t2) + 2ul)] : 0u;
    uint t6 = (ulong(t2) + 3ul) < grid ? input[(ulong(t2) + 3ul)] : 0u;
    uint t7 = t3 + t4;
    uint t8 = t5 + t6;
    uint t9 = t7 + t8;
    output[index] = t9;
}
