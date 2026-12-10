/// Bit set in the `[[buffer(2)]]` fault word when an active lane's explicit LOD
/// is not a whole mip level of the bound texture (the reference's `InvalidLod`).
pub const SAMPLE_FAULT_LOD: u32 = 1;
/// Bit set in the fault word when an active lane's coordinate is NaN or
/// infinite (the reference's `NonFiniteCoordinates`).
pub const SAMPLE_FAULT_COORDINATES: u32 = 2;

/// MSL helpers for guide-exact binary32 MED3 selection. All comparisons are
/// integer tests on the raw bits, so they do not depend on Metal floating-point
/// modes or NaN behavior. The zero-canonical key also makes +0 equal -0 in the
/// guide's MAX3 source-position tests.
const MED3_F32_HELPERS: &str = "static inline bool xenora_f32_nan(uint x) {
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
";

/// MSL conversion for Xenora's bounded RGBA8 typed-store contract. The input
/// is clamped, scaled and rounded to nearest-even; the result is nudged into
/// the `[q, q+0.5)` interval so Metal's texture-write conversion produces the
/// same byte whether its native final conversion rounds toward zero or nearest.
const IMAGE_STORE_HELPERS: &str = "static inline float xenora_store_unorm8(uint bits) {\n    float value = clamp(as_type<float>(bits), 0.0f, 1.0f) * 255.0f;\n    float byte = rint(value);\n    return byte >= 255.0f ? 1.0f : (byte + 0.25f) * (1.0f / 255.0f);\n}\n";
const IMAGE_STORE_FAULT_BOUNDS: u32 = 1;
const IMAGE_STORE_FAULT_DATA: u32 = 2;

/// MSL helpers for the sample domain check. Both compare raw bits, so the
/// check does not depend on the compiler's floating-point mode. A whole level
/// is -0.0 or the exact binary32 value of a level below `levels`, the domain
/// `xenora_ref::texture_sampling::lod_to_mip` accepts.
const SAMPLE_DOMAIN_HELPERS: &str = "static inline bool xenora_finite(uint bits) {\n    return (bits & 0x7f800000u) != 0x7f800000u;\n}\nstatic inline bool xenora_whole_level(uint bits, uint levels) {\n    if (bits == 0x80000000u) { return true; }\n    for (uint level = 0u; level < levels; ++level) {\n        if (bits == as_type<uint>(float(level))) { return true; }\n    }\n    return false;\n}\nstatic inline uint xenora_power2_mip(uint bits, uint levels) {\n    if ((bits & 0x80000000u) != 0u) { return 0xffffffffu; }\n    if ((bits & 0x7f800000u) == 0x7f800000u) { return 0xffffffffu; }\n    if ((bits & 0x7fffffffu) == 0u) { return 0xffffffffu; }\n    if ((bits & 0x007fffffu) != 0u) { return 0xffffffffu; }\n    int exponent = int((bits >> 23u) & 0xffu) - 127;\n    if (exponent < 0) { return 0u; }\n    if (uint(exponent) >= levels) { return 0xffffffffu; }\n    return uint(exponent);\n}\n";

/// MSL helpers for the integer CLAMP saturation of the packed forms (guide
/// 6.5, printed page 48): signed and unsigned 16-bit saturation of an exact
/// integer result.
pub(crate) const PACKED_SAT_HELPERS: &str = "static inline uint xenora_sat_i16(int v) {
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
";

