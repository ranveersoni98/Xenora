// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest exercising UCRT strtod through the documented conversion
// API set: decimal and hexadecimal exact bits, input consumption, the end
// pointer, no conversion and the zero/infinity range controls.
using u32 = unsigned int;
using u64 = unsigned long long;

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) double strtod(const char*, char**);
__declspec(dllimport) int* _errno();
}
extern "C" int _fltused = 0;

static_assert(sizeof(double) == 8, "Microsoft x64 double width");

static u64 bits(double value) {
    union {
        double input;
        u64 bits;
    } convert = {value};
    return convert.bits;
}

static u32 length(const char* text) {
    u32 count = 0;
    while (text[count] != 0) ++count;
    return count;
}

[[maybe_unused]] static bool nan_bits(u64 value) {
    return (value & 0x7ff0'0000'0000'0000ull) == 0x7ff0'0000'0000'0000ull &&
           (value & 0x000f'ffff'ffff'ffffull) != 0;
}

static void expect(const char* text, u64 expected, u32 end, u32 code) {
    char* stop = nullptr;
    const u64 actual = bits(strtod(text, &stop));
    if (actual != expected) ExitProcess(code);
    if (stop != text + end) ExitProcess(code + 1);
}

[[maybe_unused]] static void expect_marked(const char* text, u64 expected, u32 code) {
    expect(text, expected, length(text) - 1, code);
}

extern "C" void entry() {
#if defined(XENORA_CONTROL_ROUNDING)
    // The exact input is half an ulp above 1.0 and must tie down to the even
    // 1.0. This control exits successfully only for the adjacent one-ulp-up
    // answer, so the expected nonzero exit is the rounding boundary itself.
    const char text[] = "0x1.00000000000008p0";
    char* stop = nullptr;
    const u64 actual = bits(strtod(text, &stop));
    if (stop != text + length(text)) ExitProcess(70);
    if (actual != 0x3ff0'0000'0000'0000ull && actual != 0x3ff0'0000'0000'0001ull) {
        ExitProcess(71);
    }
    if (actual == 0x3ff0'0000'0000'0001ull) ExitProcess(0);
    ExitProcess(90);
#elif defined(XENORA_CONTROL_END)
    // A malformed binary exponent is not part of the subject: conversion ends
    // at p. This control exits successfully only when the malformed exponent
    // introducer and sign were consumed instead.
    const char text[] = "0x1p+!";
    char* stop = nullptr;
    const u64 actual = bits(strtod(text, &stop));
    if (actual != 0x3ff0'0000'0000'0000ull) ExitProcess(72);
    if (stop != text + 3 && stop != text + 5) ExitProcess(73);
    if (stop == text + 5) ExitProcess(0);
    ExitProcess(91);
#else
    int* error = _errno();
    *error = 7;

    // Decimal conversion, including all six C-locale whitespace bytes and
    // exact input consumption. The first answer is exactly -123.75.
    expect_marked(" \t\n\v\f\r-12.375e1!", 0xc05e'f000'0000'0000ull, 10);
    expect("9007199254740993", 0x4340'0000'0000'0000ull, 16, 20);
    expect("2.2250738585072011e-308", 0x000f'ffff'ffff'ffffull, 23, 30);
    expect("2.2250738585072012e-308", 0x0010'0000'0000'0000ull, 23, 40);
    expect("1e+!", 0x3ff0'0000'0000'0000ull, 1, 50);
    expect("1.5e", 0x3ff8'0000'0000'0000ull, 3, 60);
    expect_marked(".5!", 0x3fe0'0000'0000'0000ull, 70);
    expect_marked("4.!", 0x4010'0000'0000'0000ull, 80);

    // Hexadecimal conversion and nearest-even rounding. UCRT accepts the
    // exponent-less form; Microsoft's own example is 0x1a converting to 26.
    expect_marked("+0x1.8p+2!", 0x4018'0000'0000'0000ull, 90);
    expect_marked("0x1a!", 0x403a'0000'0000'0000ull, 100);
    expect("0x.8", 0x3fe0'0000'0000'0000ull, 4, 110);
    expect("0x1p+!", 0x3ff0'0000'0000'0000ull, 3, 120);
    expect("0x!", 0, 1, 130);
    expect("0x1.00000000000008p0", 0x3ff0'0000'0000'0000ull, 20, 140);
    expect("0x1.00000000000008001p0", 0x3ff0'0000'0000'0001ull, 23, 150);
    expect("0x1.00000000000018p0", 0x3ff0'0000'0000'0002ull, 20, 160);

    // Infinity and NaN spellings. The NaN payload is implementation-defined;
    // the guest checks its NaN shape and sign rather than one payload.
    expect_marked("-INFINITY!", 0xfff0'0000'0000'0000ull, 170);
    expect("infin", 0x7ff0'0000'0000'0000ull, 3, 180);
    {
        const char text[] = "-nan(abc_1)!";
        char* stop = nullptr;
        const u64 actual = bits(strtod(text, &stop));
        if (!nan_bits(actual) || (actual & 0x8000'0000'0000'0000ull) == 0) ExitProcess(190);
        if (stop != text + 11) ExitProcess(191);
    }
    {
        const char text[] = "nan(abc";
        char* stop = nullptr;
        const u64 actual = bits(strtod(text, &stop));
        if (!nan_bits(actual) || (actual & 0x8000'0000'0000'0000ull) != 0) ExitProcess(192);
        if (stop != text + 3) ExitProcess(193);
    }

    // A null end pointer is valid and conversion leaves errno unchanged.
    if (bits(strtod("0x1.8p2", nullptr)) != 0x4018'0000'0000'0000ull) ExitProcess(194);
    if (*error != 7) ExitProcess(195);

    // No conversion answers positive zero and the original string address,
    // even after leading whitespace or a sign.
    {
        const char text[] = "  !";
        char* stop = nullptr;
        if (bits(strtod(text, &stop)) != 0 || stop != text) ExitProcess(200);
    }
    {
        const char text[] = "-x";
        char* stop = nullptr;
        if (bits(strtod(text, &stop)) != 0 || stop != text) ExitProcess(201);
    }
    if (*error != 7) ExitProcess(202);

    // Range controls: overflow answers signed infinity and a nonzero input
    // rounded to zero answers signed zero; both write ERANGE. Exact zero does
    // not. A representable subnormal converts exactly.
    *error = 7;
    expect("1e309", 0x7ff0'0000'0000'0000ull, 5, 210);
    if (*error != 34) ExitProcess(212);
    *error = 7;
    expect("-1e309", 0xfff0'0000'0000'0000ull, 6, 220);
    if (*error != 34) ExitProcess(222);
    *error = 7;
    expect("1e-999", 0, 6, 230);
    if (*error != 34) ExitProcess(232);
    *error = 7;
    expect("-1e-999", 0x8000'0000'0000'0000ull, 7, 240);
    if (*error != 34) ExitProcess(242);
    *error = 7;
    expect("0e-999", 0, 6, 250);
    if (*error != 7) ExitProcess(252);
    expect("0x1p-1074", 1, 9, 260);
    if (*error != 7) ExitProcess(262);
    expect("0x1p-1075", 0, 9, 270);
    if (*error != 34) ExitProcess(272);

    ExitProcess(0);
#endif
}
