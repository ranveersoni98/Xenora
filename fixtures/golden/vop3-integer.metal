#include <metal_stdlib>
using namespace metal;
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = as_type<uint>((as_type<int>(t0 << 8u) >> 8)) * as_type<uint>((as_type<int>(t0 << 8u) >> 8));
    uint t2 = as_type<uint>(mulhi((as_type<int>(t1 << 8u) >> 8), (as_type<int>(t0 << 8u) >> 8)));
    uint t3 = (t1 & 0x00ffffffu) * (t0 & 0x00ffffffu);
    uint t4 = mulhi((t3 & 0x00ffffffu), (t0 & 0x00ffffffu));
    uint t5 = as_type<uint>(min(as_type<int>(t0), as_type<int>(t1)));
    uint t6 = as_type<uint>(max(as_type<int>(t0), as_type<int>(t3)));
    uint t7 = min(t2, t0);
    uint t8 = max(t4, t1);
    uint t9 = ~(t0 ^ t4);
    uint t10 = t5 - t9;
    uint t11 = t8 - t0;
    uint t12 = t1 >> (t11 & 31u);
    uint t13 = as_type<uint>(as_type<int>(t2) >> (t11 & 31u));
    uint t14 = t3 << (t11 & 31u);
    uint t15 = t5 & t9;
    uint t16 = t6 | t10;
    uint t17 = t7 ^ t8;
    uint t18 = t1 ^ t2;
    uint t19 = t3 ^ t18;
    uint t20 = t4 ^ t19;
    uint t21 = t5 ^ t20;
    uint t22 = t6 ^ t21;
    uint t23 = t7 ^ t22;
    uint t24 = t8 ^ t23;
    uint t25 = t9 ^ t24;
    uint t26 = t10 ^ t25;
    uint t27 = t11 ^ t26;
    uint t28 = t12 ^ t27;
    uint t29 = t13 ^ t28;
    uint t30 = t14 ^ t29;
    uint t31 = t15 ^ t30;
    uint t32 = t16 ^ t31;
    uint t33 = t17 ^ t32;
    output[index] = t33;
}
