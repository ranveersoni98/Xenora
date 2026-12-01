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
    if ((ulong(t2) + 0ul) < grid) { output[(ulong(t2) + 0ul)] = t0; }
    if ((ulong(t2) + 1ul) < grid) { output[(ulong(t2) + 1ul)] = t3; }
}
