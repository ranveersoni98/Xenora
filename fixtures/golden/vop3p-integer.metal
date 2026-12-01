#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = 0x3c01b2a1u;
    uint t2 = (uint(ushort(ushort(t0) + ushort(t1))) | (uint(ushort(ushort(t0 >> 16u) + ushort(t1 >> 16u))) << 16u));
    uint t3 = (uint(ushort(ushort(t2) + ushort(t1))) | (uint(ushort(ushort(t2 >> 16u) + ushort(t1 >> 16u))) << 16u));
    uint t4 = (uint(ushort(ushort(t3) - ushort(t1))) | (uint(ushort(ushort(t3 >> 16u) - ushort(t1 >> 16u))) << 16u));
    uint t5 = (uint(ushort(ushort(t4) - ushort(t0))) | (uint(ushort(ushort(t4 >> 16u) - ushort(t0 >> 16u))) << 16u));
    uint t6 = (uint(ushort(uint(ushort(t5)) * uint(ushort(t1)))) | (uint(ushort(uint(ushort(t5 >> 16u)) * uint(ushort(t1 >> 16u)))) << 16u));
    uint t7 = (uint(as_type<short>(ushort(t6)) < as_type<short>(ushort(t0)) ? ushort(t6) : ushort(t0)) | (uint(as_type<short>(ushort(t6 >> 16u)) < as_type<short>(ushort(t0 >> 16u)) ? ushort(t6 >> 16u) : ushort(t0 >> 16u)) << 16u));
    uint t8 = (uint(as_type<short>(ushort(t7)) >= as_type<short>(ushort(t1)) ? ushort(t7) : ushort(t1)) | (uint(as_type<short>(ushort(t7 >> 16u)) >= as_type<short>(ushort(t1 >> 16u)) ? ushort(t7 >> 16u) : ushort(t1 >> 16u)) << 16u));
    uint t9 = (uint((ushort(t8) < ushort(t0) ? ushort(t8) : ushort(t0))) | (uint((ushort(t8 >> 16u) < ushort(t0 >> 16u) ? ushort(t8 >> 16u) : ushort(t0 >> 16u))) << 16u));
    uint t10 = (uint((ushort(t9) >= ushort(t1) ? ushort(t9) : ushort(t1))) | (uint((ushort(t9 >> 16u) >= ushort(t1 >> 16u) ? ushort(t9 >> 16u) : ushort(t1 >> 16u))) << 16u));
    uint t11 = (uint(ushort(uint(ushort(t10)) << (ushort(t1) & 0xfu))) | (uint(ushort(uint(ushort(t10 >> 16u)) << (ushort(t1 >> 16u) & 0xfu))) << 16u));
    uint t12 = (uint(ushort(uint(ushort(t11)) >> (ushort(t0) & 0xfu))) | (uint(ushort(uint(ushort(t11 >> 16u)) >> (ushort(t0 >> 16u) & 0xfu))) << 16u));
    uint t13 = (uint(ushort(as_type<short>(ushort(t12)) >> (ushort(t1) & 0xfu))) | (uint(ushort(as_type<short>(ushort(t12 >> 16u)) >> (ushort(t1 >> 16u) & 0xfu))) << 16u));
    uint t14 = (uint(ushort(uint(ushort(t13)) * uint(ushort(t0)) + uint(ushort(t1)))) | (uint(ushort(uint(ushort(t13 >> 16u)) * uint(ushort(t0 >> 16u)) + uint(ushort(t1 >> 16u)))) << 16u));
    uint t15 = (uint(ushort(uint(ushort(t14)) * uint(ushort(t1)) + uint(ushort(t0)))) | (uint(ushort(uint(ushort(t14 >> 16u)) * uint(ushort(t1 >> 16u)) + uint(ushort(t0 >> 16u)))) << 16u));
    uint t16 = t2 ^ t3;
    uint t17 = t4 ^ t16;
    uint t18 = t5 ^ t17;
    uint t19 = t6 ^ t18;
    uint t20 = t7 ^ t19;
    uint t21 = t8 ^ t20;
    uint t22 = t9 ^ t21;
    uint t23 = t10 ^ t22;
    uint t24 = t11 ^ t23;
    uint t25 = t12 ^ t24;
    uint t26 = t13 ^ t25;
    uint t27 = t14 ^ t26;
    uint t28 = t15 ^ t27;
    output[index] = t28;
}
