#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    #pragma clang fp contract(off)
    #pragma clang fp reassociate(off)
    uint t0 = input[index];
    uint t1 = 0x3fa00000u;
    uint t2 = as_type<uint>(as_type<float>(t0) + as_type<float>(t1));
    uint t3 = as_type<uint>(as_type<float>(t0) - as_type<float>(t1));
    uint t4 = as_type<uint>(as_type<float>(t1) - as_type<float>(t0));
    uint t5 = as_type<uint>(as_type<float>(t0) * as_type<float>(t1));
    uint t6 = (t0 & 0x7fffffffu) > 0x7f800000u ? t1 : (t1 & 0x7fffffffu) > 0x7f800000u ? t0 : ((t0 | t1) & 0x7fffffffu) == 0u ? (t0 | t1) : (t0 ^ (as_type<uint>(as_type<int>(t0) >> 31) | 0x80000000u)) < (t1 ^ (as_type<uint>(as_type<int>(t1) >> 31) | 0x80000000u)) ? t0 : t1;
    uint t7 = (t0 & 0x7fffffffu) > 0x7f800000u ? t1 : (t1 & 0x7fffffffu) > 0x7f800000u ? t0 : ((t0 | t1) & 0x7fffffffu) == 0u ? (t0 & t1) : (t0 ^ (as_type<uint>(as_type<int>(t0) >> 31) | 0x80000000u)) >= (t1 ^ (as_type<uint>(as_type<int>(t1) >> 31) | 0x80000000u)) ? t0 : t1;
    uint t8 = ((0xaaaaaaaau >> (index & 31u)) & 1u) != 0u ? t7 : t0;
    uint t9 = t2 ^ t3;
    uint t10 = t4 ^ t9;
    uint t11 = t5 ^ t10;
    uint t12 = t6 ^ t11;
    uint t13 = t8 ^ t12;
    output[index] = t13;
}
