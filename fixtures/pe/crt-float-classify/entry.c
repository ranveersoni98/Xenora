// SPDX-License-Identifier: GPL-3.0-or-later

// Original AMD64 guest. Use integer encodings so the compiler never performs
// floating-point arithmetic on the signaling NaNs or signed zero.
typedef unsigned int u32;
typedef unsigned long long u64;

// The freestanding image has no CRT startup object to define this marker.
int _fltused = 0;


#define IMPORT __declspec(dllimport)
IMPORT short _fdtest(float *);
IMPORT short _dtest(double *);
IMPORT int _fdsign(float);
IMPORT __declspec(noreturn) void ExitProcess(u32);

_Static_assert(sizeof(float) == 4 && sizeof(double) == 8 && sizeof(short) == 2 && sizeof(int) == 4,
               "Win64 classifier argument and return widths");

enum { SUBNORMAL = -2, NORMAL = -1, ZERO = 0, INFINITE = 1, NAN = 2 };
static const struct {
    u32 bits;
    short classification;
} single[] = {
    {0x00000000, ZERO},       {0x80000000, ZERO},
    {0x00000001, SUBNORMAL},  {0x80000001, SUBNORMAL},
    {0x007fffff, SUBNORMAL},  {0x807fffff, SUBNORMAL},
    {0x00800000, NORMAL},     {0x80800000, NORMAL},
    {0x3f800000, NORMAL},     {0xbf800000, NORMAL},
    {0x7f7fffff, NORMAL},     {0xff7fffff, NORMAL},
    {0x7f800000, INFINITE},   {0xff800000, INFINITE},
    {0x7fc00001, NAN},        {0xffc00001, NAN}, // quiet
    {0x7f800001, NAN},        {0xff800001, NAN}, // signaling
};
static const struct {
    u64 bits;
    short classification;
} twice[] = {
    {0x0000000000000000ull, ZERO},       {0x8000000000000000ull, ZERO},
    {0x0000000000000001ull, SUBNORMAL},  {0x8000000000000001ull, SUBNORMAL},
    {0x000fffffffffffffull, SUBNORMAL},  {0x800fffffffffffffull, SUBNORMAL},
    {0x0010000000000000ull, NORMAL},     {0x8010000000000000ull, NORMAL},
    {0x3ff0000000000000ull, NORMAL},     {0xbff0000000000000ull, NORMAL},
    {0x7fefffffffffffffull, NORMAL},     {0xffefffffffffffffull, NORMAL},
    {0x7ff0000000000000ull, INFINITE},   {0xfff0000000000000ull, INFINITE},
    {0x7ff8000000000001ull, NAN},        {0xfff8000000000001ull, NAN}, // quiet
    {0x7ff0000000000001ull, NAN},        {0xfff0000000000001ull, NAN}, // signaling
};

#define ENTRIES(array) (sizeof(array) / sizeof((array)[0]))

void entry(void) {
    for (u32 index = 0; index < ENTRIES(single); ++index) {
        union { u32 bits; float value; } input = {.bits = single[index].bits};
        if (_fdtest(&input.value) != single[index].classification ||
            input.bits != single[index].bits)
            ExitProcess(20 + index);
        if ((_fdsign(input.value) != 0) != (single[index].bits >> 31 != 0))
            ExitProcess(50 + index);
    }
    for (u32 index = 0; index < ENTRIES(twice); ++index) {
        union { u64 bits; double value; } input = {.bits = twice[index].bits};
        if (_dtest(&input.value) != twice[index].classification ||
            input.bits != twice[index].bits)
            ExitProcess(80 + index);
    }
    ExitProcess(0);
}
