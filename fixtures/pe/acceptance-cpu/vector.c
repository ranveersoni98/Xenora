// SPDX-License-Identifier: GPL-3.0-or-later
//
// V1 SSE2, AVX2 and FMA workloads. AVX2 and FMA functions carry their own
// target attribute, so the rest of the guest stays plain x86-64.

#include <immintrin.h>

#include "guest.h"

static __m128i input128(const u64 *in, u32 at) {
    return _mm_set_epi64x((i64)in[at + 1], (i64)in[at]);
}

static void store128(u64 *out, __m128i value) { _mm_storeu_si128((__m128i *)out, value); }

void v1_sse2(const u64 *in, u64 *out) {
    const __m128i a = input128(in, 0);
    const __m128i b = input128(in, 2);
    store128(out + 0, _mm_add_epi8(a, b));
    store128(out + 2, _mm_sub_epi64(a, b));
    store128(out + 4, _mm_subs_epu8(a, b));
    store128(out + 6, _mm_adds_epi16(a, b));
    store128(out + 8, _mm_mullo_epi16(a, b));
    store128(out + 10, _mm_mulhi_epu16(a, b));
    store128(out + 12, _mm_madd_epi16(a, b));
    store128(out + 14, _mm_sad_epu8(a, b));
    store128(out + 16, _mm_packs_epi16(a, b));
    store128(out + 18, _mm_unpacklo_epi8(a, b));
    store128(out + 20, _mm_shuffle_epi32(a, 0x1b));
    store128(out + 22, _mm_slli_epi32(a, 5));
    store128(out + 24, _mm_srai_epi32(b, 7));
    store128(out + 26, _mm_cmpgt_epi8(a, b));
    out[28] = (u64)(u32)_mm_movemask_epi8(a);
    store128(out + 29, _mm_min_epu8(a, b));
    store128(out + 31, _mm_max_epi16(a, b));
    store128(out + 33, _mm_avg_epu8(a, b));

    // Packed single precision on values small enough to round exactly to int.
    const __m128i small = _mm_set_epi32((i32)(in[4] % 4001) - 2000, (i32)(in[5] % 4001) - 2000,
                                        (i32)(in[6] % 4001) - 2000, (i32)(in[7] % 4001) - 2000);
    const __m128 x = _mm_div_ps(_mm_cvtepi32_ps(small), _mm_set1_ps(4.0f));
    const __m128 y = _mm_set_ps(3.0f, -0.5f, 7.25f, 1.5f);
    store128(out + 35, _mm_castps_si128(_mm_add_ps(x, y)));
    store128(out + 37, _mm_castps_si128(_mm_mul_ps(x, y)));
    store128(out + 39, _mm_castps_si128(_mm_div_ps(x, y)));
    store128(out + 41, _mm_castps_si128(_mm_sqrt_ps(_mm_mul_ps(x, x))));
    store128(out + 43, _mm_castps_si128(_mm_min_ps(x, y)));
    store128(out + 45, _mm_castps_si128(_mm_max_ps(x, y)));
    store128(out + 47, _mm_castps_si128(_mm_cmplt_ps(x, y)));
    store128(out + 49, _mm_cvtps_epi32(x));
    store128(out + 51, _mm_cvttps_epi32(x));
    store128(out + 53, _mm_castps_si128(_mm_shuffle_ps(x, y, 0x4e)));
}

#define AVX2 __attribute__((target("avx2")))
#define FMA __attribute__((target("avx2,fma")))

AVX2 static void store256(u64 *out, __m256i value) { _mm256_storeu_si256((__m256i *)out, value); }

