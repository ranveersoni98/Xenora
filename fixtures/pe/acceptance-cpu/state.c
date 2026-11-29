// SPDX-License-Identifier: GPL-3.0-or-later
//
// V1 architectural state transitions, controlled faults and the dispatcher.

#include <xmmintrin.h>

#include "guest.h"

int _fltused = 0;

static i64 convert_current(double value) {
    i64 result;
    __asm__ volatile("cvtsd2siq %1, %0" : "=r"(result) : "x"(value));
    return result;
}

void v1_state(const u64 *in, u64 *out) {
    const u32 entry_mxcsr = _mm_getcsr();
    out[0] = entry_mxcsr & 0xffc0; // control and mask bits, not status flags
    // MXCSR rounding control: nearest, down, up, toward zero.
    for (u32 mode = 0; mode < 4; ++mode) {
        _mm_setcsr((entry_mxcsr & ~0x6000u) | (mode << 13));
        volatile double one = 1.0;
        volatile double minus_one = -1.0;
        volatile double three = 3.0;
        volatile double half = 2.5;
        volatile double minus_half = -2.5;
        out[1 + mode * 4] = bits64(one / three);
        out[2 + mode * 4] = bits64(minus_one / three);
        out[3 + mode * 4] = (u64)convert_current(half);
        out[4 + mode * 4] = (u64)convert_current(minus_half);
    }
    _mm_setcsr(entry_mxcsr);

    // A four-word ADD/ADC chain and the carry out of it.
    u64 r0 = in[0], r1 = in[1], r2 = in[2], r3 = in[3];
    u8 carry;
    __asm__ volatile("addq %5, %0\n\tadcq %6, %1\n\tadcq %7, %2\n\tadcq %8, %3\n\tsetc %4"
                     : "+&r"(r0), "+&r"(r1), "+&r"(r2), "+&r"(r3), "=q"(carry)
                     : "rm"(in[4]), "rm"(in[5]), "rm"(in[6]), "rm"(in[7])
                     : "cc");
    out[17] = r0;
    out[18] = r1;
    out[19] = r2;
    out[20] = r3;
    out[21] = carry;
    // SUB/SBB chain and borrow.
    u64 s0 = in[0], s1 = in[1];
    u8 borrow;
    __asm__ volatile("subq %3, %0\n\tsbbq %4, %1\n\tsetc %2"
                     : "+&r"(s0), "+&r"(s1), "=q"(borrow)
                     : "rm"(in[4]), "rm"(in[5])
                     : "cc");
    out[22] = s0;
    out[23] = s1;
    out[24] = borrow;
    // All six status flags after an ADD: LAHF for SF ZF AF PF CF, SETO for OF.
    // PUSHFQ is covered by blocked.c.
    u64 rax, sum = in[8];
    u8 overflow;
    __asm__ volatile("addq %3, %0\n\tseto %2\n\tlahf"
                     : "+&r"(sum), "=&a"(rax), "=&q"(overflow)
                     : "r"(in[9])
                     : "cc");
    out[25] = sum;
    out[26] = ((rax >> 8) & 0xd5) | ((u64)overflow << 11);
    // Backward string copy under the direction flag.
    static u8 source[16], target[16];
    for (u32 i = 0; i < 16; ++i) source[i] = (u8)(in[10] >> (i % 8 * 8)) ^ (u8)(i * 17);
    for (u32 i = 0; i < 16; ++i) target[i] = 0;
    const u8 *from = source + 15;
    u8 *to = target + 11;
    u64 count = 12;
    __asm__ volatile("std\n\trep movsb\n\tcld"
                     : "+S"(from), "+D"(to), "+c"(count)
                     :
                     : "memory", "cc");
    u64 lo = 0, hi = 0;
    for (u32 i = 0; i < 8; ++i) {
        lo |= (u64)((volatile u8 *)target)[i] << (8 * i);
        hi |= (u64)((volatile u8 *)target)[i + 8] << (8 * i);
    }
    out[27] = lo;
    out[28] = hi;
}

static void markers(volatile u64 *out) {
    out[0] = 0x1111;
    out[1] = 0x2222;
    out[2] = 0x3333;
    out[3] = 0x4444;
}

void v1_fault_unmapped(const u64 *in, u64 *out) {
    markers(out);
    const volatile u64 *missing = (const volatile u64 *)in[0];
    out[4] = *missing;
}

static const volatile u64 read_only_word = 0x5a5a;

void v1_fault_readonly(const u64 *in, u64 *out) {
    (void)in;
    markers(out);
    volatile u64 *target = (volatile u64 *)&read_only_word;
    __asm__ volatile("movq $7, (%0)" : : "r"(target) : "memory");
    ((volatile u64 *)out)[4] = 1;
}

void v1_fault_execute(const u64 *in, u64 *out) {
    (void)in;
    markers(out);
    // The output buffer is mapped read and write, never execute.
    void (*data)(void) = (void (*)(void))(u64)(out + 8);
    data();
}

void v1_fault_divide(const u64 *in, u64 *out) {
    markers(out);
    u64 low = in[0], high = 0, divisor = in[1] & 0;
    __asm__ volatile("divq %2" : "+a"(low), "+d"(high) : "r"(divisor) : "cc");
    ((volatile u64 *)out)[4] = low;
}

void v1_fault_misaligned(const u64 *in, u64 *out) {
    (void)in;
    markers(out);
    __asm__ volatile("movaps 8(%0), %%xmm0" : : "r"((u64)(out + 8) & ~15ULL) : "xmm0");
    ((volatile u64 *)out)[4] = 1;
}

void v1_fault_opcode(const u64 *in, u64 *out) {
    (void)in;
    markers(out);
    __builtin_trap(); // UD2
}

void v1_dispatch(u64 id, const u64 *in, u64 *out) {
    static const workload workloads[] = {v1_integer, v1_branches, v1_calls,
                                         v1_addressing, v1_float, v1_sse2,
                                         v1_avx2,    v1_fma,      v1_state};
    static const workload faults[] = {v1_fault_unmapped, v1_fault_readonly,   v1_fault_execute,
                                      v1_fault_divide,   v1_fault_misaligned, v1_fault_opcode};
    static const workload blocked[] = {v1_vex_logic, v1_vpmovzxbw, v1_vpmovsxbw,
                                       v1_vpalignr,  v1_vpblendw,  v1_pushfq};
    if (id < sizeof workloads / sizeof workloads[0]) {
        workloads[id](in, out);
    } else if (id >= 100 && id - 100 < sizeof faults / sizeof faults[0]) {
        faults[id - 100](in, out);
    } else if (id >= 200 && id - 200 < sizeof blocked / sizeof blocked[0]) {
        blocked[id - 200](in, out);
    }
}
