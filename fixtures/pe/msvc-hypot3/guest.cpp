// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the MSVCP140_2 three-argument norm: exact
// Pythagorean triples, signed zero, infinity overriding NaN, NaN propagation
// and the scaled evaluation that avoids intermediate overflow and underflow.

using u32 = unsigned int;
using u64 = unsigned long long;
using size_t = decltype(sizeof(0));

// The freestanding link has no CRT to publish the floating-point marker.
extern "C" int _fltused = 0;

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) double __std_smf_hypot3(double, double, double);
__declspec(dllimport) float __std_smf_hypot3f(float, float, float);
}

static u64 bits(double x) {
    u64 value;
    __builtin_memcpy(&value, &x, 8);
    return value;
}

static u32 bitsf(float x) {
    u32 value;
    __builtin_memcpy(&value, &x, 4);
    return value;
}

static const double INF = __builtin_huge_val();
static const double NANV = __builtin_nan("");
static const double DBL_MAXV = 1.7976931348623157e308;
static const double DBL_MINV = 2.2250738585072014e-308;

extern "C" void entry() {
    // Exact Pythagorean triples, in double and single precision.
    if (bits(__std_smf_hypot3(3.0, 4.0, 12.0)) != bits(13.0)) ExitProcess(2);
    if (bits(__std_smf_hypot3(1.0, 2.0, 2.0)) != bits(3.0)) ExitProcess(3);
    if (bitsf(__std_smf_hypot3f(3.0f, 4.0f, 12.0f)) != bitsf(13.0f)) ExitProcess(4);
    // Signs and magnitudes are irrelevant to the norm.
    if (bits(__std_smf_hypot3(-3.0, -4.0, -12.0)) != bits(13.0)) ExitProcess(5);

    // Signed zeros: the exact zero is positive.
    if (bits(__std_smf_hypot3(0.0, -0.0, 0.0)) != 0) ExitProcess(6);
    if (bitsf(__std_smf_hypot3f(0.0f, -0.0f, 0.0f)) != 0) ExitProcess(7);

    // Infinity overrides everything, even a NaN input.
    if (bits(__std_smf_hypot3(INF, NANV, 1.0)) != bits(INF)) ExitProcess(8);
    if (bits(__std_smf_hypot3(1.0, 0.0, -INF)) != bits(INF)) ExitProcess(9);
    if (bitsf(__std_smf_hypot3f((float)INF, 0.0f, 1.0f)) != bitsf((float)INF)) ExitProcess(10);

    // NaN inputs propagate quiet.
    double nan_result = __std_smf_hypot3(NANV, 1.0, 1.0);
    if (!(nan_result != nan_result)) ExitProcess(11);
    float nan_resultf = __std_smf_hypot3f(1.0f, (float)NANV, 1.0f);
    if (!(nan_resultf != nan_resultf)) ExitProcess(12);

    // No intermediate overflow: the naive sum of squares overflows for
    // these inputs, the scaled evaluation stays finite and correct.
    double half = DBL_MAXV / 2.0;
    double wide = __std_smf_hypot3(half, half, 0.0);
    if (!(wide > half && wide < DBL_MAXV)) ExitProcess(13);
    double ratio = wide / half;
    if (!(ratio > 1.41 && ratio < 1.42)) ExitProcess(14);

    // No intermediate underflow: the naive sum of squares underflows to zero.
    double narrow = __std_smf_hypot3(DBL_MINV, DBL_MINV, DBL_MINV);
    if (!(narrow > DBL_MINV && narrow < 2.0 * DBL_MINV)) ExitProcess(15);

    // A true overflow answers infinity.
    if (bits(__std_smf_hypot3(DBL_MAXV, DBL_MAXV, DBL_MAXV)) != bits(INF)) ExitProcess(16);

    // Zero-length inputs besides the origin stay exact.
    if (bits(__std_smf_hypot3(0.0, 0.0, 5.0)) != bits(5.0)) ExitProcess(17);

    ExitProcess(0);
}
