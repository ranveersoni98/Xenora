// SPDX-License-Identifier: GPL-3.0-or-later
//
// Original freestanding Win32 fiber ABI witness. It intentionally uses the
// public NT_TIB fiber-data layout directly so the witness validates the same
// fields the GetCurrentFiber and GetFiberData macros read on Windows.

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef int i32;
typedef unsigned long long u64;
typedef unsigned long long usize;

#define IMPORT __declspec(dllimport)
#define NOINLINE __declspec(noinline)
#define FIBER_FLAG_FLOAT_SWITCH 1u
#define ERROR_ALREADY_FIBER 1280u
#define ERROR_NOT_FIBER 1281u
#define ERROR_INVALID_PARAMETER 87u
#define TEST_EXCEPTION 0xe0421438u

IMPORT void *ConvertThreadToFiberEx(void *, u32);
IMPORT u32 ConvertFiberToThread(void);
IMPORT void *CreateFiber(usize, void (*)(void *), void *);
IMPORT void *CreateFiberEx(usize, usize, u32, void (*)(void *), void *);
IMPORT void DeleteFiber(void *);
IMPORT void SwitchToFiber(void *);
IMPORT u32 IsThreadAFiber(void);
IMPORT u32 FlsAlloc(void (*)(void *));
IMPORT void *FlsGetValue(u32);
IMPORT u32 FlsSetValue(u32, void *);
IMPORT u32 GetCurrentThreadStackLimits(u64 *, u64 *);
IMPORT void RaiseException(u32, u32, u32, const u64 *);
IMPORT void *CreateThread(void *, usize, u32 (*)(void *), void *, u32, u32 *);
IMPORT u32 WaitForSingleObject(void *, u32);
IMPORT u32 GetExitCodeThread(void *, u32 *);
IMPORT u32 CloseHandle(void *);
IMPORT u32 GetLastError(void);
IMPORT __declspec(noreturn) void ExitProcess(u32);

/* MSVC floating-point codegen references this freestanding link symbol. */
int _fltused;

#pragma section(".gate", read, write)
__declspec(allocate(".gate")) static volatile u64 gate[128] = {0x46494253u, 0};

static void note(u64 value) {
    u64 count = gate[1];
    if (count >= 120) {
        ExitProcess(98);
    }
    gate[2 + count] = value;
    gate[1] = count + 1;
}

static void fail(u32 status) {
    note(0xfa100000u | status);
    ExitProcess(status);
}

static void need(u32 condition, u32 status) {
    if (!condition) {
        fail(status);
    }
}

/* Read NT_TIB.FiberData exactly where the public winnt.h macros read it. */
extern u64 fiber_read_gs20(void);

/* Save the caller's nonvolatile state, poison and verify RBX/RBP/RSI/RDI/
   R12-R15, XMM6-XMM15 and MXCSR across a switch, then restore the state. */
extern u32 fiber_switch_test(void *target, void (*invoke)(void *));

