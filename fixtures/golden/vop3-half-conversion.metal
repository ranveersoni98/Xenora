#include <metal_stdlib>
using namespace metal;
static inline uint xenora_f16_to_f32(uint h) {
    uint bits = h & 0xffffu;
    uint sign = (bits & 0x8000u) << 16u;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 0u) {
        if (f == 0u) { return sign; }
        int exp = -14;
        while ((f & 0x400u) == 0u) { f <<= 1u; exp -= 1; }
        return sign | (uint(exp + 127) << 23u) | ((f & 0x3ffu) << 13u);
    }
    if (e == 31u) { return sign | 0x7f800000u | (f << 13u); }
    return sign | ((e + 127u - 15u) << 23u) | (f << 13u);
}
static inline uint xenora_f32_to_f16(uint bits) {
    uint sign = (bits >> 16u) & 0x8000u;
    uint e = (bits >> 23u) & 0xffu;
    uint m = bits & 0x7fffffu;
    if (e == 255u) { return m != 0u ? 0x7e00u : (sign | 0x7c00u); }
    if (e == 0u) { return sign; }
    int exp = int(e) - 127;
    uint significand = m | 0x800000u;
    if (exp > 15) { return sign | 0x7c00u; }
    if (exp >= -14) {
        uint e16 = uint(exp + 15);
        uint mant = (significand >> 13u) & 0x3ffu;
        uint round = significand & 0x1fffu;
        if (round > 0x1000u || (round == 0x1000u && (mant & 1u) == 1u)) { mant += 1u; }
        if (mant == 0x400u) { mant = 0u; e16 += 1u; }
        if (e16 >= 31u) { return sign | 0x7c00u; }
        return sign | (e16 << 10u) | mant;
    }
    int shift = -exp - 1;
    uint value = 0u;
    bool guard = false;
    bool sticky = false;
    if (shift >= 32) {
        sticky = significand != 0u;
    } else {
        uint sh = uint(shift);
        value = significand >> sh;
        if (sh > 0u) {
            guard = ((significand >> (sh - 1u)) & 1u) == 1u;
            sticky = (significand & ((1u << (sh - 1u)) - 1u)) != 0u;
        }
    }
    if (guard && (sticky || (value & 1u) == 1u)) { value += 1u; }
    return sign | (value & 0xffffu);
}
static inline uint xenora_f16_to_u16(uint h) {
    uint bits = h & 0xffffu;
    uint raw_exp = (bits >> 10u) & 0x1fu;
    uint fraction = bits & 0x3ffu;
    if (raw_exp == 31u) {
        if (fraction != 0u) { return 0u; }
        return (bits & 0x8000u) != 0u ? 0u : 65535u;
    }
    if ((bits & 0x8000u) != 0u) { return 0u; }
    if (raw_exp == 0u) { return 0u; }
    int exp = int(raw_exp) - 15;
    ulong magnitude = ulong(fraction | 0x400u);
    int shift = 10 - exp;
    ulong value = shift > 0 ? (magnitude >> uint(shift)) : (magnitude << uint(-shift));
    return value > 65535ul ? 65535u : uint(value);
}
static inline uint xenora_f16_to_i16(uint h) {
    uint bits = h & 0xffffu;
    uint raw_exp = (bits >> 10u) & 0x1fu;
    uint fraction = bits & 0x3ffu;
    bool negative = (bits & 0x8000u) != 0u;
    if (raw_exp == 31u) {
        if (fraction != 0u) { return 0u; }
        return negative ? 0x8000u : 0x7fffu;
    }
    long value = 0;
    if (raw_exp != 0u) {
        int exp = int(raw_exp) - 15;
        long magnitude = long(fraction | 0x400u);
        int shift = 10 - exp;
        value = shift > 0 ? (magnitude >> uint(shift)) : (magnitude << uint(-shift));
        if (negative) { value = -value; }
    }
    if (value > 32767) { value = 32767; }
    if (value < -32768) { value = -32768; }
    return uint(value) & 0xffffu;
}kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = xenora_f32_to_f16(t0);
    uint t2 = xenora_f16_to_f32(t1);
    output[index] = t2;
}
