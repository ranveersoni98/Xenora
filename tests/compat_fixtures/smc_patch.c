// SPDX-License-Identifier: GPL-3.0-or-later

// Original adversarial cross-thread self-modifying-code witness. One worker
// thread executes generated machine code in a loop while the main thread
// patches that code on a near page and a distant page, synchronizes with
// FlushInstructionCache and a release store, and the worker then requires
// every subsequent call to observe the patched bytes. Exit statuses are
// distinct per failure step; zero means every check passed.

typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)
#define CHECK(condition, status) do { if (!(condition)) ExitProcess(status); } while (0)

IMPORT u64 CreateThread(void *security, u64 stack_size, u32 (*entry)(void *),
                        void *parameter, u32 flags, u32 *thread_id);
IMPORT u32 WaitForSingleObject(u64 handle, u32 milliseconds);
IMPORT int GetExitCodeThread(u64 thread, u32 *status);
IMPORT int CloseHandle(u64 handle);
IMPORT void Sleep(u32 milliseconds);
IMPORT int FlushInstructionCache(u64 process, void *base, u64 size);
IMPORT __declspec(noreturn) void ExitProcess(u32 status);

// In-image read/write/execute region: the service layer deliberately refuses
// dynamic executable allocations, so the adversarial patch target lives in a
// dedicated executable image section instead. The near function starts it and
// the far one sits two pages in.
#pragma section("smcpatch", read, write, execute)
__declspec(allocate("smcpatch")) unsigned char smc_region[0x3000];

// mov eax, imm32 ; ret — six bytes, immediate at offset 1.
#define INSN_LEN 6u

static u64 load_acquire(volatile u64 *address) {
    return __atomic_load_n(address, __ATOMIC_ACQUIRE);
}

static void store_release(volatile u64 *address, u64 value) {
    __atomic_store_n(address, value, __ATOMIC_RELEASE);
}

typedef int (*code_fn)(void);

static void write_insn(unsigned char *dst, u32 value) {
    dst[0] = 0xB8;
    dst[1] = (unsigned char)(value & 0xFF);
    dst[2] = (unsigned char)((value >> 8) & 0xFF);
    dst[3] = (unsigned char)((value >> 16) & 0xFF);
    dst[4] = (unsigned char)((value >> 24) & 0xFF);
    dst[5] = 0xC3;
}

static volatile u64 patched;
static volatile u64 worker_errors;
static unsigned char *near_code;
static unsigned char *far_code;

#define WORKER_ROUNDS 64u

// Execute the near-page function in a loop until the patch lands, then
// require every one of WORKER_ROUNDS subsequent calls to observe it.
static u32 near_worker(void *unused) {
    (void)unused;
    const code_fn fn = (code_fn)near_code;
    while (load_acquire(&patched) == 0) {
        const int value = fn();
        if (value != 1 && value != 2)
            store_release(&worker_errors, 1);
        Sleep(1);
    }
    for (u32 round = 0; round < WORKER_ROUNDS; ++round) {
        if (fn() != 2)
            store_release(&worker_errors, load_acquire(&worker_errors) + 1);
        Sleep(0);
    }
    return 0;
}

// Same contract for the distant page, which shares nothing with the near one.
static u32 far_worker(void *unused) {
    (void)unused;
    const code_fn fn = (code_fn)far_code;
    while (load_acquire(&patched) == 0) {
        const int value = fn();
        if (value != 1 && value != 2)
            store_release(&worker_errors, 1);
        Sleep(1);
    }
    for (u32 round = 0; round < WORKER_ROUNDS; ++round) {
        if (fn() != 2)
            store_release(&worker_errors, load_acquire(&worker_errors) + 1);
        Sleep(0);
    }
    return 0;
}

void entry(void) {
    unsigned char *region = smc_region;
    near_code = region;
    far_code = region + 0x2000;
    write_insn(near_code, 1);
    write_insn(far_code, 1);
    CHECK(FlushInstructionCache((u64)-1, region, 0x3000) != 0, 3);
    CHECK(((code_fn)near_code)() == 1, 4);
    CHECK(((code_fn)far_code)() == 1, 5);

    u64 near_thread = CreateThread(0, 0, near_worker, 0, 0, 0);
    CHECK(near_thread != 0, 6);
    u64 far_thread = CreateThread(0, 0, far_worker, 0, 0, 0);
    CHECK(far_thread != 0, 7);

    // Let both workers enter their call loops, then patch the immediate of
    // each generated instruction in place and synchronize exactly as a
    // run-time code patcher does on Windows.
    Sleep(20);
    unsigned char near_patch[INSN_LEN];
    unsigned char far_patch[INSN_LEN];
    write_insn(near_patch, 2);
    write_insn(far_patch, 2);
    for (u32 index = 0; index < INSN_LEN; ++index)
        near_code[index] = near_patch[index];
    for (u32 index = 0; index < INSN_LEN; ++index)
        far_code[index] = far_patch[index];
    CHECK(FlushInstructionCache((u64)-1, region, 0x3000) != 0, 8);
    store_release(&patched, 1);

    CHECK(WaitForSingleObject(near_thread, 10000) == 0, 9);
    CHECK(WaitForSingleObject(far_thread, 10000) == 0, 10);
    u32 status = 1;
    CHECK(GetExitCodeThread(near_thread, &status) != 0 && status == 0, 11);
    status = 1;
    CHECK(GetExitCodeThread(far_thread, &status) != 0 && status == 0, 12);
    CloseHandle(near_thread);
    CloseHandle(far_thread);
    CHECK(load_acquire(&worker_errors) == 0, 13);
    CHECK(((code_fn)near_code)() == 2, 14);
    CHECK(((code_fn)far_code)() == 2, 15);
    ExitProcess(0);
}