asm(
    ".intel_syntax noprefix\n"
    ".text\n"
    ".globl fiber_read_gs20\n"
    "fiber_read_gs20:\n"
    "mov rax, qword ptr gs:[0x20]\n"
    "ret\n"
    ".globl fiber_switch_test\n"
    "fiber_switch_test:\n"
    "push rbx\n"
    "push rbp\n"
    "push rdi\n"
    "push rsi\n"
    "push r12\n"
    "push r13\n"
    "push r14\n"
    "push r15\n"
    "sub rsp, 40\n"
    "mov rax, rdx\n"
    "mov rbx, 0x1111111111111111\n"
    "mov rbp, 0x2222222222222222\n"
    "mov rdi, 0x3333333333333333\n"
    "mov rsi, 0x4444444444444444\n"
    "mov r12, 0x5555555555555555\n"
    "mov r13, 0x6666666666666666\n"
    "mov r14, 0x7777777777777777\n"
    "mov r15, 0x8888888888888888\n"
    "movdqa xmm6, xmmword ptr [rip + fiber_xmm_seed]\n"
    "movdqa xmm7, xmmword ptr [rip + fiber_xmm_seed]\n"
    "movdqa xmm8, xmmword ptr [rip + fiber_xmm_seed]\n"
    "movdqa xmm9, xmmword ptr [rip + fiber_xmm_seed]\n"
    "movdqa xmm10, xmmword ptr [rip + fiber_xmm_seed]\n"
    "movdqa xmm11, xmmword ptr [rip + fiber_xmm_seed]\n"
    "movdqa xmm12, xmmword ptr [rip + fiber_xmm_seed]\n"
    "movdqa xmm13, xmmword ptr [rip + fiber_xmm_seed]\n"
    "movdqa xmm14, xmmword ptr [rip + fiber_xmm_seed]\n"
    "movdqa xmm15, xmmword ptr [rip + fiber_xmm_seed]\n"
    "ldmxcsr dword ptr [rip + fiber_mxcsr_seed]\n"
    "call rax\n"
    "mov rax, 0x1111111111111111\n"
    "cmp rbx, rax\n"
    "jne fiber_switch_bad\n"
    "mov rax, 0x2222222222222222\n"
    "cmp rbp, rax\n"
    "jne fiber_switch_bad\n"
    "mov rax, 0x3333333333333333\n"
    "cmp rdi, rax\n"
    "jne fiber_switch_bad\n"
    "mov rax, 0x4444444444444444\n"
    "cmp rsi, rax\n"
    "jne fiber_switch_bad\n"
    "mov rax, 0x5555555555555555\n"
    "cmp r12, rax\n"
    "jne fiber_switch_bad\n"
    "mov rax, 0x6666666666666666\n"
    "cmp r13, rax\n"
    "jne fiber_switch_bad\n"
    "mov rax, 0x7777777777777777\n"
    "cmp r14, rax\n"
    "jne fiber_switch_bad\n"
    "mov rax, 0x8888888888888888\n"
    "cmp r15, rax\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm6\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm7\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm8\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm9\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm10\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm11\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm12\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm13\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm14\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "movdqa xmm0, xmmword ptr [rip + fiber_xmm_seed]\n"
    "pcmpeqb xmm0, xmm15\n"
    "pmovmskb ecx, xmm0\n"
    "cmp ecx, 0xffff\n"
    "jne fiber_switch_bad\n"
    "stmxcsr dword ptr [rsp]\n"
    "cmp dword ptr [rsp], 0x1f40\n"
    "jne fiber_switch_bad\n"
    "mov eax, 1\n"
    "jmp fiber_switch_done\n"
    "fiber_switch_bad:\n"
    "xor eax, eax\n"
    "fiber_switch_done:\n"
    "add rsp, 40\n"
    "pop r15\n"
    "pop r14\n"
    "pop r13\n"
    "pop r12\n"
    "pop rsi\n"
    "pop rdi\n"
    "pop rbp\n"
    "pop rbx\n"
    "ret\n"
    ".section .rodata\n"
    ".align 16\n"
    "fiber_xmm_seed:\n"
    ".quad 0x1021324354657687, 0x88796a5b4c3d2e1f\n"
    "fiber_mxcsr_seed:\n"
    ".long 0x1f40\n"
    ".att_syntax prefix\n"
);

static void invoke_switch(void *target) {
    SwitchToFiber(target);
}

static void *main_fiber;
static void *fibers[3];
static void *fiber_next[3];
static u32 fls_slot;
static volatile u64 fiber_seen[3];
static volatile u64 fiber_round_seen[3];
static volatile u64 destructor_sum;
static volatile u64 destructor_count;
static volatile u64 worker_child_done;

static void fls_destructor(void *value) {
    destructor_count++;
    destructor_sum += (u64)value;
}

static NOINLINE void recursive_work(u32 depth, u32 id) {
    if (depth != 0) {
        recursive_work(depth - 1, id);
    } else {
        fiber_round_seen[id] += 1;
    }
}

static NOINLINE int fiber_exception_filter(u32 code) {
    need(code == TEST_EXCEPTION, 91);
    note(0x5e11);
    return 1;
}

static NOINLINE void raise_inside_fiber(void) {
    __try {
        note(0x5e10);
        RaiseException(TEST_EXCEPTION, 0, 0, 0);
        fail(92);
    } __except (fiber_exception_filter(_exception_code())) {
        note(0x5e12);
    }
}

static void fiber_proc(void *parameter) {
    u32 id = (u32)(u64)parameter;
    u64 low = 0;
    u64 high = 0;
    u32 rounds = 0;
    need((u64)parameter < 3, 90);
    for (;;) {
        rounds++;
        GetCurrentThreadStackLimits(&low, &high);
        need(low < high, 30 + id);
        note(0x1000 + id * 0x100 + rounds);
        recursive_work(24, id);
        if (rounds == 1) {
            need(FlsGetValue(fls_slot) == 0, 40 + id);
            need(FlsSetValue(fls_slot, (void *)(u64)(0x200 + id * 0x100)) != 0, 44 + id);
        }
        fiber_seen[id] = (u64)FlsGetValue(fls_slot);
        if (id == 2 && rounds == 2) {
            raise_inside_fiber();
        }
        void *target = (id == 2 && rounds == 2) ? main_fiber : fiber_next[id];
        need(fiber_switch_test(target, invoke_switch) != 0, 50 + id);
    }
}

static void worker_fiber(void *parameter) {
    need(parameter == (void *)0x777, 80);
    worker_child_done = 1;
    need(fiber_switch_test((void *)gate[20], invoke_switch) != 0, 81);
    for (;;) {
    }
}

