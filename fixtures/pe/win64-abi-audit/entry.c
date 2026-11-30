// SPDX-License-Identifier: GPL-3.0-or-later
#include <stdint.h>

int _fltused = 0;

__declspec(dllimport) void __stdcall ExitProcess(uint32_t code);
__declspec(dllimport) uint32_t __stdcall GetCurrentProcessId(void);
__declspec(dllimport) double __cdecl hypot(double x, double y);

static uint64_t check_nonvolatile_gprs(void) {
    uint64_t ok = 0;
    __asm__ volatile(
        "mov $0x1111222233334444, %%rbx\n"
        "mov $0x2222333344445555, %%rdi\n"
        "mov $0x3333444455556666, %%rsi\n"
        "mov $0x4444555566667777, %%r12\n"
        "mov $0x5555666677778888, %%r13\n"
        "mov $0x6666777788889999, %%r14\n"
        "mov $0x777788889999AAAA, %%r15\n"
        "sub $40, %%rsp\n"
        "call *%1\n"
        "add $40, %%rsp\n"
        "mov $0x1111222233334444, %%rcx\n"
        "cmp %%rcx, %%rbx\n"
        "jne 1f\n"
        "mov $0x2222333344445555, %%rcx\n"
        "cmp %%rcx, %%rdi\n"
        "jne 1f\n"
        "mov $0x3333444455556666, %%rcx\n"
        "cmp %%rcx, %%rsi\n"
        "jne 1f\n"
        "mov $0x4444555566667777, %%rcx\n"
        "cmp %%rcx, %%r12\n"
        "jne 1f\n"
        "mov $0x5555666677778888, %%rcx\n"
        "cmp %%rcx, %%r13\n"
        "jne 1f\n"
        "mov $0x6666777788889999, %%rcx\n"
        "cmp %%rcx, %%r14\n"
        "jne 1f\n"
        "mov $0x777788889999AAAA, %%rcx\n"
        "cmp %%rcx, %%r15\n"
        "jne 1f\n"
        "mov $1, %0\n"
        "1:\n"
        : "=r"(ok)
        : "r"(GetCurrentProcessId)
        : "rax", "rbx", "rcx", "rdx", "rdi", "rsi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15", "cc", "memory"
    );
    return ok;
}

void entry(void) {
    // 1. Check stack alignment at entry (RSP % 16 == 8 before prologue, or check via rsp & 15)
    uint64_t rsp_val = 0;
    __asm__ volatile("mov %%rsp, %0" : "=r"(rsp_val));
    if ((rsp_val & 0xF) != 0) {
        // Inside C function after prologue, rsp is 16-byte aligned if entry was RSP % 16 == 8
        // (prologue pushes rbp or sub rsp, 8n+8). If not 0, stack was misaligned at entry.
        ExitProcess(10);
    }

    // 2. Check non-volatile GPR preservation across host service call
    if (check_nonvolatile_gprs() != 1) {
        ExitProcess(11);
    }

    // 3. Check floating-point argument passing (XMM0, XMM1) and XMM0 return
    double h = hypot(3.0, 4.0);
    if (h != 5.0) {
        ExitProcess(12);
    }

    ExitProcess(0);
}
