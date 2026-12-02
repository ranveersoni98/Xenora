// SPDX-License-Identifier: GPL-3.0-or-later
#include <immintrin.h>

// Win64 ABI: RCX points to 24 input words and RDX to 32 output words.
// The caller supplies floating-point bit patterns and signed mask words.
unsigned entry(const float *input, float *output) {
    __m256i mask = _mm256_loadu_si256((const __m256i_u *)(input + 8));
    __m256 a = _mm256_maskload_ps(input, mask);
    __m256 b = _mm256_loadu_ps(input + 16);
    _mm256_storeu_ps(output, a);
    _mm256_maskstore_ps(output + 8, mask, b);
    _mm256_storeu_ps(output + 16, _mm256_permute2f128_ps(a, b, 0x21));

    __m128i low_mask = _mm_loadu_si128((const __m128i_u *)(input + 8));
    __m128 low = _mm_maskload_ps(input + 4, low_mask);
    _mm_storeu_ps(output + 24, low);
    _mm_maskstore_ps(output + 28, low_mask, _mm_loadu_ps(input + 20));
    return 0;
}
