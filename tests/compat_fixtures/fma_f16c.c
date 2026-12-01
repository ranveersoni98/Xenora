// SPDX-License-Identifier: GPL-3.0-or-later

// Original FMA3/F16C acceptance fixture. The expected bit patterns are fixed
// consequences of the public instruction definitions for exact finite inputs;
// none is copied from an execution run.

#include <immintrin.h>

typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)
#define CHECK(condition, status) do { if (!(condition)) ExitProcess(status); } while (0)

IMPORT __declspec(noreturn) void ExitProcess(u32 status);

int _fltused = 0;

// Volatile bit inputs keep the acceptance program honest: clang cannot fold
// the intrinsics into immediate-only floating-point arithmetic.
static volatile u32 a32_bits[4] = {
    0x3fc00000u, // 1.5
    0x40000000u, // 2.0
    0xbf000000u, // -0.5
    0x40800000u, // 4.0
};
static volatile u32 b32_bits[4] = {
    0x40000000u, // 2.0
    0x3e800000u, // 0.25
    0xc0800000u, // -4.0
    0x3f000000u, // 0.5
};
static volatile u32 c32_bits[4] = {
    0x3e800000u, // 0.25
    0x3f800000u, // 1.0
    0x40000000u, // 2.0
    0xbf800000u, // -1.0
};

static volatile u64 a64_bits[2] = {
    0x3ff8000000000000ull, // 1.5
    0x4000000000000000ull, // 2.0
};
static volatile u64 b64_bits[2] = {
    0x4000000000000000ull, // 2.0
    0x3fd0000000000000ull, // 0.25
};
static volatile u64 c64_bits[2] = {
    0x3fd0000000000000ull, // 0.25
    0x3ff0000000000000ull, // 1.0
};

static volatile u32 rounding32_bits[3] = {
    0x3f800001u, // 1.0 + 2^-23
    0x3f800001u, // 1.0 + 2^-23
    0xbf800001u, // -(1.0 + 2^-23)
};

static volatile u64 half_words = 0x3800c00040003c00ull;
static volatile u32 roundtrip32_bits[4] = {
    0x3f800000u, // 1.0
    0x40000000u, // 2.0
    0xc0000000u, // -2.0
    0x3f000000u, // 0.5
};

static float float_from_bits(u32 bits) {
    union {
        u32 bits;
        float value;
    } conversion;
    conversion.bits = bits;
    return conversion.value;
}

static double double_from_bits(u64 bits) {
    union {
        u64 bits;
        double value;
    } conversion;
    conversion.bits = bits;
    return conversion.value;
}

static u32 bits_from_float(float value) {
    union {
        u32 bits;
        float value;
    } conversion;
    conversion.value = value;
    return conversion.bits;
}

static u64 bits_from_double(double value) {
    union {
        u64 bits;
        double value;
    } conversion;
    conversion.value = value;
    return conversion.bits;
}

static void load_ps_bits(float *output, volatile u32 *bits) {
    for (int index = 0; index < 4; ++index)
        output[index] = float_from_bits(bits[index]);
}

static void load_pd_bits(double *output, volatile u64 *bits) {
    for (int index = 0; index < 2; ++index)
        output[index] = double_from_bits(bits[index]);
}

static int ps_eq(__m128 value, u32 lane0, u32 lane1, u32 lane2, u32 lane3) {
    float lanes[4];
    _mm_storeu_ps(lanes, value);
    return bits_from_float(lanes[0]) == lane0 && bits_from_float(lanes[1]) == lane1 &&
           bits_from_float(lanes[2]) == lane2 && bits_from_float(lanes[3]) == lane3;
}

static int ps_lane0_eq(__m128 value, u32 lane0) {
    float lanes[4];
    _mm_storeu_ps(lanes, value);
    return bits_from_float(lanes[0]) == lane0;
}

static int pd_eq(__m128d value, u64 lane0, u64 lane1) {
    double lanes[2];
    _mm_storeu_pd(lanes, value);
    return bits_from_double(lanes[0]) == lane0 && bits_from_double(lanes[1]) == lane1;
}

static int pd_lane0_eq(__m128d value, u64 lane0) {
    double lanes[2];
    _mm_storeu_pd(lanes, value);
    return bits_from_double(lanes[0]) == lane0;
}


// clang is allowed to rewrite the mathematically exact negative-subtraction
// intrinsics into sign manipulation plus a positive fused form. These small
// inline-instruction controls keep the negative-subtraction opcode family
// itself present in the acceptance image. AT&T operand order is used: for the
// 213 form below, xmm0 initially holds a, xmm1 holds b and xmm2 holds c, so
// the operation is -(a * b) - c in xmm0.
static void fnmsub213ps_exact(const float *a, const float *b, const float *c, float *out) {
    __asm__ volatile(
        "vmovups (%1), %%xmm0\n\t"
        "vmovups (%2), %%xmm1\n\t"
        "vmovups (%3), %%xmm2\n\t"
        "vfnmsub213ps %%xmm2, %%xmm1, %%xmm0\n\t"
        "vmovups %%xmm0, (%0)"
        :
        : "r"(out), "r"(a), "r"(b), "r"(c)
        : "xmm0", "xmm1", "xmm2", "memory");
}

