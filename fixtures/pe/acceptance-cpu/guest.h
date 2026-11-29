// SPDX-License-Identifier: GPL-3.0-or-later
//
// Shared declarations for the original V1 CPU acceptance guest. Freestanding
// x86-64, no CRT and no imports: the host calls `v1_dispatch` directly with
// the Win64 calling convention and reads the results back from guest memory.

#ifndef XENORA_ACCEPTANCE_CPU_GUEST_H
#define XENORA_ACCEPTANCE_CPU_GUEST_H

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef signed char i8;
typedef short i16;
typedef int i32;
typedef long long i64;
__extension__ typedef unsigned __int128 u128;
__extension__ typedef __int128 i128;

// Every workload reads at most 16 input words and writes at most 64 output words.
typedef void (*workload)(const u64 *in, u64 *out);

void v1_integer(const u64 *in, u64 *out);
void v1_branches(const u64 *in, u64 *out);
void v1_calls(const u64 *in, u64 *out);
void v1_addressing(const u64 *in, u64 *out);
void v1_float(const u64 *in, u64 *out);
void v1_sse2(const u64 *in, u64 *out);
void v1_avx2(const u64 *in, u64 *out);
void v1_fma(const u64 *in, u64 *out);
void v1_state(const u64 *in, u64 *out);

// Controlled faults. Each writes markers to out[0..4) and then faults.
void v1_fault_unmapped(const u64 *in, u64 *out);
void v1_fault_readonly(const u64 *in, u64 *out);
void v1_fault_execute(const u64 *in, u64 *out);
void v1_fault_divide(const u64 *in, u64 *out);
void v1_fault_misaligned(const u64 *in, u64 *out);
void v1_fault_opcode(const u64 *in, u64 *out);

// Forms Xenora does not execute yet, one per workload so each is reported on
// its own. See tests/acceptance/src/cpu.rs for the tracked blockers.
void v1_vex_logic(const u64 *in, u64 *out);
void v1_vpmovzxbw(const u64 *in, u64 *out);
void v1_vpmovsxbw(const u64 *in, u64 *out);
void v1_vpalignr(const u64 *in, u64 *out);
void v1_vpblendw(const u64 *in, u64 *out);
void v1_pushfq(const u64 *in, u64 *out);

static inline u64 bits64(double value) {
    u64 bits;
    __builtin_memcpy(&bits, &value, sizeof bits);
    return bits;
}

static inline double double64(u64 bits) {
    double value;
    __builtin_memcpy(&value, &bits, sizeof value);
    return value;
}

static inline u32 bits32(float value) {
    u32 bits;
    __builtin_memcpy(&bits, &value, sizeof bits);
    return bits;
}

#endif
