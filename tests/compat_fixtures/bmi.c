// SPDX-License-Identifier: GPL-3.0-or-later

// Original BMI1/BMI2 scalar acceptance fixture. The expected values are
// fixed integer consequences of the public instruction definitions, written
// beside the checks; none is copied from an execution run.

#include <immintrin.h>

typedef int i32;
typedef long long i64;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)
#define CHECK(condition, status) do { if (!(condition)) ExitProcess(status); } while (0)

IMPORT __declspec(noreturn) void ExitProcess(u32 status);

// Volatile inputs keep the acceptance program honest: clang cannot fold the
// intrinsics or inline instructions away into immediate-only arithmetic.
static volatile u32 a32 = 0x0f0fu;
static volatile u32 b32 = 0x3333u;
static volatile u32 x32 = 0x12345678u;
static volatile u32 control32 = (16u << 8) | 4u;
static volatile u32 mask32 = 0x00ff00ffu;
static volatile u32 source32 = 0xabcdU;
static volatile u32 shift32 = 17u;
static volatile u32 mul32 = 0xffffffffu;
static volatile i32 signed32 = (i32)0xedcba988u; // -0x12345678

static volatile u64 a64 = 0x0f0f0f0f0f0f0f0full;
static volatile u64 b64 = 0x3333333333333333ull;
static volatile u64 x64 = 0x123456789abcdef0ull;
static volatile u64 control64 = (32ull << 8) | 12ull;
static volatile u64 mask64 = 0x80000000ff0000ffull;
static volatile u64 source64 = 0x123456789abcdefull;
static volatile u64 shift64 = 33ull;
static volatile u64 mul64 = 0xffffffffffffffffull;
static volatile i64 signed64 = (i64)0xfedcba9876543211ull; // -0x123456789abcdef

#define ASM1(name, type, text) \
static type name(type x) { \
    type out; \
    __asm__(text : "=r"(out) : "r"(x)); \
    return out; \
}

ASM1(lzcnt32, u32, "lzcnt %1, %0")
ASM1(lzcnt64, u64, "lzcnt %1, %0")
ASM1(tzcnt32, u32, "tzcnt %1, %0")
ASM1(tzcnt64, u64, "tzcnt %1, %0")
ASM1(rorx32, u32, "rorx $17, %1, %0")
ASM1(rorx64, u64, "rorx $13, %1, %0")
ASM1(blsmsk32, u32, "blsmsk %1, %0")
ASM1(blsmsk64, u64, "blsmsk %1, %0")
ASM1(blsr32, u32, "blsr %1, %0")
ASM1(blsr64, u64, "blsr %1, %0")

#define ASM2(name, type, text) \
static type name(type x, type count) { \
    type out; \
    __asm__(text : "=r"(out) : "r"(x), "r"(count)); \
    return out; \
}

ASM2(bextr32, u32, "bextr %2, %1, %0")
ASM2(bextr64, u64, "bextr %2, %1, %0")
ASM2(bzhi32, u32, "bzhi %2, %1, %0")
ASM2(bzhi64, u64, "bzhi %2, %1, %0")
ASM2(shlx32, u32, "shlx %2, %1, %0")
ASM2(shlx64, u64, "shlx %2, %1, %0")
ASM2(shrx32, u32, "shrx %2, %1, %0")
ASM2(shrx64, u64, "shrx %2, %1, %0")
ASM2(sarx32, i32, "sarx %2, %1, %0")
ASM2(sarx64, i64, "sarx %2, %1, %0")


static u32 mulx32(u32 x, u32 y, u32 *high) {
    u32 low;
    u32 upper;
    __asm__("mulx %3, %1, %0" : "=r"(upper), "=r"(low) : "d"(x), "r"(y));
    *high = upper;
    return low;
}

static u64 mulx64(u64 x, u64 y, u64 *high) {
    u64 low;
    u64 upper;
    __asm__("mulx %3, %1, %0" : "=r"(upper), "=r"(low) : "d"(x), "r"(y));
    *high = upper;
    return low;
}

