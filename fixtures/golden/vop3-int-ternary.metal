#include <metal_stdlib>
using namespace metal;
static inline bool xenora_f32_nan(uint x) {
    return (x & 0x7fffffffu) > 0x7f800000u;
}
static inline uint xenora_f32_key(uint x) {
    if ((x << 1u) == 0u) { return 0x80000000u; }
    return (x & 0x80000000u) != 0u ? ~x : (x | 0x80000000u);
}
static inline uint xenora_f32_min(uint a, uint b) {
    if (xenora_f32_nan(a)) { return b; }
    if (xenora_f32_nan(b)) { return a; }
    if (((a | b) & 0x7fffffffu) == 0u) { return a | b; }
    return xenora_f32_key(a) < xenora_f32_key(b) ? a : b;
}
static inline uint xenora_f32_max(uint a, uint b) {
    if (xenora_f32_nan(a)) { return b; }
    if (xenora_f32_nan(b)) { return a; }
    if (((a | b) & 0x7fffffffu) == 0u) { return a & b; }
    return xenora_f32_key(a) >= xenora_f32_key(b) ? a : b;
}
static inline uint xenora_med3_f32(uint a, uint b, uint c) {
    uint lo = xenora_f32_min(xenora_f32_min(a, b), c);
    uint hi = xenora_f32_max(xenora_f32_max(a, b), c);
    if (xenora_f32_nan(a) || xenora_f32_nan(b) || xenora_f32_nan(c)) { return lo; }
    if (xenora_f32_key(hi) == xenora_f32_key(a)) { return xenora_f32_max(b, c); }
    if (xenora_f32_key(hi) == xenora_f32_key(b)) { return xenora_f32_max(a, c); }
    return xenora_f32_max(a, b);
}
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = t0 + t0 + t0;
    uint t2 = ((t0 << (t1 & 31u)) | t0);
    uint t3 = ((t1 & t2) | t0);
    uint t4 = (t3 | t2 | t1);
    uint t5 = ((t0 >> (t0 & 31u)) & ((1u << (t1 & 31u)) - 1u));
    uint t6 = (((as_type<uint>(as_type<int>(t0) >> (t1 & 31u)) & ((1u << (t0 & 31u)) - 1u)) ^ (1u << (((t0 & 31u) + 31u) & 31u))) - (1u << (((t0 & 31u) + 31u) & 31u)));
    uint t7 = ((t0 & t5) | (~t0 & t6));
    uint t8 = ((t0 << (t6 & 31u)) + t7);
    uint t9 = ((t7 + t8) << (t0 & 31u));
    uint t10 = uint((((ulong(t9) << 32u) | ulong(t8)) >> (t0 & 31u)));
    uint t11 = (8u * (t1 & 31u)) >= 64u ? 0u : uint((((ulong(t0) << 32u) | ulong(t9)) >> min(8u * (t1 & 31u), 63u)));
    uint t12 = as_type<uint>(min(min(as_type<int>(t0), as_type<int>(t1)), as_type<int>(t2)));
    uint t13 = min(min(t0, t1), t2);
    uint t14 = as_type<uint>(max(max(as_type<int>(t0), as_type<int>(t1)), as_type<int>(t2)));
    uint t15 = max(max(t0, t1), t2);
    uint t16 = as_type<uint>(max(min(as_type<int>(t0), as_type<int>(t1)), min(max(as_type<int>(t0), as_type<int>(t1)), as_type<int>(t2))));
    uint t17 = max(min(t0, t1), min(max(t0, t1), t2));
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
