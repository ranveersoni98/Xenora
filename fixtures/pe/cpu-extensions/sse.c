// SPDX-License-Identifier: GPL-3.0-or-later
#include <emmintrin.h>

// Win64 ABI: RCX points to eight input words and RDX to thirteen output words.
unsigned entry(const unsigned *input, unsigned *output) {
    __m128i a = _mm_loadu_si128((const __m128i_u *)(input + 0));
    __m128i b = _mm_loadu_si128((const __m128i_u *)(input + 4));
    _mm_storeu_si128((__m128i_u *)(output + 0), _mm_add_epi32(a, b));
    _mm_storeu_si128((__m128i_u *)(output + 4), _mm_shuffle_epi32(a, 0x1b));
    _mm_storeu_si128((__m128i_u *)(output + 8), _mm_cmpgt_epi32(a, b));
    output[12] = (unsigned)_mm_movemask_ps(_mm_castsi128_ps(a));
    return 0;
}
