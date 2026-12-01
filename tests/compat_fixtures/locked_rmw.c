// SPDX-License-Identifier: GPL-3.0-or-later

// Original locked integer read-modify-write stress fixture. It uses compiler
// atomic builtins and Win32 thread services only; no runtime library or
// third-party lock implementation.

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
#define ITERATIONS 63u
#define TOTAL (THREADS * ITERATIONS)

static volatile u8 inc8;
static volatile u16 inc16;
static volatile u32 inc32;
static volatile u64 inc64;
static volatile u32 or_bits;
static volatile u32 and_bits;
static volatile u32 xor_bits;
static volatile u32 xchg_lock;
static volatile u32 xchg_inside;
static u64 xchg_counter;
static volatile u32 cas_state;
static volatile u32 cas_retry_count;
static volatile u64 start_flag;

static u32 locked_rmw_worker(void *parameter) {
    const u64 self = (u64)parameter;
    while (__atomic_load_n(&start_flag, __ATOMIC_ACQUIRE) == 0)
        Sleep(0);

    for (u64 iteration = 0; iteration < ITERATIONS; ++iteration) {
        const u32 bit = (u32)(self * 4 + (iteration & 3));

        // Constants chosen so four workers and 63 iterations reach 252 total:
        // no wrap for any width, while odd bit-toggle parity remains visible.
        (void)__atomic_fetch_add(&inc8, 1, __ATOMIC_SEQ_CST);
        (void)__atomic_fetch_add(&inc16, 1, __ATOMIC_SEQ_CST);
        (void)__atomic_fetch_add(&inc32, 1, __ATOMIC_SEQ_CST);
        (void)__atomic_fetch_add(&inc64, 1, __ATOMIC_SEQ_CST);

        (void)__atomic_fetch_or(&or_bits, 1u << bit, __ATOMIC_SEQ_CST);
        (void)__atomic_fetch_and(&and_bits, ~(1u << bit), __ATOMIC_SEQ_CST);
        (void)__atomic_fetch_xor(&xor_bits, 1u << bit, __ATOMIC_SEQ_CST);

        // XCHG is the lock acquisition primitive. The separate inside flag
        // detects a broken acquisition even if the protected counter happens
        // to remain correct through a forgiving interleaving.
        while (__atomic_exchange_n(&xchg_lock, 1, __ATOMIC_ACQUIRE) != 0)
            Sleep(0);
        if (__atomic_exchange_n(&xchg_inside, 1, __ATOMIC_ACQ_REL) != 0)
            return 1;
        ++xchg_counter;
        __atomic_store_n(&xchg_inside, 0, __ATOMIC_RELEASE);
        __atomic_store_n(&xchg_lock, 0, __ATOMIC_RELEASE);

        // One successful compare-exchange increment per worker iteration. The
        // first read is followed by a yield in every worker, seeding retries
        // even at a coarse cooperative scheduler quantum.
        u32 expected = __atomic_load_n(&cas_state, __ATOMIC_SEQ_CST);
        if (iteration == 0)
            Sleep(0);
        for (;;) {
            if (__atomic_compare_exchange_n(&cas_state, &expected, expected + 1, 0,
                                            __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST))
                break;
            __atomic_fetch_add(&cas_retry_count, 1, __ATOMIC_RELAXED);
            if ((iteration & 3) == self)
                Sleep(0);
        }
        Sleep(0);
    }
    return 0;
}

struct guest_thread {
    u64 handle;
};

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
    inc8 = 0;
    inc16 = 0;
    inc32 = 0;
    inc64 = 0;
    or_bits = 0;
    and_bits = 0xffffffffu;
    xor_bits = 0;
    xchg_lock = 0;
    xchg_inside = 0;
    xchg_counter = 0;
    cas_state = 0;
    cas_retry_count = 0;
    start_flag = 0;

    for (u64 index = 0; index < THREADS; ++index)
        start(&threads[index], locked_rmw_worker, (void *)index);
    __atomic_store_n(&start_flag, 1, __ATOMIC_RELEASE);
    for (u64 index = 0; index < THREADS; ++index)
        join(&threads[index], (u32)(80 + index * 4));

    CHECK(inc8 == TOTAL, 98);
    CHECK(inc16 == TOTAL, 99);
    CHECK(inc32 == TOTAL, 100);
    CHECK(inc64 == TOTAL, 101);
    CHECK(or_bits == 0xffffu, 102);
    CHECK(and_bits == 0xffff0000u, 103);
    CHECK(xor_bits == 0x8888u, 104);
    CHECK(xchg_counter == TOTAL, 105);
    CHECK(xchg_inside == 0 && xchg_lock == 0, 106);
    CHECK(cas_state == TOTAL, 107);
    CHECK(cas_retry_count != 0, 108);
    ExitProcess(0);
}
