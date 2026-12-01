// SPDX-License-Identifier: GPL-3.0-or-later

// Original SSE4.2 acceptance fixture. The expected values are fixed integer
// consequences of the public instruction definitions and the standard CRC32C
// check vector, written beside the checks; none is copied from an execution
// run.

#include <nmmintrin.h>

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)
#define CHECK(condition, status) do { if (!(condition)) ExitProcess(status); } while (0)

IMPORT __declspec(noreturn) void ExitProcess(u32 status);

// Volatile inputs keep the acceptance program honest: clang cannot fold the
// intrinsics away into immediate-only arithmetic.
static volatile u8 digits[9] = {'1', '2', '3', '4', '5', '6', '7', '8', '9'};
static volatile u16 first2 = 0x3231u;       // '1', '2' little-endian
static volatile u32 middle4 = 0x36353433u;  // '3' through '6'
static volatile u16 next2 = 0x3837u;        // '7', '8'
static volatile u64 first8 = 0x3837363534333231ull; // '1' through '8'
static volatile u64 greater_left[2] = {5u, 0xffffffffffffffffull}; // 5, -1
static volatile u64 greater_right[2] = {4u, 0u};
static volatile char explicit_needle_bytes[16] = {'d'};
static volatile char explicit_text_bytes[16] = {'x', 'x', 'n', 'e', 'e', 'd', 'l', 'e'};
static volatile char implicit_needle_bytes[16] = {'n', 'e', 'e', 'd', 'l', 'e'};
static volatile char implicit_text_bytes[16] = {'x', 'x', 'n', 'e', 'e', 'd', 'l', 'e'};

static void copy16(char *output, volatile char *input) {
    for (int index = 0; index < 16; ++index)
        output[index] = input[index];
}

void entry(void) {
    // CRC32C of the standard ASCII check vector 123456789, with initial and
    // final XOR of all ones, is e3069283. Three independent reductions use
    // byte-only, word/dword and qword forms; little-endian wide inputs present
    // the same byte stream.
    u32 crc_bytes = 0xffffffffu;
    for (int index = 0; index < 9; ++index)
        crc_bytes = _mm_crc32_u8(crc_bytes, digits[index]);
    CHECK((crc_bytes ^ 0xffffffffu) == 0xe3069283u, 10);

    u32 crc_words = 0xffffffffu;
    crc_words = _mm_crc32_u16(crc_words, first2);
    crc_words = _mm_crc32_u32(crc_words, middle4);
    crc_words = _mm_crc32_u16(crc_words, next2);
    crc_words = _mm_crc32_u8(crc_words, (u8)'9');
    CHECK((crc_words ^ 0xffffffffu) == 0xe3069283u, 11);

    u32 crc_wide = 0xffffffffu;
    crc_wide = _mm_crc32_u64(crc_wide, first8);
    crc_wide = _mm_crc32_u8(crc_wide, (u8)'9');
    CHECK((crc_wide ^ 0xffffffffu) == 0xe3069283u, 12);

    // PCMPGTQ compares signed 64-bit lanes: 5 > 4, while -1 > 0 is false.
    long long left[2];
    long long right[2];
    u64 compared[2];
    for (int index = 0; index < 2; ++index) {
        left[index] = (long long)greater_left[index];
        right[index] = (long long)greater_right[index];
    }
    const __m128i leftv = _mm_loadu_si128((const __m128i *)left);
    const __m128i rightv = _mm_loadu_si128((const __m128i *)right);
    _mm_storeu_si128((__m128i *)compared, _mm_cmpgt_epi64(leftv, rightv));
    CHECK(compared[0] == 0xffffffffffffffffull && compared[1] == 0, 20);

    // PCMPESTRI in unsigned-byte equal-any mode finds the first 'd' in
    // xxneedle at index 5 when both lengths are explicit.
    char explicit_needle[16];
    char explicit_text[16];
    copy16(explicit_needle, explicit_needle_bytes);
    copy16(explicit_text, explicit_text_bytes);
    const __m128i explicit_needle_v = _mm_loadu_si128((const __m128i *)explicit_needle);
    const __m128i explicit_text_v = _mm_loadu_si128((const __m128i *)explicit_text);
    CHECK(_mm_cmpestri(explicit_needle_v, 1, explicit_text_v, 8, 0x00) == 5, 30);

    // PCMPISTRI in unsigned-byte equal-ordered mode finds the implicit-length
    // needle "needle" inside "xxneedle" at index 2.
    char implicit_needle[16];
    char implicit_text[16];
    copy16(implicit_needle, implicit_needle_bytes);
    copy16(implicit_text, implicit_text_bytes);
    const __m128i implicit_needle_v = _mm_loadu_si128((const __m128i *)implicit_needle);
    const __m128i implicit_text_v = _mm_loadu_si128((const __m128i *)implicit_text);
    CHECK(_mm_cmpistri(implicit_needle_v, implicit_text_v, 0x0c) == 2, 31);

    ExitProcess(0);
}
