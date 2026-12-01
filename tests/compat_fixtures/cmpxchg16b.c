// SPDX-License-Identifier: GPL-3.0-or-later

// Original tagged-counter CMPXCHG16B stress fixture. It uses compiler atomic
// builtins and Win32 thread services only; no runtime library or third-party
// lock-free implementation.

typedef unsigned int u32;
typedef unsigned long long u64;
typedef unsigned __int128 u128;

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
#define ITERATIONS 96u

// Low half: update count. High half: tag. Every successful update increments
// both halves, so the two halves must stay equal and no state can recur as an
// untagged ABA value. The object is aligned because CMPXCHG16B requires a
// 16-byte-aligned memory operand.
static volatile u128 tagged_state __attribute__((aligned(16)));
static volatile u64 start_flag;
static volatile u64 cas_retry_count;

static u128 load_state(void) {
    return __atomic_load_n(&tagged_state, __ATOMIC_SEQ_CST);
}

static u64 state_count(u128 state) {
    return (u64)state;
}

static u64 state_tag(u128 state) {
    return (u64)(state >> 64);
}

static int malformed(u128 state) {
    return state_count(state) != state_tag(state);
}

static u32 tagged_worker(void *parameter) {
    const u64 self = (u64)parameter;
    while (__atomic_load_n(&start_flag, __ATOMIC_ACQUIRE) == 0)
        Sleep(0);
    for (u64 iteration = 0; iteration < ITERATIONS; ++iteration) {
        u128 expected = load_state();
        // Seed deterministic contention: every worker reads the initial state
        // and yields before its first compare-exchange, so later workers retry
        // after the first successful update even at a coarse scheduler quantum.
        if (iteration == 0)
            Sleep(0);
        u64 retries = 0;
        for (;;) {
            if (malformed(expected))
                return 1;
            const u64 next = state_count(expected) + 1;
            const u128 desired = ((u128)(state_tag(expected) + 1) << 64) | next;
            if (__atomic_compare_exchange_n(&tagged_state, &expected, desired, 0,
                                            __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST))
                break;
            ++retries;
            __atomic_fetch_add(&cas_retry_count, 1, __ATOMIC_RELAXED);
            if ((retries & 3) == self)
                Sleep(0);
        }

        // Read after every successful update. Another thread may already have
        // advanced the state, but it can never move backward and the count/tag
        // pairing must remain exact.
        const u128 observed = load_state();
        if (malformed(observed) || state_count(observed) < state_count(expected) + 1)
            return 2;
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
    tagged_state = 0;
    start_flag = 0;
    cas_retry_count = 0;
    CHECK(((u64)&tagged_state & 15) == 0, 60);
    for (u64 index = 0; index < THREADS; ++index)
        start(&threads[index], tagged_worker, (void *)index);
    __atomic_store_n(&start_flag, 1, __ATOMIC_RELEASE);
    for (u64 index = 0; index < THREADS; ++index)
        join(&threads[index], (u32)(80 + index * 4));

    CHECK(cas_retry_count != 0, 100);
    const u128 final_state = load_state();
    CHECK(!malformed(final_state), 98);
    CHECK(state_count(final_state) == THREADS * ITERATIONS, 99);
    ExitProcess(0);
}