void entry(void) {

    const u32 v32 = x32;
    const u64 v64 = x64;

    // BMI1, 32-bit: exact bit arithmetic for the fixed inputs above.
    CHECK(_andn_u32(a32, b32) == 0x3030u, 10);
    CHECK(bextr32(v32, control32) == 0x4567u, 11);
    CHECK(_blsi_u32(v32) == 0x8u, 12);
    CHECK(blsmsk32(v32) == 0xfu, 13);
    CHECK(blsr32(v32) == 0x12345670u, 14);
    CHECK(tzcnt32(v32) == 3, 15);
    CHECK(tzcnt32(0) == 32, 16);
    CHECK(lzcnt32(v32) == 3, 17);
    CHECK(lzcnt32(0) == 32, 18);

    // BMI1, 64-bit.
    CHECK(_andn_u64(a64, b64) == 0x3030303030303030ull, 20);
    CHECK(bextr64(v64, control64) == 0x6789abcdull, 21);
    CHECK(_blsi_u64(v64) == 0x10ull, 22);
    CHECK(blsmsk64(v64) == 0x1fu, 23);
    CHECK(blsr64(v64) == 0x123456789abcdee0ull, 24);
    CHECK(tzcnt64(v64) == 4, 25);
    CHECK(tzcnt64(0) == 64, 26);
    CHECK(lzcnt64(v64) == 3, 27);
    CHECK(lzcnt64(0) == 64, 28);

    // BMI2 multiplication: all-ones times all-ones produces high = all-ones
    // minus one and low = one at either width.
    u32 hi32 = 0;
    const u32 lo32 = mulx32(mul32, mul32, &hi32);
    CHECK(hi32 == 0xfffffffeu && lo32 == 1, 30);
    u64 hi64 = 0;
    const u64 lo64 = mulx64(mul64, mul64, &hi64);
    CHECK(hi64 == 0xfffffffffffffffeull && lo64 == 1, 31);

    // Parallel bit deposit and extract. The deposited 32-bit result is
    // 00ab00cd; extracting it through the same mask recovers abcd. The wider
    // mask consumes seventeen low source bits, producing 1cdef on re-extract.
    const u32 dep32 = _pdep_u32(source32, mask32);
    CHECK(dep32 == 0x00ab00cdu, 32);
    CHECK(_pext_u32(dep32, mask32) == 0xabcdu, 33);
    CHECK(_pext_u32(source32, mask32) == 0xcdu, 34);
    const u64 dep64 = _pdep_u64(source64, mask64);
    CHECK(dep64 == 0x80000000cd0000efull, 35);
    CHECK(_pext_u64(dep64, mask64) == 0x1cdefull, 36);
    CHECK(_pext_u64(source64, mask64) == 0x89efull, 37);

    // BMI2 shifts and rotates. The chosen counts are in range, and SARX
    // sign-extends the negative input.
    CHECK(rorx32(v32) == 0x2b3c091au, 40);
    CHECK(rorx64(v64) == 0xf78091a2b3c4d5e6ull, 41);
    CHECK(shlx32(v32, shift32) == 0xacf00000u, 42);
    CHECK(shrx32(v32, shift32) == 0x91au, 43);
    CHECK((u32)sarx32(signed32, shift32) == 0xfffff6e5u, 44);
    CHECK(shlx64(v64, shift64) == 0x3579bde000000000ull, 45);
    CHECK(shrx64(v64, shift64) == 0x91a2b3cull, 46);
    CHECK((u64)sarx64(signed64, shift64) == 0xffffffffff6e5d4cull, 47);

    // BZHI clears bits at and above the low-byte index. Count bits above
    // bit 7 are ignored, counts outside the operand width leave the source
    // unchanged, and zero clears every bit.
    CHECK(bzhi32(v32, 0) == 0, 50);
    CHECK(bzhi32(v32, 4) == 8, 51);
    CHECK(bzhi32(v32, 16) == 0x5678u, 52);
    CHECK(bzhi32(v32, 32) == v32, 53);
    CHECK(bzhi32(v32, 255) == v32, 54);
    CHECK(bzhi32(v32, 0x104u) == 8, 55);
    CHECK(bzhi64(v64, 0) == 0, 56);
    CHECK(bzhi64(v64, 8) == 0xf0ull, 57);
    CHECK(bzhi64(v64, 32) == 0x9abcdef0ull, 58);
    CHECK(bzhi64(v64, 64) == v64, 59);
    CHECK(bzhi64(v64, 255) == v64, 60);
    CHECK(bzhi64(v64, 0x108ull) == 0xf0ull, 61);

    ExitProcess(0);
}