/// MSL helpers for the integer dot products (guide 12.10, printed pages
/// 164-165). Every lane is extracted with masks and sign-extended by an
/// unsigned multiply by an all-ones mask, then the products and the 32-bit
/// accumulator are added with wrapping `uint` arithmetic. No floating-point
/// operation is involved, so Metal math modes cannot change the result.
pub(crate) const DOT_HELPERS: &str = "static inline uint xenora_sext16(uint v) {
    return (v & 0xffffu) | (0xffff0000u * ((v >> 15u) & 1u));
}
static inline uint xenora_sext8(uint v) {
    return (v & 0xffu) | (0xffffff00u * ((v >> 7u) & 1u));
}
static inline uint xenora_sext4(uint v) {
    return (v & 0xfu) | (0xfffffff0u * ((v >> 3u) & 1u));
}
static inline uint xenora_dot2_i16(uint a, uint b, uint c) {
    return xenora_sext16(a) * xenora_sext16(b)
        + xenora_sext16(a >> 16u) * xenora_sext16(b >> 16u) + c;
}
static inline uint xenora_dot2_u16(uint a, uint b, uint c) {
    return (a & 0xffffu) * (b & 0xffffu) + (a >> 16u) * (b >> 16u) + c;
}
static inline uint xenora_dot4_i8(uint a, uint b, uint c) {
    return xenora_sext8(a) * xenora_sext8(b)
        + xenora_sext8(a >> 8u) * xenora_sext8(b >> 8u)
        + xenora_sext8(a >> 16u) * xenora_sext8(b >> 16u)
        + xenora_sext8(a >> 24u) * xenora_sext8(b >> 24u) + c;
}
static inline uint xenora_dot4_u8(uint a, uint b, uint c) {
    return (a & 0xffu) * (b & 0xffu)
        + ((a >> 8u) & 0xffu) * ((b >> 8u) & 0xffu)
        + ((a >> 16u) & 0xffu) * ((b >> 16u) & 0xffu)
        + ((a >> 24u) & 0xffu) * ((b >> 24u) & 0xffu) + c;
}
static inline uint xenora_dot8_i4(uint a, uint b, uint c) {
    return xenora_sext4(a) * xenora_sext4(b)
        + xenora_sext4(a >> 4u) * xenora_sext4(b >> 4u)
        + xenora_sext4(a >> 8u) * xenora_sext4(b >> 8u)
        + xenora_sext4(a >> 12u) * xenora_sext4(b >> 12u)
        + xenora_sext4(a >> 16u) * xenora_sext4(b >> 16u)
        + xenora_sext4(a >> 20u) * xenora_sext4(b >> 20u)
        + xenora_sext4(a >> 24u) * xenora_sext4(b >> 24u)
        + xenora_sext4(a >> 28u) * xenora_sext4(b >> 28u) + c;
}
static inline uint xenora_dot8_u4(uint a, uint b, uint c) {
    return (a & 0xfu) * (b & 0xfu)
        + ((a >> 4u) & 0xfu) * ((b >> 4u) & 0xfu)
        + ((a >> 8u) & 0xfu) * ((b >> 8u) & 0xfu)
        + ((a >> 12u) & 0xfu) * ((b >> 12u) & 0xfu)
        + ((a >> 16u) & 0xfu) * ((b >> 16u) & 0xfu)
        + ((a >> 20u) & 0xfu) * ((b >> 20u) & 0xfu)
        + ((a >> 24u) & 0xfu) * ((b >> 24u) & 0xfu)
        + ((a >> 28u) & 0xfu) * ((b >> 28u) & 0xfu) + c;
}
";

/// MSL helpers for the binary16 rounding-to-integral forms (guide 12.8,
/// printed page 148): the printed trunc/floor/ceil/round-to-nearest-even
/// pseudocode evaluated exactly on the binary16 fields.
const F16_ROUNDING_HELPERS: &str =
    "static inline uint xenora_f16_from_integer(uint sign, uint magnitude) {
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
";

/// MSL helper for the packed binary32-to-binary16 conversion with
/// round-toward-zero (guide 12.7, printed page 135).
const PKRTZ_HELPERS: &str = "static inline uint xenora_f32_to_f16_rtz(uint bits) {
    uint sign = bits >> 31u;
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) {
        if (f != 0u) { return 0x7e00u; }
        return (sign << 15u) | 0x7c00u;
    }
    if (e == 0u) { return sign << 15u; }
    int eu = int(e) - 127;
    if (eu > 15) { return (sign << 15u) | 0x7c00u; }
    uint sig = f | 0x800000u;
    if (eu >= -14) {
        uint e16 = uint(eu + 15);
        uint mant = (sig >> 13u) & 0x3ffu;
        return (sign << 15u) | (e16 << 10u) | mant;
    }
    int shift = -eu - 1;
    uint value = shift >= 32 ? 0u : (sig >> uint(shift));
    return (sign << 15u) | (value & 0xffffu);
}
static inline uint xenora_pkrtz_f16(uint first, uint second) {
    return xenora_f32_to_f16_rtz(first) | (xenora_f32_to_f16_rtz(second) << 16u);
}
";

/// MSL helpers for the binary16 fractional part and free-exponent forms (guide
/// 12.8, printed pages 148-149): the exact residual rounded once through the
/// shared binary16 round kernel, the normalized binary significant and the
/// two's-complement free exponent.
const F16_FRACT_HELPERS: &str = "static inline uint xenora_f16_fract(uint h) {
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
";

/// MSL helpers for the binary32 fractional part and free-exponent forms (guide
/// 12.8, printed page 148): the exact residual rounded once through an
/// integer-only binary32 round-to-nearest-even kernel, the normalized binary
/// significant and the two's-complement free exponent.
const F32_FRACT_HELPERS: &str =
    "static inline uint xenora_f32_from_parts(uint sign, ulong mag, int exp) {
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
";

/// MSL helpers for the binary32-to-integer and 4-bit offset conversions
/// (guide 12.8, printed pages 138-139): truncation toward zero, saturation of
/// out-of-range values and infinity, NaN to zero, and the exact 4-bit table.
const FLOAT_INT_HELPERS: &str = "static inline uint xenora_f32_to_i32(uint bits) {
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
";

