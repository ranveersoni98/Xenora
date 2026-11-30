// SPDX-License-Identifier: GPL-3.0-or-later

// Original AMD64 guest for the modern UCRT floating-point rounding-mode
// services. The conversion checks use the architectural CVTSD2SI operation:
// unlike an ordinary C cast, it follows the rounding control in MXCSR. The
// volatile assembly conversion helper keeps the compiler from reusing a
// result across a service call: each check architecturally executes CVTSD2SI
// again.

typedef unsigned int u32;
extern "C" __declspec(dllimport) int fegetround();
extern "C" __declspec(dllimport) int fesetround(int);
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);

// The freestanding image has no CRT startup object to define this marker.
extern "C" int _fltused = 0;

// Windows SDK 10 version 14393 and later fenv.h values, as Microsoft's
// fegetround/fesetround documentation lists them.
enum {
    FE_TONEAREST = 0x000,
    FE_DOWNWARD = 0x100,
    FE_UPWARD = 0x200,
    FE_TOWARDZERO = 0x300,
};

// MXCSR bits 14:13 hold the same two-bit rounding-control encoding the x86
// architecture defines: nearest, down, up and toward zero.
static const u32 ROUNDING_CONTROL = 0x6000;

static u32 read_mxcsr() {
    return __builtin_ia32_stmxcsr();
}

static void write_mxcsr(u32 value) {
    __builtin_ia32_ldmxcsr(value);
}

static int convert(double value) {
    int result;
    __asm__ volatile("cvtsd2si %1, %0" : "=r"(result) : "x"(value));
    return result;
}

#define CHECK(expression)                \
    do {                                 \
        if (!(expression))               \
            ExitProcess((u32)__LINE__); \
    } while (0)

#ifdef XENORA_INVALID_CONTROL

void entry() {
    static const int invalid[] = {
        -1, 1, 0x0ff, 0x101, 0x201, 0x301, 0x400, 0x500, 0x1000, 0x10000, 0x7fffffff,
    };

    CHECK(fegetround() == FE_TONEAREST);
    for (u32 index = 0; index < sizeof(invalid) / sizeof(invalid[0]); ++index) {
        const u32 before = read_mxcsr();
        CHECK(fesetround(invalid[index]) != 0);
        CHECK(fegetround() == FE_TONEAREST);
        CHECK(read_mxcsr() == before);
    }

    const u32 nearest_state = read_mxcsr();
    write_mxcsr((nearest_state & ~ROUNDING_CONTROL) | (1u << 13));
    CHECK(fegetround() == FE_DOWNWARD);
    for (u32 index = 0; index < sizeof(invalid) / sizeof(invalid[0]); ++index) {
        const u32 before = read_mxcsr();
        CHECK(fesetround(invalid[index]) != 0);
        CHECK(fegetround() == FE_DOWNWARD);
        CHECK(read_mxcsr() == before);
    }
    CHECK(convert(1.5) == 1);
    CHECK(convert(-1.5) == -2);

    CHECK(fesetround(FE_TONEAREST) == 0);
    CHECK(fegetround() == FE_TONEAREST);
    CHECK(convert(1.5) == 2);
    ExitProcess(0);
}

#else

void entry() {
    static const struct {
        int mode;
        int half;
        int two_half;
        int minus_half;
        int minus_two_half;
    } modes[] = {
        // CVTSD2SI of +/-1.5 and +/-2.5. Ties go to the even integer only in
        // the nearest mode; the signs separate downward from toward zero.
        {FE_TONEAREST, 2, 2, -2, -2},
        {FE_DOWNWARD, 1, 2, -2, -3},
        {FE_UPWARD, 2, 3, -1, -2},
        {FE_TOWARDZERO, 1, 2, -1, -2},
    };

    CHECK(fegetround() == FE_TONEAREST);

    // A direct architectural write must be what the query reads: the answer
    // is not a service-private copy of the environment.
    const u32 original = read_mxcsr();
    write_mxcsr((original & ~ROUNDING_CONTROL) | (2u << 13));
    CHECK(fegetround() == FE_UPWARD);
    CHECK(fesetround(FE_TONEAREST) == 0);
    CHECK(fegetround() == FE_TONEAREST);
    CHECK((read_mxcsr() & ROUNDING_CONTROL) == 0);

    // Set every masked exception flag once. Setting a mode must change only
    // the two rounding-control bits; the conversions cannot make these sticky
    // flags reappear accidentally because they never clear them.
    write_mxcsr((original & ~ROUNDING_CONTROL) | 0x3f);
    for (u32 index = 0; index < sizeof(modes) / sizeof(modes[0]); ++index) {
        const u32 before = read_mxcsr();
        CHECK(fesetround(modes[index].mode) == 0);
        const u32 after = read_mxcsr();
        CHECK((after & ROUNDING_CONTROL) == ((u32)modes[index].mode >> 8) << 13);
        CHECK((after & ~ROUNDING_CONTROL) == (before & ~ROUNDING_CONTROL));
        CHECK(fegetround() == modes[index].mode);
        CHECK(convert(1.5) == modes[index].half);
        CHECK(convert(2.5) == modes[index].two_half);
        CHECK(convert(-1.5) == modes[index].minus_half);
        CHECK(convert(-2.5) == modes[index].minus_two_half);
    }

    CHECK(fesetround(FE_TONEAREST) == 0);
    CHECK(fegetround() == FE_TONEAREST);
    CHECK(convert(1.5) == 2);
    CHECK(convert(-2.5) == -2);

    // Restoration has already been checked. Leave this process in a
    // non-default mode so a later fresh launch proves that no environment
    // leaks through the host runtime.
    CHECK(fesetround(FE_DOWNWARD) == 0);
    CHECK(fegetround() == FE_DOWNWARD);
    ExitProcess(0);
}

#endif
