// SPDX-License-Identifier: GPL-3.0-or-later
#include <windows.h>

enum { LIMIT = 32767, UTF8_PAIRS = 20000, SUPPLEMENTARY_PAIRS = 16384 };
static char input[3 * (LIMIT + 1) + 1];
static char narrow[3 * LIMIT + 2];
static WCHAR wide[LIMIT + 2];
static const char name[] = "XENORA_ANSI_LIMIT";
static const WCHAR wide_name[] = L"XENORA_ANSI_LIMIT";

static void repeat(const char *unit, unsigned width, unsigned count) {
    for (unsigned i = 0; i < count; ++i)
        for (unsigned byte = 0; byte < width; ++byte)
            input[i * width + byte] = unit[byte];
    input[count * width] = 0;
}

static int seed(void) {
    return SetEnvironmentVariableA(name, "prior") != 0;
}

static int retained(void) {
    return GetEnvironmentVariableA(name, narrow, sizeof narrow) == 5 &&
           narrow[0] == 'p' && narrow[1] == 'r' && narrow[2] == 'i' &&
           narrow[3] == 'o' && narrow[4] == 'r' && narrow[5] == 0 &&
           GetEnvironmentVariableW(wide_name, wide, sizeof wide / sizeof *wide) == 5 &&
           wide[0] == L'p' && wide[1] == L'r' && wide[2] == L'i' &&
           wide[3] == L'o' && wide[4] == L'r' && wide[5] == 0;
}

static int accepted_ascii_limit(void) {
    repeat("A", 1, LIMIT);
    if (!SetEnvironmentVariableA(name, input))
        return 0;
    if (GetEnvironmentVariableA(name, narrow, sizeof narrow) != LIMIT ||
        GetEnvironmentVariableW(wide_name, wide, sizeof wide / sizeof *wide) != LIMIT ||
        narrow[LIMIT] != 0 || wide[LIMIT] != 0)
        return 0;
    for (unsigned i = 0; i < LIMIT; ++i)
        if (narrow[i] != 'A' || wide[i] != L'A')
            return 0;
    return 1;
}

static int rejected(const char *unit, unsigned width, unsigned count) {
    if (!seed())
        return 0;
    repeat(unit, width, count);
    const BOOL published = SetEnvironmentVariableA(name, input);
    return !published && retained();
}

static int accepted_multibyte(const char *encoded, unsigned width,
                              unsigned count, WCHAR unit) {
    const DWORD bytes = width * count;
    repeat(encoded, width, count);
    if (!SetEnvironmentVariableA(name, input))
        return 0;
    if (ExpandEnvironmentStringsA("%XENORA_ANSI_LIMIT%", NULL, 0) != bytes + 1 ||
        ExpandEnvironmentStringsA("%XENORA_ANSI_LIMIT%", narrow, sizeof narrow) != bytes + 1 ||
        GetEnvironmentVariableW(wide_name, wide, sizeof wide / sizeof *wide) != count ||
        narrow[bytes] != 0 || wide[count] != 0)
        return 0;
    for (unsigned i = 0; i < bytes; ++i)
        if (narrow[i] != input[i])
            return 0;
    for (unsigned i = 0; i < count; ++i)
        if (wide[i] != unit)
            return 0;
    return 1;
}

static int deleted(void) {
    if (!seed() || !SetEnvironmentVariableA(name, NULL))
        return 0;
    return GetEnvironmentVariableA(name, narrow, sizeof narrow) == 0 &&
           GetEnvironmentVariableW(wide_name, wide, sizeof wide / sizeof *wide) == 0;
}

int main(void) {
    // Store each result before continuing so every case runs independently.
    unsigned failures = !accepted_ascii_limit();
    failures |= !rejected("B", 1, LIMIT + 1) << 1;
    failures |= !rejected("C", 1, 2 * LIMIT) << 2;
    failures |= !accepted_multibyte("\xc3\xa9", 2, UTF8_PAIRS, 0x00e9) << 3;
    // U+1F642 decodes to two UTF-16 units, so this input has 32,768 units.
    failures |= !rejected("\xf0\x9f\x99\x82", 4, SUPPLEMENTARY_PAIRS) << 4;
    failures |= !deleted() << 5;
    failures |= !accepted_multibyte("\xe4\xb8\x80", 3, LIMIT, 0x4e00) << 6;
    failures |= !rejected("\xe4\xb8\x80", 3, LIMIT + 1) << 7;
    return (int)failures;
}