/// MSL helpers for the packed binary16 forms (guide 12.10, printed page 164).
///
/// Every operation is implemented with integer code on the binary16 bits: the
/// significand and exponent are unpacked, the exact result is formed in 64-bit
/// integers, and one round-to-nearest-even step produces the binary16 bits. The
/// pinned modes are the guide's half-precision round-to-nearest-even and
/// allow-denormals settings (guide 6.4, printed page 47), so no Metal
/// floating-point operation or math mode can change the result. NaN operands
/// and NaN results are outside the verified domain (the CPU references refuse
/// them); the kernels still return a canonical quiet NaN for them.
/// MSL classification and round-to-nearest-even helpers for binary16 values: sign, magnitude, exponent, NaN/infinity/zero tests and the shared rounding kernel.
const F16_CLASSIFY_HELPERS: &str = "static inline bool xenora_f16_nan(uint h) {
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
}";

/// MSL exact binary16 arithmetic helpers (add, multiply, fused multiply-add, ordered compare, minimum and maximum) built on the classification/rounding block.
const F16_LDEXP_HELPERS: &str =
    "static inline uint xenora_f16_ldexp(uint bits, uint exponent_bits) {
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
";

/// MSL helpers for the packed binary16 forms: per-half negate and selection, the [0.0, 1.0] clamp and the two- and three-source packed templates.
const F16_ARITHMETIC_HELPERS: &str = "static inline uint xenora_f16_add(uint a, uint b) {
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
}";

const F16_MED3_HELPERS: &str = "static inline uint xenora_f16_med3(uint a, uint b, uint c) {
    uint high = xenora_f16_max(xenora_f16_max(a, b), c);
    if (high == a) { return xenora_f16_max(b, c); }
    if (high == b) { return xenora_f16_max(a, c); }
    return xenora_f16_max(a, b);
}
";

const F16_PACKED_HELPERS: &str = "static inline uint xenora_f16_neg(uint v, uint neg) {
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
}";

/// MSL integer-only binary16/binary32 and binary16/integer conversion helpers (guide 12.8).
const F16_CONVERSION_HELPERS: &str = "static inline uint xenora_f16_to_f32(uint h) {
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
}";

/// MSL 16-bit integer to binary16 helpers; they use the shared rounding kernel from the classification block.
const F16_INTEGER_HELPERS: &str = "static inline uint xenora_u16_to_f16(uint v) {
    return xenora_f16_round(0u, ulong(v & 0xffffu), 0);
}
static inline uint xenora_i16_to_f16(uint v) {
    uint bits = v & 0xffffu;
    uint sign = bits & 0x8000u;
    ulong mag = sign != 0u ? ulong((~bits + 1u) & 0xffffu) : ulong(bits);
    return xenora_f16_round(sign, mag, 0);
}";

/// The synthetic binding ABI load that may provide descriptor register `slot`.
fn descriptor_load(slot: usize) -> Option<(usize, u32, &'static str)> {
    match slot {
        8..=11 => Some((8, 0x0, "s_buffer_load_dwordx4 s[8:11], s[0:3], 0x0")),
        12..=15 => Some((12, 0x10, "s_buffer_load_dwordx4 s[12:15], s[0:3], 0x10")),
        16..=19 => Some((16, 0x20, "s_buffer_load_dwordx4 s[16:19], s[0:3], 0x20")),
        _ => None,
    }
}

/// Forget the provenance of a descriptor register after any other write.
fn clear_descriptor_origin(origins: &mut [Option<u32>; 128], register: usize) {
    if (8..20).contains(&register) {
        origins[register] = None;
    }
}

/// Every image sample reads the three synthetic descriptor loads in order.
fn verify_descriptor_provenance(
    origins: &[Option<u32>; 128],
    offset: usize,
) -> Result<(), CompileError> {
    for (slot, origin) in origins.iter().enumerate().take(20).skip(8) {
        let (base, expected_offset, expected) =
            descriptor_load(slot).expect("descriptor registers are contiguous");
        debug_assert_eq!(base, 8 + ((slot - 8) / 4) * 4);
        if *origin != Some(expected_offset) {
            return Err(CompileError::DescriptorProvenance {
                offset,
                register: slot as u8,
                expected,
            });
        }
    }
    Ok(())
}

/// Every typed image load reads only the two synthetic resource-descriptor loads;
/// no sampler descriptor exists in the instruction encoding.
fn verify_load_descriptor_provenance(
    origins: &[Option<u32>; 128],
    offset: usize,
) -> Result<(), CompileError> {
    for (slot, origin) in origins.iter().enumerate().take(16).skip(8) {
        let (_, expected_offset, expected) =
            descriptor_load(slot).expect("resource descriptor registers are contiguous");
        if *origin != Some(expected_offset) {
            return Err(CompileError::DescriptorProvenance {
                offset,
                register: slot as u8,
                expected,
            });
        }
    }
    Ok(())
}

type PendingDsReturn = Option<(usize, [Option<Value>; 4])>;
