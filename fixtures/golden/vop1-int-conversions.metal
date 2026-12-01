#include <metal_stdlib>
using namespace metal;
static inline uint xenora_f32_to_i32(uint bits) {
    uint sign = bits >> 31u;
    uint raw_exp = (bits >> 23u) & 0xffu;
    uint fraction = bits & 0x7fffffu;
    if (raw_exp == 255u) {
        if (fraction != 0u) { return 0u; }
        return sign != 0u ? 0x80000000u : 0x7fffffffu;
    }
    if (raw_exp == 0u) { return 0u; }
    int exponent = int(raw_exp) - 127;
    if (exponent < 0) { return 0u; }
    // Every value with this weight is at or beyond the signed limit.
    if (exponent >= 31) { return sign != 0u ? 0x80000000u : 0x7fffffffu; }
    ulong magnitude = ulong(fraction | 0x800000u);
    ulong value = exponent >= 23
        ? magnitude << uint(exponent - 23)
        : magnitude >> uint(23 - exponent);
    if (sign != 0u) {
        if (value >= 0x80000000ul) { return 0x80000000u; }
        return uint(0x100000000ul - value);
    }
    if (value > 0x7ffffffful) { return 0x7fffffffu; }
    return uint(value);
}
static inline uint xenora_f32_to_u32(uint bits) {
    uint sign = bits >> 31u;
    uint raw_exp = (bits >> 23u) & 0xffu;
    uint fraction = bits & 0x7fffffu;
    if (raw_exp == 255u) {
        if (fraction != 0u) { return 0u; }
        return sign != 0u ? 0u : 0xffffffffu;
    }
    if (raw_exp == 0u || sign != 0u) { return 0u; }
    int exponent = int(raw_exp) - 127;
    if (exponent < 0) { return 0u; }
    if (exponent >= 32) { return 0xffffffffu; }
    ulong magnitude = ulong(fraction | 0x800000u);
    ulong value = exponent >= 23
        ? magnitude << uint(exponent - 23)
        : magnitude >> uint(23 - exponent);
    return value > 0xfffffffful ? 0xffffffffu : uint(value);
}
static inline uint xenora_i4_to_f32(uint v) {
    uint nibble = v & 0xfu;
    if (nibble == 0u) { return 0u; }
    uint sign = (nibble & 0x8u) << 28u;
    uint magnitude = (nibble & 0x8u) != 0u ? (0x10u - nibble) : nibble;
    uint top = 31u - clz(magnitude);
    uint exponent = uint(123 + int(top));
    uint fraction = (magnitude << (23u - top)) & 0x7fffffu;
    return sign | (exponent << 23u) | fraction;
}
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = xenora_f32_to_u32(t0);
    uint t2 = xenora_f32_to_i32(t0);
    uint t3 = 0xcf000000u;
    uint t4 = xenora_f32_to_i32(t3);
    uint t5 = 0x4f800000u;
    uint t6 = xenora_f32_to_u32(t5);
    uint t7 = 0x7fc00000u;
    uint t8 = xenora_f32_to_i32(t7);
    uint t9 = 0x0000000fu;
    uint t10 = xenora_i4_to_f32(t9);
    uint t11 = 0x00000008u;
    uint t12 = xenora_i4_to_f32(t11);
    uint t13 = t1 ^ t2;
    uint t14 = t4 ^ t13;
    uint t15 = t6 ^ t14;
    uint t16 = t8 ^ t15;
    uint t17 = t10 ^ t16;
    uint t18 = t12 ^ t17;
    output[index] = t18;
}
