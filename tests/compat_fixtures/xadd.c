// SPDX-License-Identifier: GPL-3.0-or-later

// Original locked XADD stress fixture. It uses compiler atomic builtins and
// Win32 thread services only; no runtime library or third-party locking.

typedef unsigned char u8;
typedef unsigned short u16;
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
IMPORT __declspec(noreturn) void ExitProcess(u32 status);

#define THREADS 4u
#define ITERATIONS 32u
#define TOTAL (THREADS * ITERATIONS)
#define RETURNED_SUM ((TOTAL - 1u) * TOTAL / 2u)

static volatile u8 xadd8;
static volatile u16 xadd16;
static volatile u32 xadd32;
static volatile u64 xadd64;
static volatile u32 old8[THREADS];
static volatile u16 old16[THREADS];
static volatile u32 old32[THREADS];
static volatile u64 old64[THREADS];
static volatile u64 start_flag;
static volatile u64 one_source;

// The addend comes from shared mutable state. This keeps the compiler from
// turning fetch-add-one into LOCK INC and makes LOCK XADD the required form.
#define ADDEND ((unsigned)__atomic_load_n(&one_source, __ATOMIC_RELAXED))

static u32 xadd_worker(void *parameter) {
    const u64 self = (u64)parameter;
    while (__atomic_load_n(&start_flag, __ATOMIC_ACQUIRE) == 0)
        Sleep(0);
    for (u64 iteration = 0; iteration < ITERATIONS; ++iteration) {
        const unsigned one = ADDEND;
        old8[self] += __atomic_fetch_add(&xadd8, (u8)one, __ATOMIC_SEQ_CST);
        old16[self] += __atomic_fetch_add(&xadd16, (u16)one, __ATOMIC_SEQ_CST);
        old32[self] += __atomic_fetch_add(&xadd32, (u32)one, __ATOMIC_SEQ_CST);
        old64[self] += __atomic_fetch_add(&xadd64, (u64)one, __ATOMIC_SEQ_CST);
        if ((iteration & 3) == self)
            Sleep(0);
    }
    return 0;
}

struct guest_thread { u64 handle; };

static void start(struct guest_thread *thread, u32 (*entry)(void *), void *parameter) {
    thread->handle = CreateThread(0, 0, entry, parameter, 0, 0);
    CHECK(thread->handle != 0, 70);
}

static void join(struct guest_thread *thread, u32 check) {
    u32 status = 0xffffffffu;
    CHECK(WaitForSingleObject(thread->handle, 1000) == 0, check);
    CHECK(GetExitCodeThread(thread->handle, &status) && status == 0, check + 1);
    CHECK(CloseHandle(thread->handle), check + 2);
}

void entry(void) {
    struct guest_thread threads[THREADS];
    xadd8 = 0;
    xadd16 = 0;
    xadd32 = 0;
    xadd64 = 0;
    start_flag = 0;
    one_source = 1;
    for (u64 index = 0; index < THREADS; ++index) {
        old8[index] = 0;
        old16[index] = 0;
        old32[index] = 0;
        old64[index] = 0;
        start(&threads[index], xadd_worker, (void *)index);
    }
    __atomic_store_n(&start_flag, 1, __ATOMIC_RELEASE);
    for (u64 index = 0; index < THREADS; ++index)
        join(&threads[index], (u32)(80 + index * 4));

    u32 sum8 = 0, sum16 = 0, sum32 = 0;
    u64 sum64 = 0;
    for (u64 index = 0; index < THREADS; ++index) {
        sum8 += old8[index];
        sum16 += old16[index];
        sum32 += old32[index];
        sum64 += old64[index];
    }
    CHECK(xadd8 == TOTAL && xadd16 == TOTAL && xadd32 == TOTAL && xadd64 == TOTAL, 96);
    CHECK(sum8 == RETURNED_SUM, 97);
    CHECK(sum16 == RETURNED_SUM, 98);
    CHECK(sum32 == RETURNED_SUM, 99);
    CHECK(sum64 == RETURNED_SUM, 100);
    ExitProcess(0);
}
