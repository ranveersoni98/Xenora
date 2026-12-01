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
    uint t1 = xenora_f32_to_i32((t0 & 0x7fffffffu) >= 0x4b000000u ? t0 : (t0 & 0x7fffffffu) < 0x3f800000u ? (t0 > 0x80000000u ? 0xbf800000u : (t0 & 0x80000000u)) : ((t0 & ~(0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) + (((t0 & (0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) != 0u && (t0 & 0x80000000u) != 0u) ? ((0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u)) + 1u) : 0u)));
    uint t2 = xenora_f32_to_i32((t0 & 0x7fffffffu) >= 0x4b000000u ? t0 : (t0 & 0x7fffffffu) < 0x3f800000u ? (((t0 & 0x7fffffffu) > 0x3f000000u || ((t0 & 0x7fffffffu) == 0x3f000000u && (t0 & 0x80000000u) == 0u)) ? ((t0 & 0x80000000u) | 0x3f800000u) : (t0 & 0x80000000u)) : ((t0 & ~(0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) + (((t0 & (0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) > (((0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u)) + 1u) >> 1u) || ((t0 & (0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) == (((0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u)) + 1u) >> 1u) && (t0 & 0x80000000u) == 0u)) ? ((0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u)) + 1u) : 0u)));
    uint t3 = xenora_f32_to_i32((t0 & 0x7fffffffu) >= 0x4b000000u ? t0 : (t0 & 0x7fffffffu) < 0x3f800000u ? (t0 > 0x80000000u ? 0xbf800000u : (t0 & 0x80000000u)) : ((t0 & ~(0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) + (((t0 & (0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) != 0u && (t0 & 0x80000000u) != 0u) ? ((0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u)) + 1u) : 0u)));
    uint t4 = xenora_f32_to_i32((t0 & 0x7fffffffu) >= 0x4b000000u ? t0 : (t0 & 0x7fffffffu) < 0x3f800000u ? (((t0 & 0x7fffffffu) > 0x3f000000u || ((t0 & 0x7fffffffu) == 0x3f000000u && (t0 & 0x80000000u) == 0u)) ? ((t0 & 0x80000000u) | 0x3f800000u) : (t0 & 0x80000000u)) : ((t0 & ~(0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) + (((t0 & (0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) > (((0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u)) + 1u) >> 1u) || ((t0 & (0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u))) == (((0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u)) + 1u) >> 1u) && (t0 & 0x80000000u) == 0u)) ? ((0x007fffffu >> ((((t0 >> 23u) & 0xffu) - 127u) & 31u)) + 1u) : 0u)));
    uint t5 = t1 ^ t2;
    uint t6 = t3 ^ t5;
    uint t7 = t4 ^ t6;
    output[index] = t7;
}
