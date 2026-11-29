// SPDX-License-Identifier: GPL-3.0-or-later
// Original binary32 vectors derived from the Microsoft CRT contracts.

#include <stddef.h>

__declspec(dllimport) long lroundf(float value);
__declspec(dllimport) float modff(float value, float *integer);
__declspec(dllimport) float remainderf(float dividend, float divisor);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned status);

// Clang references this Microsoft CRT marker when emitting floating-point code.
int _fltused;

_Static_assert(sizeof(float) == 4, "Win64 binary32 storage");
_Static_assert(sizeof(long) == 4, "Win64 long return width");
_Static_assert(sizeof(unsigned) == 4, "32-bit object representations");

union binary32 {
    float value;
    unsigned bits;
};

static float from_bits(unsigned bits) {
    return (union binary32){.bits = bits}.value;
}

static unsigned to_bits(float value) {
    return (union binary32){.value = value}.bits;
}

static void check_lroundf(void) {
    static const struct {
        unsigned input;
        long expected;
    } cases[] = {
        {0x3effffffu, 0},               // Greatest binary32 value below +0.5
        {0xbeffffffu, 0},               // Negative of the same value
        {0x3f000000u, 1},               // +0.5
        {0xbf000000u, -1},              // -0.5
        {0x40200000u, 3},               // +2.5
        {0xc0200000u, -3},              // -2.5
        {0x80000000u, 0},               // -0 converts to integer zero
        {0x4effffffu, 2147483520L},     // Largest binary32 value below LONG_MAX
        {0xcf000000u, -2147483647L - 1} // LONG_MIN
    };
    for (unsigned i = 0; i < sizeof cases / sizeof cases[0]; ++i) {
        if (lroundf(from_bits(cases[i].input)) != cases[i].expected) {
            ExitProcess(0x10u + i);
        }
    }
}

struct guarded_float {
    volatile unsigned before;
    float integer;
    volatile unsigned after;
};

_Static_assert(offsetof(struct guarded_float, integer) == 4, "leading guard position");
_Static_assert(offsetof(struct guarded_float, after) == 8, "trailing guard position");

static void check_modff(void) {
    static const struct {
        unsigned input;
        unsigned fraction;
        unsigned integer;
    } cases[] = {
        {0x40300000u, 0x3f400000u, 0x40000000u}, // +2.75 = +2 + 0.75
        {0xc0300000u, 0xbf400000u, 0xc0000000u}, // -2.75 = -2 - 0.75
        {0xbf400000u, 0xbf400000u, 0x80000000u}, // -0.75, integer -0
        {0xc0000000u, 0x80000000u, 0xc0000000u}, // -2, fraction -0
        {0x80000000u, 0x80000000u, 0x80000000u}, // -0 in both fields
        {0x00000000u, 0x00000000u, 0x00000000u}, // +0 in both fields
        {0x80000001u, 0x80000001u, 0x80000000u}, // Negative minimum subnormal
    };
    for (unsigned i = 0; i < sizeof cases / sizeof cases[0]; ++i) {
        struct guarded_float output = {0x13579bdfu, 17.0f, 0x2468ace0u};
        float fraction = modff(from_bits(cases[i].input), &output.integer);
        if (to_bits(fraction) != cases[i].fraction ||
            to_bits(output.integer) != cases[i].integer ||
            output.before != 0x13579bdfu || output.after != 0x2468ace0u) {
            ExitProcess(0x20u + i);
        }
    }
}

static void check_remainderf(void) {
    static const struct {
        float dividend;
        float divisor;
        unsigned expected;
    } cases[] = {
        {3.0f, 2.0f, 0xbf800000u},  // n = 2, remainder -1
        {5.0f, 2.0f, 0x3f800000u},  // n = 2, remainder +1
        {-3.0f, 2.0f, 0x3f800000u}, // n = -2, remainder +1
        {3.0f, -2.0f, 0xbf800000u}, // Changing divisor sign keeps the remainder
        {4.0f, 2.0f, 0x00000000u},  // Zero has the dividend's sign
        {-4.0f, 2.0f, 0x80000000u},
        {0x1p100f, 3.0f, 0x3f800000u}, // 2^100 leaves residue 1 modulo 3
    };
    for (unsigned i = 0; i < sizeof cases / sizeof cases[0]; ++i) {
        if (to_bits(remainderf(cases[i].dividend, cases[i].divisor)) != cases[i].expected) {
            ExitProcess(0x30u + i);
        }
    }
    // A zero divisor yields a quiet NaN. Its sign and payload are unspecified.
    if ((to_bits(remainderf(1.0f, 0.0f)) & 0x7fc00000u) != 0x7fc00000u) {
        ExitProcess(0x37u);
    }
}

void entry(void) {
    check_lroundf();
    check_modff();
    check_remainderf();
    ExitProcess(0);
}
