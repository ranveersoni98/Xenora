#include <metal_stdlib>
using namespace metal;
static inline bool xenora_f16_nan(uint h) {
    return ((h >> 10u) & 0x1fu) == 0x1fu && (h & 0x3ffu) != 0u;
}
static inline bool xenora_f16_inf(uint h) {
    return ((h >> 10u) & 0x1fu) == 0x1fu && (h & 0x3ffu) == 0u;
}
static inline bool xenora_f16_zero(uint h) {
    return (h & 0x7fffu) == 0u;
}
static inline uint xenora_f16_sign(uint h) {
    return h & 0x8000u;
}
static inline ulong xenora_f16_mag(uint h) {
    uint e = (h >> 10u) & 0x1fu;
    uint f = h & 0x3ffu;
    return e == 0u ? ulong(f) : ulong(1024u + f);
}
static inline int xenora_f16_expval(uint h) {
    uint e = (h >> 10u) & 0x1fu;
    return e == 0u ? -24 : int(e) - 25;
}
static inline uint xenora_f16_msb(ulong v) {
    ulong hi = v >> 32;
    if (hi != ulong(0)) { return 32u + 31u - clz(uint(hi)); }
    return 31u - clz(uint(v));
}
static inline uint xenora_f16_round(uint sign, ulong mag, int exp) {
    uint s = sign != 0u ? 0x8000u : 0u;
    if (mag == ulong(0)) { return s; }
    uint h = xenora_f16_msb(mag);
    int e = exp + int(h);
    if (e > 15) { return s | 0x7c00u; }
    if (e >= -14) {
        int drop = int(h) - 10;
        ulong mant;
        if (drop > 0) {
            uint d = uint(drop);
            mant = mag >> d;
            ulong rem = mag & ((ulong(1) << d) - ulong(1));
            ulong mid = ulong(1) << (d - 1u);
            if (rem > mid || (rem == mid && (mant & ulong(1)) == ulong(1))) { mant += ulong(1); }
        } else {
            mant = mag << uint(-drop);
        }
        if (mant == ulong(0x800)) { mant = ulong(0x400); e += 1; }
        if (e > 15) { return s | 0x7c00u; }
        return s | (uint(e + 15) << 10u) | uint(mant & ulong(0x3ff));
    }
    int shift = exp + 24;
    ulong value = ulong(0);
    if (shift >= 0) {
        value = mag << uint(shift);
    } else {
        uint d = uint(-shift);
        if (d < 64u) {
            ulong v = mag >> d;
            ulong rem = mag & ((ulong(1) << d) - ulong(1));
            ulong mid = ulong(1) << (d - 1u);
            if (rem > mid || (rem == mid && (v & ulong(1)) == ulong(1))) { v += ulong(1); }
            value = v;
        }
    }
    if (value > ulong(1023)) { return s | 0x0400u; }
    return s | uint(value);
}static inline uint xenora_u16_to_f16(uint v) {
    return xenora_f16_round(0u, ulong(v & 0xffffu), 0);
}
static inline uint xenora_i16_to_f16(uint v) {
    uint bits = v & 0xffffu;
    uint sign = bits & 0x8000u;
    ulong mag = sign != 0u ? ulong((~bits + 1u) & 0xffffu) : ulong(bits);
    return xenora_f16_round(sign, mag, 0);
}static inline uint xenora_f16_to_f32(uint h) {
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
    uint t2 = xenora_f16_to_f32(t0);
    uint t3 = 0x477ff000u;
    uint t4 = xenora_f32_to_f16(t3);
    uint t5 = 0x33800000u;
    uint t6 = xenora_f32_to_f16(t5);
    uint t7 = 0x3f800000u;
    uint t8 = xenora_f32_to_f16(t7);
    uint t9 = 0x0000ffffu;
    uint t10 = xenora_u16_to_f16(t9);
    uint t11 = 0x00008000u;
    uint t12 = xenora_i16_to_f16(t11);
    uint t13 = xenora_f16_to_u16(t0);
    uint t14 = xenora_f16_to_i16(t0);
    uint t15 = t1 ^ t2;
    uint t16 = t4 ^ t15;
    uint t17 = t6 ^ t16;
    uint t18 = t8 ^ t17;
    uint t19 = t10 ^ t18;
    uint t20 = t12 ^ t19;
    uint t21 = t13 ^ t20;
    uint t22 = t14 ^ t21;
    output[index] = t22;
}
