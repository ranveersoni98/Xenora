// SPDX-License-Identifier: GPL-3.0-or-later
//
// V1 integer, control flow, call, addressing and scalar floating-point
// workloads. The expected results are computed independently by
// tests/acceptance/src/cpu_oracle.rs; keep the two descriptions in step.

#include "guest.h"

static u64 rotl64(u64 v, u32 n) { return (v << (n & 63)) | (v >> (-n & 63)); }
static u32 rotr32(u32 v, u32 n) { return (v >> (n & 31)) | (v << (-n & 31)); }

void v1_integer(const u64 *in, u64 *out) {
    const u64 a = in[0], b = in[1], c = in[2], d = in[3];
    // A positive divisor keeps the signed quotient representable.
    const i64 divisor = (i64)((c & 0x7fffffffULL) | 1);
    out[0] = a + b;
    out[1] = a - b;
    out[2] = a * b;
    out[3] = a / (b | 1);
    out[4] = a % (b | 1);
    out[5] = (u64)((i64)a / divisor);
    out[6] = (u64)((i64)a % divisor);
    out[7] = (u64)(((u128)a * (u128)b) >> 64);
    out[8] = (u64)(((i128)(i64)a * (i128)(i64)b) >> 64);
    out[9] = rotl64(a, (u32)d);
    out[10] = rotr32((u32)b, (u32)d);
    out[11] = (u64)((i64)a >> (d & 63));
    out[12] = a >> (c & 63);
    out[13] = a << (b & 63);
    out[14] = (u64)__builtin_popcountll(a);
    out[15] = __builtin_bswap64(a);
    out[16] = (u64)__builtin_ctzll(b | (1ULL << 63));
    out[17] = (u64)__builtin_clzll(b | 1);
    out[18] = (u64)(u8)(a * 3) | ((u64)(u16)(b - c) << 8) | ((u64)(u32)(c * d) << 24);
    out[19] = (u64)((i64)(i8)a + (i64)(i16)b + (i64)(i32)c);
    const u128 left = ((u128)a << 64) | b;
    const u128 right = ((u128)c << 64) | d;
    out[20] = (u64)((left + right) >> 64);
    out[21] = (u64)(left + right);
    out[22] = (u64)((left - right) >> 64);
    out[23] = (a >> (b & 63)) & 1;
    out[24] = (a | (1ULL << (c & 63))) & ~(1ULL << (d & 63));
}

void v1_branches(const u64 *in, u64 *out) {
    volatile u64 seed = in[0];
    u64 state = seed;
    u64 acc = 0;
    for (u32 i = 0; i < 200; ++i) {
        switch (state & 7) {
        case 0: acc += state >> 3; break;
        case 1: acc ^= state * 31; break;
        case 2: acc = rotl64(acc, 7) + i; break;
        case 3: acc -= i * 1000003ULL; break;
        case 4: acc |= 1ULL << (i & 63); break;
        case 5: acc &= ~(state >> 11); break;
        case 6: acc += acc << 2; break;
        default: acc = ~acc; break;
        }
        state = state * 6364136223846793005ULL + 1442695040888963407ULL;
        state ^= state >> 29;
    }
    // Collatz steps from a bounded odd or even start.
    u64 n = (in[1] % 100000) + 1;
    u64 steps = 0;
    while (n != 1) {
        n = (n & 1) ? 3 * n + 1 : n / 2;
        ++steps;
    }
    // Signed and unsigned comparisons pick different branches.
    u64 order = 0;
    if ((i64)in[2] < (i64)in[3]) order |= 1;
    if (in[2] < in[3]) order |= 2;
    if ((i32)in[2] > (i32)in[3]) order |= 4;
    if ((u32)in[2] >= (u32)in[3]) order |= 8;
    out[0] = acc;
    out[1] = state;
    out[2] = steps;
    out[3] = order;
}

__declspec(noinline) static u64 fib(u64 n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }

__declspec(noinline) static u64 ackermann(u64 m, u64 n) {
    if (m == 0) return n + 1;
    if (n == 0) return ackermann(m - 1, 1);
    return ackermann(m - 1, ackermann(m, n - 1));
}

static u64 op_add(u64 a, u64 b) { return a + b; }
static u64 op_xor(u64 a, u64 b) { return a ^ b; }
static u64 op_mul(u64 a, u64 b) { return a * b + 1; }
static u64 op_sub(u64 a, u64 b) { return a - b; }

typedef u64 (*binary)(u64, u64);
// The table is not const, so calls through it stay indirect.
static binary volatile operations[4] = {op_add, op_xor, op_mul, op_sub};

__declspec(noinline) static u64 ten_arguments(u64 a, u64 b, u64 c, u64 d, u64 e, double f, u64 g,
                                              double h, u32 i, u16 j) {
    return a + 3 * b + 5 * c + 7 * d + 11 * e + (u64)(f * 2.0) + 13 * g + (u64)(h * 4.0) +
           17ULL * i + 19ULL * j;
}

