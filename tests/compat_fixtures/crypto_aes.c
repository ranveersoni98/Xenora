// SPDX-License-Identifier: GPL-3.0-or-later

// Original AES-NI/PCLMULQDQ acceptance fixture. The expected AES bytes are
// fixed consequences of the public FIPS 197 finite-field definition and the
// public instruction operation order; the carry-less products are small
// hand-derived binomial products. None is copied from an execution run.

#include <wmmintrin.h>

typedef unsigned char u8;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)
#define CHECK(condition, status) do { if (!(condition)) ExitProcess(status); } while (0)

IMPORT __declspec(noreturn) void ExitProcess(u32 status);

static volatile u8 state_bytes[16] = {
    0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
    0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff
};
static volatile u8 round_key_bytes[16] = {
    0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
    0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10
};
static volatile u8 fips_key_bytes[16] = {
    0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6,
    0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f, 0x3c
};
static volatile u64 mul_left_words[2] = {3u, 0x8000000000000000ull};
static volatile u64 mul_right_words[2] = {3u, 3u};
static volatile u64 ones_words[2] = {0xffffffffffffffffull, 0};

static void copy16(u8 *output, volatile u8 *input) {
    for (int index = 0; index < 16; ++index)
        output[index] = input[index];
}

static u32 same16(__m128i value, const u8 *expected) {
    u8 actual[16];
    _mm_storeu_si128((__m128i *)actual, value);
    for (int index = 0; index < 16; ++index) {
        if (actual[index] != expected[index])
            return 0;
    }
    return 1;
}

static u32 same_product(__m128i value, u64 low, u64 high) {
    u64 actual[2];
    _mm_storeu_si128((__m128i *)actual, value);
    return actual[0] == low && actual[1] == high;
}

void entry(void) {
    u8 state_copy[16];
    u8 round_key_copy[16];
    u8 fips_key_copy[16];
    copy16(state_copy, state_bytes);
    copy16(round_key_copy, round_key_bytes);
    copy16(fips_key_copy, fips_key_bytes);
    const __m128i state = _mm_loadu_si128((const __m128i *)state_copy);
    const __m128i round_key = _mm_loadu_si128((const __m128i *)round_key_copy);
    const __m128i fips_key = _mm_loadu_si128((const __m128i *)fips_key_copy);

    static const u8 expect_enc[16] = {
        0x62, 0x5a, 0xa3, 0xbe, 0x7d, 0xcc, 0x36, 0x99,
        0x53, 0xda, 0x86, 0x6c, 0xa4, 0xbf, 0xb8, 0xb3
    };
    static const u8 expect_enclast[16] = {
        0x62, 0xdf, 0xe9, 0x71, 0x92, 0x45, 0xe5, 0x2c,
        0x3a, 0x1d, 0x29, 0x6d, 0x3d, 0xd6, 0x01, 0xfa
    };
    static const u8 expect_dec[16] = {
        0xdc, 0xc4, 0x45, 0xa6, 0xab, 0xda, 0xf4, 0x87,
        0xf6, 0xd2, 0x8c, 0x3b, 0x15, 0xad, 0x73, 0xa0
    };
    static const u8 expect_declast[16] = {
        0x53, 0xea, 0x27, 0x65, 0x0f, 0x48, 0x54, 0x11,
        0x69, 0x31, 0x2e, 0xe5, 0x51, 0xad, 0xe1, 0x76
    };
    static const u8 expect_imc[16] = {
        0xaa, 0xff, 0x88, 0xdd, 0xee, 0xbb, 0xcc, 0x99,
        0x22, 0x77, 0x00, 0x55, 0x66, 0x33, 0x44, 0x11
    };
    static const u8 expect_key255[16] = {
        0x1b, 0xfc, 0x33, 0xf5, 0x03, 0x33, 0xf5, 0x1b,
        0x4b, 0xc1, 0x28, 0x16, 0x3e, 0x28, 0x16, 0x4b
    };
    static const u8 expect_key1[16] = {
        0x34, 0xe4, 0xb5, 0x24, 0xe5, 0xb5, 0x24, 0x34,
        0x01, 0x8a, 0x84, 0xeb, 0x8b, 0x84, 0xeb, 0x01
    };

    CHECK(same16(_mm_aesenc_si128(state, round_key), expect_enc), 10);
    CHECK(same16(_mm_aesenclast_si128(state, round_key), expect_enclast), 11);
    CHECK(same16(_mm_aesdec_si128(state, round_key), expect_dec), 12);
    CHECK(same16(_mm_aesdeclast_si128(state, round_key), expect_declast), 13);
    CHECK(same16(_mm_aesimc_si128(state), expect_imc), 14);
    CHECK(same16(_mm_aeskeygenassist_si128(state, 255), expect_key255), 15);
    CHECK(same16(_mm_aeskeygenassist_si128(fips_key, 1), expect_key1), 16);

    u64 left_copy[2];
    u64 right_copy[2];
    u64 ones_copy[2];
    for (int index = 0; index < 2; ++index) {
        left_copy[index] = mul_left_words[index];
        right_copy[index] = mul_right_words[index];
        ones_copy[index] = ones_words[index];
    }
    const __m128i left = _mm_loadu_si128((const __m128i *)left_copy);
    const __m128i right = _mm_loadu_si128((const __m128i *)right_copy);
    const __m128i ones = _mm_loadu_si128((const __m128i *)ones_copy);

    // 3 * 3 without carries is 5. A factor of 2^63 shifts that product into
    // bits 63 and 64, split across the low and high result qwords.
    CHECK(same_product(_mm_clmulepi64_si128(left, right, 0x00), 5, 0), 20);
    CHECK(same_product(_mm_clmulepi64_si128(left, right, 0x01), 0x8000000000000000ull, 1), 21);
    CHECK(same_product(_mm_clmulepi64_si128(left, right, 0x10), 5, 0), 22);
    CHECK(same_product(_mm_clmulepi64_si128(left, right, 0x11), 0x8000000000000000ull, 1), 23);
    // Bits other than imm8[0] and imm8[4] are ignored, so 255 selects the
    // same high/high qwords as 0x11.
    CHECK(same_product(_mm_clmulepi64_si128(left, right, 255), 0x8000000000000000ull, 1), 24);
    // The all-ones low/low carry-less square alternates set bits in both halves.
    CHECK(same_product(_mm_clmulepi64_si128(ones, ones, 0x00),
                       0x5555555555555555ull, 0x5555555555555555ull), 25);

    ExitProcess(0);
}
