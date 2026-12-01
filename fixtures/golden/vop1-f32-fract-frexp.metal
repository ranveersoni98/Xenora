#include <metal_stdlib>
using namespace metal;
static inline uint xenora_f32_from_parts(uint sign, ulong mag, int exp) {
    if (mag == 0ul) { return sign; }
    int h = 63 - clz(mag);
    int e = exp + h;
    if (e > 127) { return sign | 0x7f800000u; }
    if (e >= -126) {
        int drop = h - 23;
        ulong mant;
        if (drop > 0) {
            uint d = uint(drop);
            mant = mag >> d;
            ulong rem = mag & ((1ul << d) - 1ul);
            ulong mid = 1ul << (d - 1u);
            if (rem > mid || (rem == mid && (mant & 1ul) == 1ul)) { mant += 1ul; }
        } else {
            mant = mag << uint(-drop);
        }
        if (mant == (1ul << 24)) { mant >>= 1; e += 1; }
        if (e > 127) { return sign | 0x7f800000u; }
        return sign | (uint(e + 127) << 23) | (uint(mant) & 0x7fffffu);
    }
    int shift = exp + 149;
    if (shift < 0 || shift >= 64) { return sign; }
    ulong value = mag >> uint(shift);
    if (shift > 0) {
        ulong rem = mag & ((1ul << uint(shift)) - 1ul);
        ulong mid = 1ul << uint(shift - 1);
        if (rem > mid || (rem == mid && (value & 1ul) == 1ul)) { value += 1ul; }
    }
    return sign | uint(value);
}
static inline uint xenora_f32_fract(uint bits) {
    uint sign = bits >> 31u;
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) { return 0x7fc00000u; }
    if (e == 0u) {
        if (f == 0u) { return 0u; }
        if (sign == 0u) { return bits; }
        return 0x3f800000u;
    }
    int eu = int(e) - 127;
    if (eu >= 23) { return 0u; }
    ulong mag = ulong(f | 0x800000u);
    if (sign == 0u) {
        if (eu < 0) { return bits; }
        uint drop = uint(23 - eu);
        ulong rem = mag & ((1ul << drop) - 1ul);
        if (rem == 0ul) { return 0u; }
        return xenora_f32_from_parts(0u, rem, eu - 23);
    }
    if (eu <= -26) { return 0x3f800000u; }
    uint drop = uint(23 - eu);
    ulong rem = mag & ((1ul << drop) - 1ul);
    if (rem == 0ul) { return 0u; }
    ulong residual = (1ul << drop) - rem;
    return xenora_f32_from_parts(0u, residual, eu - 23);
}
static inline uint xenora_f32_frexp_mant(uint bits) {
    uint sign = bits & 0x80000000u;
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) { return bits; }
    if (e == 0u) {
        if (f == 0u) { return bits; }
        uint sig = f;
        while ((sig & 0x800000u) == 0u) { sig <<= 1u; }
        return sign | (126u << 23u) | (sig & 0x7fffffu);
    }
    return sign | (126u << 23u) | f;
}
static inline uint xenora_f32_frexp_exp(uint bits) {
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) { return 0u; }
    if (e == 0u) {
        if (f == 0u) { return 0u; }
        int shift = 0;
        while ((f & 0x800000u) == 0u) { f <<= 1u; shift += 1; }
        return uint(-125 - shift);
    }
    return uint(int(e) - 126);
}
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = xenora_f32_fract(t0);
    uint t2 = xenora_f32_frexp_mant(t0);
    uint t3 = xenora_f32_frexp_exp(t0);
    uint t4 = t1 ^ t2;
    uint t5 = t3 ^ t4;
    output[index] = t5;
}