static u32 worker_thread(void *parameter) {
    void *converted;
    void *child;
    need(parameter == (void *)0x555, 82);
    converted = ConvertThreadToFiberEx((void *)0x778, FIBER_FLAG_FLOAT_SWITCH);
    need(converted != 0, 83);
    gate[20] = (u64)converted;
    child = CreateFiberEx(0, 0, FIBER_FLAG_FLOAT_SWITCH, worker_fiber, (void *)0x777);
    need(child != 0, 84);
    need(fiber_switch_test(child, invoke_switch) != 0, 85);
    need(worker_child_done == 1, 86);
    DeleteFiber(child);
    need(ConvertFiberToThread() != 0, 87);
    return 0;
}

static void self_deleting_fiber(void *parameter) {
    need(parameter == (void *)0x888, 88);
    note(0xde1e);
    DeleteFiber((void *)fiber_read_gs20());
    fail(89);
}

static u32 self_delete_thread(void *parameter) {
    void *converted;
    void *child;
    need(parameter == (void *)0x556, 70);
    converted = ConvertThreadToFiberEx((void *)0x889, FIBER_FLAG_FLOAT_SWITCH);
    need(converted != 0, 71);
    child = CreateFiberEx(0, 0, FIBER_FLAG_FLOAT_SWITCH, self_deleting_fiber, (void *)0x888);
    need(child != 0, 72);
    SwitchToFiber(child);
    return 73;
}

void entry(void) {
    u64 low = 0;
    u64 high = 0;
    void *unconverted_child;
    void *thread;
    u32 thread_id = 0;
    u32 exit_code = 0;

    need(IsThreadAFiber() == 0, 2);
    unconverted_child = CreateFiber(0, fiber_proc, 0);
    need(unconverted_child == 0 && GetLastError() == ERROR_NOT_FIBER, 3);
    need(ConvertFiberToThread() == 0 && GetLastError() == ERROR_NOT_FIBER, 4);

    main_fiber = ConvertThreadToFiberEx((void *)0xabc, FIBER_FLAG_FLOAT_SWITCH);
    need(main_fiber != 0 && IsThreadAFiber() != 0, 5);
    need((void *)fiber_read_gs20() == main_fiber, 6);
    need(*(void **)(u64)main_fiber == (void *)0xabc, 7);
    need(ConvertThreadToFiberEx(0, FIBER_FLAG_FLOAT_SWITCH) == 0 && GetLastError() == ERROR_ALREADY_FIBER, 8);
    need(CreateFiberEx(0, 0, 2, fiber_proc, 0) == 0 && GetLastError() == ERROR_INVALID_PARAMETER, 9);

    fls_slot = FlsAlloc(fls_destructor);
    need(fls_slot != 0xffffffffu, 10);
    need(FlsSetValue(fls_slot, (void *)0x100) != 0, 11);

    fibers[0] = CreateFiberEx(0, 0, FIBER_FLAG_FLOAT_SWITCH, fiber_proc, (void *)0);
    fibers[1] = CreateFiberEx(0, 0, FIBER_FLAG_FLOAT_SWITCH, fiber_proc, (void *)1);
    fibers[2] = CreateFiberEx(0, 0, FIBER_FLAG_FLOAT_SWITCH, fiber_proc, (void *)2);
    need(fibers[0] != 0 && fibers[1] != 0 && fibers[2] != 0, 12);
    fiber_next[0] = fibers[1];
    fiber_next[1] = fibers[2];
    fiber_next[2] = fibers[0];

    need(fiber_switch_test(fibers[0], invoke_switch) != 0, 13);
    need(fiber_round_seen[0] == 2 && fiber_round_seen[1] == 2 && fiber_round_seen[2] == 2, 14);
    need(fiber_seen[0] == 0x200 && fiber_seen[1] == 0x300 && fiber_seen[2] == 0x400, 15);
    need((u64)FlsGetValue(fls_slot) == 0x100, 16);

    GetCurrentThreadStackLimits(&low, &high);
    need(low < high, 17);
    DeleteFiber(fibers[0]);
    DeleteFiber(fibers[1]);
    DeleteFiber(fibers[2]);
    need(destructor_count == 3 && destructor_sum == 0x900, 18);

    thread = CreateThread(0, 0, worker_thread, (void *)0x555, 0, &thread_id);
    need(thread != 0 && thread_id != 0, 19);
    need(WaitForSingleObject(thread, 0xffffffffu) == 0, 20);
    need(GetExitCodeThread(thread, &exit_code) != 0 && exit_code == 0, 21);
    need(CloseHandle(thread) != 0, 22);

    thread = CreateThread(0, 0, self_delete_thread, (void *)0x556, 0, &thread_id);
    need(thread != 0, 26);
    need(WaitForSingleObject(thread, 0xffffffffu) == 0, 27);
    need(GetExitCodeThread(thread, &exit_code) != 0 && exit_code == 0, 28);
    need(CloseHandle(thread) != 0, 29);

    need(ConvertFiberToThread() != 0, 23);
    need(IsThreadAFiber() == 0, 24);
    need(destructor_count == 4 && destructor_sum == 0xa00, 25);
    note(0x46494e49u);
    ExitProcess(0);
}
