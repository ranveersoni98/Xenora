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
}static inline uint xenora_f16_neg(uint v, uint neg) {
    return neg != 0u ? (v ^ 0x8000u) : v;
}
static inline uint xenora_f16_pick(uint v, uint high) {
    return high != 0u ? (v >> 16u) : (v & 0xffffu);
}
static inline uint xenora_f16_clamp01(uint v) {
    uint raised = xenora_f16_max(0x0000u, v);
    return xenora_f16_min(0x3c00u, raised);
}
static inline uint xenora_pk_f16_add(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint low = xenora_f16_add(al, bl);
    uint high = xenora_f16_add(ah, bh);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}
static inline uint xenora_pk_f16_mul(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint low = xenora_f16_mul(al, bl);
    uint high = xenora_f16_mul(ah, bh);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}
static inline uint xenora_pk_f16_min(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint low = xenora_f16_min(al, bl);
    uint high = xenora_f16_min(ah, bh);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}
static inline uint xenora_pk_f16_max(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint low = xenora_f16_max(al, bl);
    uint high = xenora_f16_max(ah, bh);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}
static inline uint xenora_pk_f16_fma(uint a, uint b, uint c, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint cl = xenora_f16_neg(xenora_f16_pick(c, (sel_lo >> 2u) & 1u), (lo >> 2u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint ch = xenora_f16_neg(xenora_f16_pick(c, (sel_hi >> 2u) & 1u), (hi >> 2u) & 1u);
    uint low = xenora_f16_fma(al, bl, cl);
    uint high = xenora_f16_fma(ah, bh, ch);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}static inline uint xenora_sat_i16(int v) {
    int clamped = v < -32768 ? -32768 : (v > 32767 ? 32767 : v);
    return uint(as_type<ushort>(short(clamped)));
}
static inline uint xenora_sat_u16(ulong v) {
    return v > ulong(65535) ? 65535u : uint(v);
}
static inline uint xenora_sat_u16_signed(long v) {
    if (v < 0) { return 0u; }
    return v > 65535 ? 65535u : uint(v);
}
kernel void xenora_compute(
    device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]],
    uint index [[thread_position_in_grid]]) {
    uint t0 = input[index];
    uint t1 = 0x3c01b2a1u;
    uint t2 = 0x80017bffu;
    uint t3 = (uint(xenora_sat_i16(int(as_type<short>(ushort(ushort(t0 >> 16u)))) + int(as_type<short>(ushort(ushort(t1)))))) | (uint(xenora_sat_i16(int(as_type<short>(ushort(ushort(t0)))) + int(as_type<short>(ushort(ushort(t1 >> 16u)))))) << 16u));
    uint t4 = (uint(ushort(ushort(t3) - ushort(t1 >> 16u))) | (uint(ushort(ushort(t3 >> 16u) - ushort(t1))) << 16u));
    uint t5 = (uint(xenora_sat_i16(int(as_type<short>(ushort(ushort(t4 >> 16u)))) * int(as_type<short>(ushort(ushort(t0 >> 16u)))) + int(as_type<short>(ushort(ushort(t1)))))) | (uint(xenora_sat_i16(int(as_type<short>(ushort(ushort(t4)))) * int(as_type<short>(ushort(ushort(t0 >> 16u)))) + int(as_type<short>(ushort(ushort(t1 >> 16u)))))) << 16u));
    uint t6 = (uint(ushort(uint(ushort(t4)) << (ushort(t0 >> 16u) & 0xfu))) | (uint(ushort(uint(ushort(t4 >> 16u)) << (ushort(t0) & 0xfu))) << 16u));
    uint t7 = (uint((ushort(t6 >> 16u) < ushort(t1 >> 16u) ? ushort(t6 >> 16u) : ushort(t1 >> 16u))) | (uint((ushort(t6) < ushort(t1) ? ushort(t6) : ushort(t1))) << 16u));
    uint t8 = xenora_pk_f16_add(t7, t1, 0u, 0u, 1u, 6u, 1u);
    uint t9 = xenora_pk_f16_mul(t8, t2, 1u, 0u, 2u, 5u, 1u);
    uint t10 = xenora_pk_f16_fma(t9, t1, t2, 4u, 1u, 2u, 5u, 1u);
    uint t11 = t3 ^ t4;
    uint t12 = t5 ^ t11;
    uint t13 = t6 ^ t12;
    uint t14 = t7 ^ t13;
    uint t15 = t8 ^ t14;
    uint t16 = t9 ^ t15;
    uint t17 = t10 ^ t16;
    output[index] = t17;
}
