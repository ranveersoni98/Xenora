// SPDX-License-Identifier: GPL-3.0-or-later

static inline uint xenora_shift_right_jam(uint bits, uint distance)
{
    if (distance == 0u) {
        return bits;
    }
    if (distance >= 32u) {
        return uint(bits != 0u);
    }
    return (bits >> distance) | uint((bits << (32u - distance)) != 0u);
}

static inline uint xenora_f32_pack_rne(uint sign, uint exponent, uint significand) {
    uint mantissa = significand >> 3u;
    uint remainder = significand & 7u;
    if (remainder > 4u || (remainder == 4u && (mantissa & 1u) != 0u)) {
        ++mantissa;
    }
    if ((mantissa & (1u << 24u)) != 0u) {
        mantissa >>= 1u;
        ++exponent;
    }
    if (exponent >= 255u) {
        return sign | 0x7f800000u;
    }
    uint field = exponent == 1u && mantissa < (1u << 23u) ? 0u : exponent;
    return sign | (field << 23u) | (mantissa & 0x007fffffu);
}

static inline uint xenora_lds_f32_add(uint a, uint b) {
    constexpr uint sign_bit = 0x80000000u;
    constexpr uint infinity = 0x7f800000u;
    uint abs_a = a & ~sign_bit;
    uint abs_b = b & ~sign_bit;
    if (abs_a > infinity) { return a | 0x00400000u; }
    if (abs_b > infinity) { return b | 0x00400000u; }
    if (abs_a == infinity) {
        return abs_b == infinity && a != b ? 0xffc00000u : a;
    }
    if (abs_b == infinity) { return b; }
    if ((abs_a | abs_b) == 0u) { return a & b; }

    // Align the smaller magnitude. A bit below the rounding position can
    // only affect the final tie, so reduce all discarded bits to one sticky bit.
    if (abs_a < abs_b) {
        uint swap = a;
        a = b;
        b = swap;
    }
    uint field_a = (a & infinity) >> 23u;
    uint field_b = (b & infinity) >> 23u;
    uint exponent = max(field_a, 1u);
    uint sig_a = ((a & 0x007fffffu) | (field_a == 0u ? 0u : 0x00800000u)) << 3u;
    uint sig_b = ((b & 0x007fffffu) | (field_b == 0u ? 0u : 0x00800000u)) << 3u;
    sig_b = xenora_shift_right_jam(sig_b, exponent - max(field_b, 1u));

    uint significand;
    if (((a ^ b) & sign_bit) == 0u) {
        significand = sig_a + sig_b;
        if ((significand & (1u << 27u)) != 0u) {
            significand = xenora_shift_right_jam(significand, 1u);
            ++exponent;
        }
    } else {
        significand = sig_a - sig_b;
        if (significand == 0u) { return 0u; }
        uint shift = min(uint(clz(significand)) - 5u, exponent - 1u);
        significand <<= shift;
        exponent -= shift;
    }
    return xenora_f32_pack_rne(a & sign_bit, exponent, significand);
}
