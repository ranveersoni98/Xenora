// SPDX-License-Identifier: GPL-3.0-or-later

typedef unsigned int u32;

__declspec(dllimport) float atanf(float);
__declspec(dllimport) float cbrtf(float);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
int _fltused;

typedef union { u32 bits; float value; } Float;

static int near(u32 result, u32 expected) {
    return result >= expected - 1 && result <= expected + 1;
}

#define BITS_OF(call, input) ((Float){.value = call(((Float){.bits = (input)}).value)}.bits)
#define CHECK(expr) do { if (!(expr)) ExitProcess(__LINE__); } while (0)

void entry(void) {
    // Binary32 references for pi/4, pi/2, and the cube root of 2.
    CHECK(near(BITS_OF(atanf, 0x3f800000), 0x3f490fdb));
    CHECK(near(BITS_OF(atanf, 0xbf800000), 0xbf490fdb));
    CHECK(near(BITS_OF(atanf, 0x7f800000), 0x3fc90fdb));
    CHECK(near(BITS_OF(atanf, 0xff800000), 0xbfc90fdb));
    CHECK(BITS_OF(atanf, 0) == 0);
    CHECK(BITS_OF(atanf, 0x80000000) == 0x80000000);

    CHECK(near(BITS_OF(cbrtf, 0x40000000), 0x3fa14518));
    CHECK(BITS_OF(cbrtf, 0x41000000) == 0x40000000); // 8 -> 2
    CHECK(BITS_OF(cbrtf, 0xc1d80000) == 0xc0400000); // -27 -> -3
    CHECK(BITS_OF(cbrtf, 0) == 0);
    CHECK(BITS_OF(cbrtf, 0x80000000) == 0x80000000);
    CHECK(BITS_OF(cbrtf, 0x7f800000) == 0x7f800000);
    CHECK(BITS_OF(cbrtf, 0xff800000) == 0xff800000);

    // Xenora preserves an input NaN's sign and payload while quieting it.
    CHECK(BITS_OF(atanf, 0xff800015) == 0xffc00015);
    CHECK(BITS_OF(atanf, 0x7fc01234) == 0x7fc01234);
    CHECK(BITS_OF(cbrtf, 0xff800015) == 0xffc00015);
    CHECK(BITS_OF(cbrtf, 0x7fc01234) == 0x7fc01234);
    ExitProcess(0);
}
