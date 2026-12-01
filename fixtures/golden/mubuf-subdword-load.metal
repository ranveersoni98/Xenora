#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = (input[index] & 0xffu);
    uint t1 = (((input[index] & 0x80u) != 0u) ? ((input[index] & 0xffu) | 0xffffff00u) : (input[index] & 0xffu));
    uint t2 = (input[index] & 0xffffu);
    uint t3 = (((input[index] & 0x8000u) != 0u) ? ((input[index] & 0xffffu) | 0xffff0000u) : (input[index] & 0xffffu));
    uint t4 = t0 + t1;
    uint t5 = t4 + t2;
    uint t6 = t5 + t3;
    output[index] = (output[index] & 0xffffff00u) | (t6 & 0xffu);
}
