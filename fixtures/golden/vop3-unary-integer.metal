#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = ~t0;
    uint t2 = reverse_bits(t1);
    uint t3 = t2 == 0u ? 0xffffffffu : clz(t2);
    uint t4 = t3 == 0u ? 0xffffffffu : ctz(t3);
    uint t5 = (t4 == 0u || t4 == 0xffffffffu) ? 0xffffffffu : clz(t4 ^ (0u - (t4 >> 31u)));
    uint t6 = t1 ^ t2;
    uint t7 = t3 ^ t6;
    uint t8 = t4 ^ t7;
    uint t9 = t5 ^ t8;
    output[index] = t9;
}
