// SPDX-License-Identifier: GPL-3.0-or-later

// Original Peterson and futex-style mutex stress fixture. It uses only
// compiler atomic builtins and the Win32/address-wait services Xenora already
// exposes; no runtime library and no third-party mutex implementation.

typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)
#define CHECK(condition, status) do { if (!(condition)) ExitProcess(status); } while (0)

IMPORT int WaitOnAddress(volatile void *address, const void *compare, u64 width, u32 milliseconds);
IMPORT void WakeByAddressSingle(void *address);
IMPORT u64 CreateThread(void *security, u64 stack_size, u32 (*entry)(void *),
                        void *parameter, u32 flags, u32 *thread_id);
IMPORT u32 WaitForSingleObject(u64 handle, u32 milliseconds);
IMPORT int GetExitCodeThread(u64 thread, u32 *status);
IMPORT int CloseHandle(u64 handle);
IMPORT void Sleep(u32 milliseconds);
IMPORT __declspec(noreturn) void ExitProcess(u32 status);

#define PETERSON_ITERATIONS 256u
#define FUTEX_THREADS 3u
#define FUTEX_ITERATIONS 160u

static u64 load_acquire(volatile u64 *address) {
    return __atomic_load_n(address, __ATOMIC_ACQUIRE);
}

static void store_release(volatile u64 *address, u64 value) {
    __atomic_store_n(address, value, __ATOMIC_RELEASE);
}

// ---- Peterson lock ----------------------------------------------------------

static volatile u64 peterson_flag[2];
static volatile u64 peterson_turn;
static volatile u64 peterson_inside;
static u64 peterson_counter;

static void peterson_enter(u64 self) {
    const u64 other = 1 - self;
    store_release(&peterson_flag[self], 1);
    store_release(&peterson_turn, other);
    while (load_acquire(&peterson_flag[other]) && load_acquire(&peterson_turn) == other)
        Sleep(0);
}

static void peterson_leave(u64 self) {
    store_release(&peterson_flag[self], 0);
}

static u32 peterson_worker(void *parameter) {
    const u64 self = (u64)parameter;
    for (u64 iteration = 0; iteration < PETERSON_ITERATIONS; ++iteration) {
        peterson_enter(self);
        if (__atomic_exchange_n(&peterson_inside, 1, __ATOMIC_ACQ_REL) != 0)
            return 1;
        // Give the other thread every opportunity to expose a broken lock.
        Sleep(0);
        Sleep(0);
        ++peterson_counter;
        store_release(&peterson_inside, 0);
        peterson_leave(self);
    }
    return 0;
}

// ---- Futex-style mutex ------------------------------------------------------
//
// State 0 is unlocked and 1 locked. Lock acquisition is one compare-exchange.
// A contender waits only while the state still has the value it observed, so
// an unlock between the observation and WaitOnAddress cannot be missed: the
// address comparison fails and the acquisition loop retries.

static volatile u64 futex_state;
static volatile u64 futex_inside;
static volatile u64 futex_wait_calls;
static volatile u64 futex_wake_calls;
static u64 futex_counter;

static void futex_lock(void) {
    for (;;) {
        u64 expected = 0;
        if (__atomic_compare_exchange_n(&futex_state, &expected, 1, 0,
                                        __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE))
            return;
        const u64 locked = 1;
        __atomic_fetch_add(&futex_wait_calls, 1, __ATOMIC_ACQ_REL);
        (void)WaitOnAddress((volatile void *)&futex_state, &locked, 8, 0xffffffffu);
    }
}

static void futex_unlock(void) {
    store_release(&futex_state, 0);
    __atomic_fetch_add(&futex_wake_calls, 1, __ATOMIC_ACQ_REL);
    WakeByAddressSingle((void *)&futex_state);
}

static u32 futex_worker(void *parameter) {
    const u64 self = (u64)parameter;
    (void)self;
    for (u64 iteration = 0; iteration < FUTEX_ITERATIONS; ++iteration) {
        futex_lock();
        if (__atomic_exchange_n(&futex_inside, 1, __ATOMIC_ACQ_REL) != 0)
            return 1;
        Sleep(0);
        Sleep(0);
        ++futex_counter;
        store_release(&futex_inside, 0);
        futex_unlock();
    }
    return 0;
}

// ---- Guest driver -----------------------------------------------------------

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

static void run_peterson(void) {
    struct guest_thread threads[2];
    peterson_flag[0] = 0;
    peterson_flag[1] = 0;
    peterson_turn = 0;
    peterson_inside = 0;
    peterson_counter = 0;
    start(&threads[0], peterson_worker, (void *)0);
    start(&threads[1], peterson_worker, (void *)1);
    join(&threads[0], 80);
    join(&threads[1], 84);
    CHECK(peterson_counter == 2 * PETERSON_ITERATIONS, 88);
    CHECK(peterson_inside == 0, 89);
}

static void run_futex(void) {
    struct guest_thread threads[FUTEX_THREADS];
    futex_state = 0;
    futex_inside = 0;
    futex_wait_calls = 0;
    futex_wake_calls = 0;
    futex_counter = 0;
    for (u64 index = 0; index < FUTEX_THREADS; ++index)
        start(&threads[index], futex_worker, (void *)index);
    for (u64 index = 0; index < FUTEX_THREADS; ++index)
        join(&threads[index], (u32)(90 + index * 4));
    CHECK(futex_counter == FUTEX_THREADS * FUTEX_ITERATIONS, 104);
    CHECK(futex_inside == 0, 105);
    CHECK(futex_wait_calls != 0, 106);
    CHECK(futex_wake_calls == FUTEX_THREADS * FUTEX_ITERATIONS, 107);
}

void entry(void) {
    run_peterson();
    run_futex();
    ExitProcess(0);
}