static void fnmsub213pd_exact(const double *a, const double *b, const double *c, double *out) {
    __asm__ volatile(
        "vmovupd (%1), %%xmm0\n\t"
        "vmovupd (%2), %%xmm1\n\t"
        "vmovupd (%3), %%xmm2\n\t"
        "vfnmsub213pd %%xmm2, %%xmm1, %%xmm0\n\t"
        "vmovupd %%xmm0, (%0)"
        :
        : "r"(out), "r"(a), "r"(b), "r"(c)
        : "xmm0", "xmm1", "xmm2", "memory");
}

void entry(void) {
    float a32_lanes[4];
    float b32_lanes[4];
    float c32_lanes[4];
    double a64_lanes[2];
    double b64_lanes[2];
    double c64_lanes[2];
    load_ps_bits(a32_lanes, a32_bits);
    load_ps_bits(b32_lanes, b32_bits);
    load_ps_bits(c32_lanes, c32_bits);
    load_pd_bits(a64_lanes, a64_bits);
    load_pd_bits(b64_lanes, b64_bits);
    load_pd_bits(c64_lanes, c64_bits);

    const __m128 a32 = _mm_loadu_ps(a32_lanes);
    const __m128 b32 = _mm_loadu_ps(b32_lanes);
    const __m128 c32 = _mm_loadu_ps(c32_lanes);
    const __m128d a64 = _mm_loadu_pd(a64_lanes);
    const __m128d b64 = _mm_loadu_pd(b64_lanes);
    const __m128d c64 = _mm_loadu_pd(c64_lanes);

    // Packed single-precision fused multiply forms. All products and sums are
    // exactly representable, so these bit patterns are independent of fused
    // rounding-order details.
    CHECK(ps_eq(_mm_fmadd_ps(a32, b32, c32), 0x40500000u, 0x3fc00000u,
                0x40800000u, 0x3f800000u), 10);
    CHECK(ps_eq(_mm_fmsub_ps(a32, b32, c32), 0x40300000u, 0xbf000000u,
                0x00000000u, 0x40400000u), 11);
    CHECK(ps_eq(_mm_fnmadd_ps(a32, b32, c32), 0xc0300000u, 0x3f000000u,
                0x00000000u, 0xc0400000u), 12);
    float fnmsub32_lanes[4];
    fnmsub213ps_exact(a32_lanes, b32_lanes, c32_lanes, fnmsub32_lanes);
    CHECK(ps_eq(_mm_loadu_ps(fnmsub32_lanes), 0xc0500000u, 0xbfc00000u,
                0xc0800000u, 0xbf800000u), 13);

    // Packed double-precision fused multiply forms use the same shape in the
    // low two lanes.
    CHECK(pd_eq(_mm_fmadd_pd(a64, b64, c64), 0x400a000000000000ull,
                0x3ff8000000000000ull), 14);
    CHECK(pd_eq(_mm_fmsub_pd(a64, b64, c64), 0x4006000000000000ull,
                0xbfe0000000000000ull), 15);
    CHECK(pd_eq(_mm_fnmadd_pd(a64, b64, c64), 0xc006000000000000ull,
                0x3fe0000000000000ull), 16);
    double fnmsub64_lanes[2];
    fnmsub213pd_exact(a64_lanes, b64_lanes, c64_lanes, fnmsub64_lanes);
    CHECK(pd_eq(_mm_loadu_pd(fnmsub64_lanes), 0xc00a000000000000ull,
                0xbff8000000000000ull), 17);

    // Scalar forms compute their low lane while preserving the upper lanes of
    // the first source. Only the computed lane is part of this vector check.
    CHECK(ps_lane0_eq(_mm_fmadd_ss(a32, b32, c32), 0x40500000u), 18);
    CHECK(pd_lane0_eq(_mm_fmsub_sd(a64, b64, c64), 0x4006000000000000ull), 19);

    // This scalar vector is sensitive to fusion: rounding the multiplication
    // before the subtraction produces 0x34000000, while the single rounding
    // required by FMA produces 0x34000001.
    float rounding_inputs[3];
    for (int index = 0; index < 3; ++index)
        rounding_inputs[index] = float_from_bits(rounding32_bits[index]);
    const __m128 rounding_a = _mm_set_ss(rounding_inputs[0]);
    const __m128 rounding_b = _mm_set_ss(rounding_inputs[1]);
    const __m128 rounding_c = _mm_set_ss(rounding_inputs[2]);
    CHECK(ps_lane0_eq(_mm_fmadd_ss(rounding_a, rounding_b, rounding_c), 0x34000001u), 22);

    // F16C converts the low four binary16 lanes 1.0, 2.0, -2.0 and 0.5 into
    // exact binary32 values, then converts the exact binary32 values back to
    // the original binary16 lane pattern under round-to-nearest-even.
    const __m128i halves = _mm_cvtsi64_si128((long long)half_words);
    const __m128 widened = _mm_cvtph_ps(halves);
    CHECK(ps_eq(widened, 0x3f800000u, 0x40000000u, 0xc0000000u, 0x3f000000u), 20);

    float roundtrip_lanes[4];
    load_ps_bits(roundtrip_lanes, roundtrip32_bits);
    const __m128 roundtrip = _mm_loadu_ps(roundtrip_lanes);
    const __m128i narrowed = _mm_cvtps_ph(roundtrip, _MM_FROUND_TO_NEAREST_INT);
    u16 narrowed_lanes[8];
    _mm_storeu_si128((__m128i *)narrowed_lanes, narrowed);
    CHECK(narrowed_lanes[0] == 0x3c00u && narrowed_lanes[1] == 0x4000u &&
              narrowed_lanes[2] == 0xc000u && narrowed_lanes[3] == 0x3800u,
          21);

    ExitProcess(0);
}
