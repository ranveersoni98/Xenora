// SPDX-License-Identifier: GPL-3.0-or-later
//
// Forms the V1 audit found missing. Each workload computes a real result, so
// it is verified as soon as the form executes. The instructions are written in
// inline assembly to keep the compiler from choosing another encoding.

#include "guest.h"

#define VEX256(body)                                                            \
    __asm__ volatile("vmovdqu (%1), %%ymm0\n\tvmovdqu 32(%1), %%ymm1\n\t" body \
                     "\n\tvmovdqu %%ymm2, (%0)\n\tvzeroupper"                   \
                     :                                                          \
                     : "r"(out), "r"(in)                                        \
                     : "xmm0", "xmm1", "xmm2", "memory")

void v1_vex_logic(const u64 *in, u64 *out) {
    VEX256("vpand %%ymm1, %%ymm0, %%ymm2");
    out += 4;
    VEX256("vpandn %%ymm1, %%ymm0, %%ymm2");
    out += 4;
    VEX256("vpor %%ymm1, %%ymm0, %%ymm2");
    out += 4;
    VEX256("vpxor %%ymm1, %%ymm0, %%ymm2");
}

void v1_vpmovzxbw(const u64 *in, u64 *out) { VEX256("vpmovzxbw %%xmm0, %%ymm2"); }

void v1_vpmovsxbw(const u64 *in, u64 *out) { VEX256("vpmovsxbw %%xmm0, %%ymm2"); }

void v1_vpalignr(const u64 *in, u64 *out) { VEX256("vpalignr $5, %%ymm1, %%ymm0, %%ymm2"); }

void v1_vpblendw(const u64 *in, u64 *out) { VEX256("vpblendw $0xa5, %%ymm1, %%ymm0, %%ymm2"); }

void v1_pushfq(const u64 *in, u64 *out) {
    u64 flags, sum = in[8];
    __asm__ volatile("addq %2, %0\n\tpushfq\n\tpopq %1"
                     : "+&r"(sum), "=r"(flags)
                     : "r"(in[9])
                     : "cc");
    out[0] = sum;
    out[1] = flags & 0x8d5; // CF PF AF ZF SF OF
}
