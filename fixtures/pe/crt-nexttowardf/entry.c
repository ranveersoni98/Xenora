// SPDX-License-Identifier: GPL-3.0-or-later

typedef unsigned int u32;
typedef unsigned long long u64;

_Static_assert(sizeof(float) == 4 && sizeof(long double) == 8, "Microsoft x64 FP widths");

__declspec(dllimport) float nexttowardf(float, long double);
__declspec(dllimport) int *_errno(void);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
int _fltused;

static u32 step(u32 from, u64 toward) {
    union { u32 bits; float value; } x = {from}, result;
    union { u64 bits; long double value; } y = {toward};
    result.value = nexttowardf(x.value, y.value);
    return result.bits;
}

static int is_nan(u32 bits) {
    return (bits & 0x7fffffffu) > 0x7f800000u;
}

#define CHECK(expr) do { if (!(expr)) ExitProcess(__LINE__); } while (0)

void entry(void) {
    int *error = _errno();
    *error = 7;
    // Both targets narrow to 1.0f, but this operation must still move.
    CHECK(step(0x3f800000, 0x3ff0000000000001ull) == 0x3f800001);
    CHECK(step(0x3f800000, 0x3fefffffffffffffull) == 0x3f7fffff);
    CHECK(step(0x3f800000, 0x3ff0000000000000ull) == 0x3f800000);

    CHECK(step(0, 0x8000000000000000ull) == 0x80000000u);
    CHECK(step(0x80000000u, 0) == 0);
    CHECK(step(0, 1) == 1);
    CHECK(step(0, 0x8000000000000001ull) == 0x80000001u);
    CHECK(step(1, 0) == 0);
    CHECK(step(0x80000001u, 0) == 0x80000000u);
    CHECK(step(0x00800000, 0) == 0x007fffff);
    CHECK(step(0x007fffff, 0x3ff0000000000000ull) == 0x00800000);

    CHECK(step(0x7f800000, 0) == 0x7f7fffff);
    CHECK(step(0xff800000u, 0) == 0xff7fffffu);
    CHECK(step(0x7f800000, 0x7ff0000000000000ull) == 0x7f800000);
    CHECK(step(0xff800000u, 0xfff0000000000000ull) == 0xff800000u);
    CHECK(is_nan(step(0x7f800001, 0)));
    CHECK(is_nan(step(0x3f800000, 0xfff8000000000001ull)));
    CHECK(*error == 7);

    CHECK(step(0x7f7fffff, 0x7ff0000000000000ull) == 0x7f800000);
    CHECK(*error == 34);
    *error = 7;
    CHECK(step(0xff7fffffu, 0xfff0000000000000ull) == 0xff800000u);
    CHECK(*error == 34);
    ExitProcess(0);
}
