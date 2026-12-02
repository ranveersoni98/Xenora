// SPDX-License-Identifier: GPL-3.0-or-later
#include <immintrin.h>

// Win64 ABI: RCX points to 24 input words and RDX to 32 output words.
// The final eight input words select lanes for the full-width permutation.
extern "C" unsigned entry(const int *input, int *output) {
    __m256i mask = _mm256_loadu_si256((const __m256i_u *)(input + 8));
    __m256i a = _mm256_maskload_epi32(input, mask);
    __m256i order = _mm256_loadu_si256((const __m256i_u *)(input + 16));
    __m256i raw = _mm256_loadu_si256((const __m256i_u *)input);
    _mm256_storeu_si256((__m256i_u *)output, a);
    _mm256_maskstore_epi32(output + 8, mask, raw);
    _mm256_storeu_si256((__m256i_u *)(output + 16), _mm256_permutevar8x32_epi32(raw, order));

    __m128i low_mask = _mm_loadu_si128((const __m128i_u *)(input + 8));
    __m128i low = _mm_maskload_epi32(input + 4, low_mask);
    _mm_storeu_si128((__m128i_u *)(output + 24), low);
    _mm_maskstore_epi32(output + 28, low_mask, _mm_loadu_si128((const __m128i_u *)(input + 4)));
    return 0;
}