void v1_calls(const u64 *in, u64 *out) {
    out[0] = fib(5 + in[0] % 12);
    out[1] = ackermann(2, in[1] % 32);
    u64 acc = in[2];
    for (u32 i = 0; i < 64; ++i) {
        acc = operations[(acc >> 5) & 3](acc, in[3] + i);
    }
    out[2] = acc;
    out[3] = ten_arguments(in[4], in[5], in[6], in[7], in[8], (double)(in[9] % 1000) / 2.0, in[10],
                           (double)(in[11] % 1000) / 4.0, (u32)in[12], (u16)in[13]);
    // A frame below one page needs no stack probe.
    volatile u64 frame[256];
    for (u32 i = 0; i < 256; ++i) frame[i] = in[i & 15] + i;
    u64 sum = 0;
    for (u32 i = 0; i < 256; ++i) sum = rotl64(sum, 1) ^ frame[255 - i];
    out[4] = sum;
}

static u8 scratch[512];

void v1_addressing(const u64 *in, u64 *out) {
    for (u32 i = 0; i < 512; ++i) {
        scratch[i] = (u8)((in[i % 16] >> (8 * (i % 8))) + i);
    }
    volatile u8 *bytes = scratch;
    u64 acc = 0;
    // Unaligned 16, 32 and 64-bit loads with sign and zero extension.
    for (u32 i = 1; i < 480; i += 13) {
        u16 half;
        u32 word;
        u64 wide;
        __builtin_memcpy(&half, (const u8 *)bytes + i, 2);
        __builtin_memcpy(&word, (const u8 *)bytes + i + 2, 4);
        __builtin_memcpy(&wide, (const u8 *)bytes + i + 6, 8);
        acc += (u64)(i64)(i8)bytes[i] + (u64)(i64)(i16)half + (u64)word + wide;
    }
    out[0] = acc;
    // Base + index * 8 + displacement.
    const u64 index = in[0] % 32;
    u64 element;
    __asm__ volatile("movq 24(%1,%2,8), %0" : "=r"(element) : "r"(scratch), "r"(index));
    out[1] = element;
    // REP STOSB then REP MOVSQ.
    {
        u8 *dst = scratch + 384;
        u64 count = 40;
        __asm__ volatile("rep stosb" : "+D"(dst), "+c"(count) : "a"((u8)in[1]) : "memory");
    }
    {
        u8 *dst = scratch + 448;
        const u8 *src = scratch + 64;
        u64 count = 8;
        __asm__ volatile("rep movsq" : "+D"(dst), "+S"(src), "+c"(count) : : "memory");
    }
    u64 digest = 0xcbf29ce484222325ULL;
    for (u32 i = 0; i < 512; ++i) digest = (digest ^ bytes[i]) * 0x100000001b3ULL;
    out[2] = digest;
    // Locked read-modify-write.
    volatile u64 cell = in[2];
    out[3] = __atomic_fetch_add(&cell, in[3], __ATOMIC_SEQ_CST);
    out[4] = __atomic_exchange_n(&cell, in[4], __ATOMIC_SEQ_CST);
    u64 expected = in[4];
    out[5] = __atomic_compare_exchange_n(&cell, &expected, in[5], 0, __ATOMIC_SEQ_CST,
                                         __ATOMIC_SEQ_CST);
    expected = in[5] + 1;
    out[6] = __atomic_compare_exchange_n(&cell, &expected, in[6], 0, __ATOMIC_SEQ_CST,
                                         __ATOMIC_SEQ_CST);
    out[7] = expected;
    out[8] = cell;
}

void v1_float(const u64 *in, u64 *out) {
    volatile double x = (double)((i64)(in[0] % 2000003) - 1000001) / 997.0;
    volatile double y = (double)((i64)(in[1] % 2000003) - 1000001) / 991.0;
    volatile float fx = (float)x;
    volatile float fy = (float)y;
    out[0] = bits64(x + y);
    out[1] = bits64(x - y);
    out[2] = bits64(x * y);
    out[3] = bits64(x / y);
    out[4] = bits64(__builtin_sqrt(x < 0 ? -x : x));
    out[5] = bits32(fx + fy);
    out[6] = bits32(fx * fy);
    out[7] = bits32(fx / fy);
    out[8] = bits32(__builtin_sqrtf(fx < 0 ? -fx : fx));
    out[9] = (u64)(i64)x;
    out[10] = (u64)(i64)(i32)fy;
    out[11] = (u64)(x < y) | ((u64)(x == y) << 1) | ((u64)(fx > fy) << 2);
    out[12] = bits64(x < y ? x : y);
    out[13] = bits64(x > y ? x : y);
    out[14] = bits64((double)(i64)in[2]);
    out[15] = bits32((float)(i64)in[3]);
    out[16] = bits64((double)fx);
    // Signed zero, infinity, subnormals and the x86 default NaN.
    volatile double zero = 0.0;
    volatile double negative_zero = -0.0;
    volatile double infinity = 1.0 / zero;
    out[17] = bits64(zero + negative_zero);
    out[18] = bits64(negative_zero + negative_zero);
    out[19] = bits64(-1.0 / zero);
    out[20] = bits64(infinity - infinity);
    out[21] = bits64(zero * infinity);
    volatile double minus_one = -1.0;
    out[22] = bits64(__builtin_sqrt(minus_one));
    volatile double tiny = double64(0x0010000000000000ULL); // DBL_MIN
    out[23] = bits64(tiny / 4.0);
    out[24] = bits64(double64(out[23]) * 4.0);
    // A signalling NaN operand is quieted and keeps its payload.
    volatile double signalling = double64(0x7ff0000000000123ULL);
    out[25] = bits64(signalling + 1.0);
}
