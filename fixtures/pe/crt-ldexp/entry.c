// SPDX-License-Identifier: GPL-3.0-or-later

__declspec(dllimport) double ldexp(double value, int exponent);
__declspec(dllimport) int *_errno(void);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned status);

// The compiler references the Microsoft CRT floating-point marker.
int _fltused;

_Static_assert(sizeof(double) == 8, "binary64 double");
_Static_assert(sizeof(unsigned long long) == 8, "64-bit bit pattern");

union binary64 {
    double value;
    unsigned long long bits;
};

enum { ERRNO_SENTINEL = 22, UCRT_ERANGE = 34 };

void entry(void) {
    static const struct {
        unsigned long long input;
        int scale;
        unsigned long long expected;
        int expected_errno;
    } cases[] = {
        {0x7fefffffffffffffULL, 1, 0x7ff0000000000000ULL, UCRT_ERANGE},
        {0xffefffffffffffffULL, 1, 0xfff0000000000000ULL, UCRT_ERANGE},
        {0x3ff8000000000000ULL, 4, 0x4038000000000000ULL, ERRNO_SENTINEL},
        {0x7fefffffffffffffULL, 0, 0x7fefffffffffffffULL, ERRNO_SENTINEL},
        {0x0010000000000000ULL, -1, 0x0008000000000000ULL, ERRNO_SENTINEL},
        {0x8000000000000000ULL, 1000, 0x8000000000000000ULL, ERRNO_SENTINEL},
        {0x7ff0000000000000ULL, 1, 0x7ff0000000000000ULL, ERRNO_SENTINEL},
        {0xfff0000000000000ULL, 1, 0xfff0000000000000ULL, ERRNO_SENTINEL},
        {0x7ff8000000001234ULL, 1, 0x7ff8000000001234ULL, ERRNO_SENTINEL},
    };

    volatile int *const guest_errno = _errno();
    unsigned errno_failures = 0;
    for (unsigned i = 0; i < sizeof(cases) / sizeof(*cases); ++i) {
        *guest_errno = ERRNO_SENTINEL;
        const union binary64 input = {.bits = cases[i].input};
        const union binary64 result = {.value = ldexp(input.value, cases[i].scale)};
        if (result.bits != cases[i].expected)
            ExitProcess(16 + i);
        if (*guest_errno != cases[i].expected_errno)
            errno_failures |= 1u << (i < 2 ? i : 2);
    }
    ExitProcess(errno_failures);
}
