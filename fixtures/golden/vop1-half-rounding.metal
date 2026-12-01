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
}static inline uint xenora_f16_from_integer(uint sign, uint magnitude) {
    if (magnitude == 0u) { return sign; }
    uint top = 31u - clz(magnitude);
    uint fraction = top <= 10u ? ((magnitude << (10u - top)) & 0x3ffu) : 0u;
    return sign | ((top + 15u) << 10u) | fraction;
}
static inline uint xenora_f16_integral(uint h, uint mode) {
    uint bits = h & 0xffffu;
    uint sign = bits & 0x8000u;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 31u) { return f != 0u ? 0x7e00u : bits; }
    if (e == 0u) {
        if (f == 0u) { return bits; }
        if (mode == 0u) { return sign; }
        if (mode == 1u) { return sign != 0u ? 0xbc00u : 0x0000u; }
        if (mode == 2u) { return sign != 0u ? 0x8000u : 0x3c00u; }
        return sign;
    }
    int eu = int(e) - 15;
    if (eu >= 11) { return bits; }
    uint drop = uint(10 - eu);
    uint mag = f | 0x400u;
    uint whole = mag >> drop;
    uint frac = mag & ((1u << drop) - 1u);
    if (frac == 0u) { return bits; }
    uint negative = sign != 0u;
    uint magnitude;
    if (mode == 0u) {
        magnitude = whole;
    } else if (mode == 1u) {
        magnitude = negative ? whole + 1u : whole;
    } else if (mode == 2u) {
        magnitude = negative ? whole : whole + 1u;
    } else {
        uint mid = 1u << (drop - 1u);
        magnitude = whole + ((frac > mid || (frac == mid && (whole & 1u) == 1u)) ? 1u : 0u);
    }
    uint result_sign = negative ? 0x8000u : 0u;
    return xenora_f16_from_integer(result_sign, magnitude);
}
static inline uint xenora_f16_fract(uint h) {
    uint bits = h & 0xffffu;
    uint sign = bits & 0x8000u;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 31u) { return 0x7e00u; }
    if (e == 0u) {
        if (f == 0u) { return 0u; }
        if (sign == 0u) { return bits; }
        return xenora_f16_round(0u, ulong((1u << 24u) - f), -24);
    }
    int eu = int(e) - 15;
    if (eu >= 11) { return 0u; }
    uint drop = uint(10 - eu);
    uint mag = f | 0x400u;
    uint rem = mag & ((1u << drop) - 1u);
    if (rem == 0u) { return 0u; }
    if (sign == 0u) { return xenora_f16_round(0u, ulong(rem), eu - 10); }
    return xenora_f16_round(0u, ulong((1u << drop) - rem), eu - 10);
}
static inline uint xenora_f16_frexp_mant(uint h) {
    uint bits = h & 0xffffu;
    uint sign = bits & 0x8000u;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 31u) { return bits; }
    if (e == 0u) {
        if (f == 0u) { return bits; }
        uint sig = f;
        while ((sig & 0x400u) == 0u) { sig <<= 1u; }
        return sign | (14u << 10u) | (sig & 0x3ffu);
    }
    return sign | (14u << 10u) | f;
}
static inline uint xenora_f16_frexp_exp(uint h) {
    uint bits = h & 0xffffu;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 31u) { return 0u; }
    if (e == 0u) {
        if (f == 0u) { return 0u; }
        int shift = 0;
        while ((f & 0x400u) == 0u) { f <<= 1u; shift += 1; }
        int exponent = -13 - shift;
        return uint(exponent) & 0xffffu;
    }
    int exponent = int(e) - 14;
    return uint(exponent) & 0xffffu;
}
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = xenora_f16_integral(t0, 0u);
    uint t2 = xenora_f16_integral(t0, 1u);
    uint t3 = xenora_f16_integral(t0, 2u);
    uint t4 = xenora_f16_integral(t0, 3u);
    uint t5 = 0x7fff8001u;
    uint t6 = (uint(as_type<uchar>(char(clamp(int(as_type<short>(ushort(t5 & 0xffffu))), -128, 127)))) | (uint(as_type<uchar>(char(clamp(int(as_type<short>(ushort(t5 >> 16u))), -128, 127)))) << 8u));
    uint t7 = 0x0080ff80u;
    uint t8 = (uint(as_type<uchar>(char(clamp(int(as_type<short>(ushort(t7 & 0xffffu))), -128, 127)))) | (uint(as_type<uchar>(char(clamp(int(as_type<short>(ushort(t7 >> 16u))), -128, 127)))) << 8u));
    uint t9 = xenora_f16_fract(t0);
    uint t10 = xenora_f16_frexp_mant(t0);
    uint t11 = xenora_f16_frexp_exp(t0);
    uint t12 = t1 ^ t2;
    uint t13 = t3 ^ t12;
    uint t14 = t4 ^ t13;
    uint t15 = t6 ^ t14;
    uint t16 = t8 ^ t15;
    uint t17 = t9 ^ t16;
    uint t18 = t10 ^ t17;
    uint t19 = t11 ^ t18;
    output[index] = t19;
}
