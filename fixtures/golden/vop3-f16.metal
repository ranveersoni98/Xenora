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
}static inline uint xenora_f16_add(uint a, uint b) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b)) { return 0x7e00u; }
    if (xenora_f16_inf(a) || xenora_f16_inf(b)) {
        if (xenora_f16_inf(a) && xenora_f16_inf(b) && xenora_f16_sign(a) != xenora_f16_sign(b)) { return 0x7e00u; }
        return xenora_f16_inf(a) ? a : b;
    }
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) {
        return (xenora_f16_sign(a) != 0u && xenora_f16_sign(b) != 0u) ? 0x8000u : 0u;
    }
    if (xenora_f16_zero(a)) { return b; }
    if (xenora_f16_zero(b)) { return a; }
    int ea = xenora_f16_expval(a);
    int eb = xenora_f16_expval(b);
    int e = ea < eb ? ea : eb;
    ulong ma = xenora_f16_mag(a) << uint(ea - e);
    ulong mb = xenora_f16_mag(b) << uint(eb - e);
    bool sa = xenora_f16_sign(a) != 0u;
    bool sb = xenora_f16_sign(b) != 0u;
    if (sa == sb) { return xenora_f16_round(sa ? 1u : 0u, ma + mb, e); }
    if (ma == mb) { return 0u; }
    if (ma > mb) { return xenora_f16_round(sa ? 1u : 0u, ma - mb, e); }
    return xenora_f16_round(sb ? 1u : 0u, mb - ma, e);
}
static inline uint xenora_f16_mul(uint a, uint b) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b)) { return 0x7e00u; }
    bool sign = (xenora_f16_sign(a) != 0u) != (xenora_f16_sign(b) != 0u);
    if (xenora_f16_inf(a) || xenora_f16_inf(b)) {
        if (xenora_f16_zero(a) || xenora_f16_zero(b)) { return 0x7e00u; }
        return sign ? 0xfc00u : 0x7c00u;
    }
    if (xenora_f16_zero(a) || xenora_f16_zero(b)) { return sign ? 0x8000u : 0u; }
    return xenora_f16_round(sign ? 1u : 0u, xenora_f16_mag(a) * xenora_f16_mag(b),
                            xenora_f16_expval(a) + xenora_f16_expval(b));
}
static inline uint xenora_f16_fma(uint a, uint b, uint c) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b) || xenora_f16_nan(c)) { return 0x7e00u; }
    bool psign = (xenora_f16_sign(a) != 0u) != (xenora_f16_sign(b) != 0u);
    if (xenora_f16_inf(a) || xenora_f16_inf(b)) {
        if (xenora_f16_zero(a) || xenora_f16_zero(b)) { return 0x7e00u; }
        if (xenora_f16_inf(c) && (xenora_f16_sign(c) != 0u) != psign) { return 0x7e00u; }
        return psign ? 0xfc00u : 0x7c00u;
    }
    if (xenora_f16_inf(c)) { return c; }
    if (xenora_f16_zero(a) || xenora_f16_zero(b)) {
        return xenora_f16_add(psign ? 0x8000u : 0u, c);
    }
    ulong pm = xenora_f16_mag(a) * xenora_f16_mag(b);
    int pe = xenora_f16_expval(a) + xenora_f16_expval(b);
    if (xenora_f16_zero(c)) { return xenora_f16_round(psign ? 1u : 0u, pm, pe); }
    int ce = xenora_f16_expval(c);
    int e = pe < ce ? pe : ce;
    ulong pv = pm << uint(pe - e);
    ulong cv = xenora_f16_mag(c) << uint(ce - e);
    bool csign = xenora_f16_sign(c) != 0u;
    if (psign == csign) { return xenora_f16_round(psign ? 1u : 0u, pv + cv, e); }
    if (pv == cv) { return 0u; }
    if (pv > cv) { return xenora_f16_round(psign ? 1u : 0u, pv - cv, e); }
    return xenora_f16_round(csign ? 1u : 0u, cv - pv, e);
}
static inline bool xenora_f16_mag_less(uint a, uint b) {
    if (xenora_f16_inf(a)) { return false; }
    if (xenora_f16_inf(b)) { return true; }
    ulong ma = xenora_f16_mag(a);
    ulong mb = xenora_f16_mag(b);
    if (ma == ulong(0) || mb == ulong(0)) { return ma < mb; }
    int ea = xenora_f16_expval(a);
    int eb = xenora_f16_expval(b);
    if (ea == eb) { return ma < mb; }
    if (ea > eb) { return (ma << uint(ea - eb)) < mb; }
    return ma < (mb << uint(eb - ea));
}
static inline bool xenora_f16_less(uint a, uint b) {
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) { return false; }
    bool sa = xenora_f16_sign(a) != 0u;
    bool sb = xenora_f16_sign(b) != 0u;
    if (sa != sb) { return sa; }
    if (sa) { return xenora_f16_mag_less(b, a); }
    return xenora_f16_mag_less(a, b);
}
static inline uint xenora_f16_min(uint a, uint b) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b)) { return 0x7e00u; }
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) { return a | b; }
    return xenora_f16_less(a, b) ? a : b;
}
static inline uint xenora_f16_max(uint a, uint b) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b)) { return 0x7e00u; }
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) { return a & b; }
    return xenora_f16_less(a, b) ? b : a;
}static inline uint xenora_f16_ldexp(uint bits, uint exponent_bits) {
    uint sign = bits & 0x8000u;
    uint raw = (bits >> 10u) & 0x1fu;
    uint fraction = bits & 0x3ffu;
    if (raw == 31u) { return bits; }
    if (raw == 0u && fraction == 0u) { return sign; }
    uint mag = raw == 0u ? fraction : 1024u + fraction;
    int exp = (raw == 0u ? -24 : int(raw) - 25)
        + ((exponent_bits & 0x8000u) != 0u ? int(exponent_bits | 0xffff0000u)
                                          : int(exponent_bits));
    if (exp > 5) { return sign | 0x7c00u; }
    while (mag < 1024u && exp > -24) { mag <<= 1u; exp -= 1; }
    if (mag >= 1024u && exp >= -24) {
        return sign | (uint(exp + 25) << 10u) | (mag - 1024u);
    }
    int shift = -(exp + 24);
    uint q = 0u;
    if (shift == 0) {
        q = mag;
    } else if (shift < 32) {
        q = mag >> uint(shift);
        uint mask = (1u << uint(shift)) - 1u;
        uint remainder = mag & mask;
        uint halfway = 1u << uint(shift - 1);
        if (remainder > halfway || (remainder == halfway && (q & 1u) != 0u)) {
            q += 1u;
        }
    }
    if (q >= 1024u) { return sign | 0x0400u; }
    return sign | q;
}
static inline uint xenora_f16_med3(uint a, uint b, uint c) {
    uint high = xenora_f16_max(xenora_f16_max(a, b), c);
    if (high == a) { return xenora_f16_max(b, c); }
    if (high == b) { return xenora_f16_max(a, c); }
    return xenora_f16_max(a, b);
}
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = 0x3c003c00u;
    uint t2 = xenora_f16_add(((t0) & 0xffffu), ((t1) & 0xffffu));
    uint t3 = xenora_f16_add(((t0) & 0xffffu), (((t1) & 0xffffu)) ^ 0x8000u);
    uint t4 = xenora_f16_add(((t1) & 0xffffu), (((t0) & 0xffffu)) ^ 0x8000u);
    uint t5 = xenora_f16_mul(((t0) & 0xffffu), ((t1) & 0xffffu));
    uint t6 = 0x38003800u;
    uint t7 = xenora_f16_fma((t0) & 0xffffu, (t1) & 0xffffu, (t6) & 0xffffu);
    uint t8 = 0x3c003c00u;
    uint t9 = 0x38003800u;
    uint t10 = xenora_f16_fma((t0) & 0xffffu, (t8) & 0xffffu, (t9) & 0xffffu);
    uint t11 = xenora_f16_max(((t0) & 0xffffu), ((t1) & 0xffffu));
    uint t12 = xenora_f16_min(((t0) & 0xffffu), ((t1) & 0xffffu));
    uint t13 = ((t0) & 0xffffu) | (((t1) & 0xffffu) << 16u);
    uint t14 = 0x00040004u;
    uint t15 = xenora_f16_ldexp((t0) & 0xffffu, (t14) & 0xffffu);
    uint t16 = xenora_f16_min(xenora_f16_min((t0) & 0xffffu, (t1) & 0xffffu), (t8) & 0xffffu);
    uint t17 = xenora_f16_max(xenora_f16_max((t0) & 0xffffu, (t1) & 0xffffu), (t8) & 0xffffu);
    uint t18 = xenora_f16_med3((t0) & 0xffffu, (t1) & 0xffffu, (t8) & 0xffffu);
    uint t19 = t8 ^ t9;
    uint t20 = t4 ^ t19;
    uint t21 = t5 ^ t20;
    uint t22 = t7 ^ t21;
    uint t23 = t10 ^ t22;
    uint t24 = t11 ^ t23;
    uint t25 = t12 ^ t24;
    uint t26 = t13 ^ t25;
    uint t27 = t15 ^ t26;
    uint t28 = t16 ^ t27;
    uint t29 = t17 ^ t28;
    uint t30 = t18 ^ t29;
    output[index] = t30;
}