AVX2 void v1_avx2(const u64 *in, u64 *out) {
    const __m256i a = _mm256_loadu_si256((const __m256i *)(in + 0));
    const __m256i b = _mm256_loadu_si256((const __m256i *)(in + 4));
    const __m256i order = _mm256_loadu_si256((const __m256i *)(in + 8));
    store256(out + 0, _mm256_add_epi32(a, b));
    store256(out + 4, _mm256_mullo_epi32(a, b));
    store256(out + 8, _mm256_permutevar8x32_epi32(a, order));
    // Counts 0..63 without 256-bit VPAND, which is covered by blocked.c.
    store256(out + 12, _mm256_sllv_epi32(a, _mm256_srli_epi32(b, 26)));
    store256(out + 16, _mm256_srav_epi32(a, _mm256_srli_epi32(b, 26)));
    store256(out + 20, _mm256_shuffle_epi8(a, b));
    store256(out + 24, _mm256_packs_epi32(a, b));
    store256(out + 28, _mm256_cmpgt_epi64(a, b));
    store256(out + 32, _mm256_blendv_epi8(a, b, order));
    const __m256 x = _mm256_cvtepi32_ps(_mm256_srai_epi32(a, 12));
    const __m256 y =
        _mm256_add_ps(_mm256_cvtepi32_ps(_mm256_srai_epi32(b, 16)), _mm256_set1_ps(0.5f));
    store256(out + 36, _mm256_castps_si256(_mm256_add_ps(x, y)));
    store256(out + 40, _mm256_castps_si256(_mm256_div_ps(x, y)));
    store256(out + 44, _mm256_castps_si256(_mm256_permute2f128_ps(x, y, 0x21)));
    store256(out + 48, _mm256_cvtps_epi32(_mm256_mul_ps(y, _mm256_set1_ps(0.25f))));
    store256(out + 52, _mm256_castps_si256(_mm256_blendv_ps(x, y, _mm256_castsi256_ps(order))));
    store128(out + 56, _mm256_extracti128_si256(a, 1));
    out[58] = (u64)(u32)_mm256_movemask_epi8(b);
}

FMA void v1_fma(const u64 *in, u64 *out) {
    // (1 + 2^-23) * (1 - 2^-23) - 1 is -2^-46 when fused and 0 when the product
    // is rounded first.
    volatile float above = 1.0f + 0x1p-23f;
    volatile float below = 1.0f - 0x1p-23f;
    volatile float minus_one = -1.0f;
    const __m128 fused = _mm_fmadd_ss(_mm_set_ss(above), _mm_set_ss(below), _mm_set_ss(minus_one));
    out[0] = bits32(_mm_cvtss_f32(fused));
    volatile double above_d = 1.0 + 0x1p-52;
    volatile double below_d = 1.0 - 0x1p-52;
    volatile double minus_one_d = -1.0;
    const __m128d fused_d =
        _mm_fmadd_sd(_mm_set_sd(above_d), _mm_set_sd(below_d), _mm_set_sd(minus_one_d));
    out[1] = bits64(_mm_cvtsd_f64(fused_d));

    const __m256 a = _mm256_div_ps(
        _mm256_cvtepi32_ps(_mm256_srai_epi32(_mm256_loadu_si256((const __m256i *)(in + 0)), 8)),
        _mm256_set1_ps(7.0f));
    const __m256 b = _mm256_div_ps(
        _mm256_cvtepi32_ps(_mm256_srai_epi32(_mm256_loadu_si256((const __m256i *)(in + 4)), 12)),
        _mm256_set1_ps(11.0f));
    const __m256 c = _mm256_div_ps(
        _mm256_cvtepi32_ps(_mm256_srai_epi32(_mm256_loadu_si256((const __m256i *)(in + 8)), 4)),
        _mm256_set1_ps(13.0f));
    store256(out + 2, _mm256_castps_si256(_mm256_fmadd_ps(a, b, c)));
    store256(out + 6, _mm256_castps_si256(_mm256_fmsub_ps(a, b, c)));
    store256(out + 10, _mm256_castps_si256(_mm256_fnmadd_ps(a, b, c)));
    store256(out + 14, _mm256_castps_si256(_mm256_fnmsub_ps(a, b, c)));
    store256(out + 18, _mm256_castps_si256(_mm256_fmaddsub_ps(a, b, c)));
    store256(out + 22, _mm256_castps_si256(_mm256_fmsubadd_ps(a, b, c)));
    const __m256d da = _mm256_cvtps_pd(_mm256_castps256_ps128(a));
    const __m256d db = _mm256_cvtps_pd(_mm256_castps256_ps128(b));
    const __m256d dc = _mm256_set1_pd(1.0 / 3.0);
    store256(out + 26, _mm256_castpd_si256(_mm256_fmadd_pd(da, db, dc)));
}
