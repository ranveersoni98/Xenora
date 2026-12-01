// SPDX-License-Identifier: GPL-3.0-or-later

// Original multi-producer/multi-consumer ring-buffer litmus fixture. It uses
// ordinary payload accesses, per-cell sequence publication, atomic compare
// exchange and Win32 thread services only; no runtime library or third-party
// queue implementation.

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

#define CAPACITY 16u
#define MASK (CAPACITY - 1u)
#define PRODUCERS 3u
#define CONSUMERS 3u
#define MESSAGES 1024u
#define BASE 0x51c5c00000000000ull
#define EXPECTED_TOTAL 8921600ull

typedef struct {
    volatile u64 sequence;
    volatile u64 value;
} ring_cell;

static ring_cell cells[CAPACITY];
static volatile u64 enqueue_pos;
static volatile u64 dequeue_pos;
static volatile u64 produce_ticket;
static volatile u64 consumed_count;
static volatile u64 consumed_total;
static volatile u64 seen[MESSAGES + 1];

static u64 load_relaxed(volatile u64 *address) {
    return __atomic_load_n(address, __ATOMIC_RELAXED);
}

static u64 load_acquire(volatile u64 *address) {
    return __atomic_load_n(address, __ATOMIC_ACQUIRE);
}

static void store_release(volatile u64 *address, u64 value) {
    __atomic_store_n(address, value, __ATOMIC_RELEASE);
}

static u64 expected(u64 index) {
    return BASE + index * 17u;
}

// Bounded-array MPMC queue positions with one sequence number per cell. The
// positions never wrap in this bounded witness, so the sequence comparison can
// use exact machine ordering rather than modular difference arithmetic.
static void enqueue(u64 value) {
    u64 pos = load_relaxed(&enqueue_pos);
    for (;;) {
        ring_cell *cell = &cells[pos & MASK];
        const u64 sequence = load_acquire(&cell->sequence);
        if (sequence == pos) {
            u64 wanted = pos;
            if (__atomic_compare_exchange_n(&enqueue_pos, &wanted, pos + 1, 0,
                                            __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) {
                // The payload write is ordinary. Publishing this cell's
                // sequence with release ordering is what makes it visible.
                cell->value = value;
                store_release(&cell->sequence, pos + 1);
                return;
            }
            pos = load_relaxed(&enqueue_pos);
        } else if (sequence < pos) {
            Sleep(0);
            pos = load_relaxed(&enqueue_pos);
        } else {
            pos = load_relaxed(&enqueue_pos);
        }
    }
}

static int dequeue(u64 *value) {
    u64 pos = load_relaxed(&dequeue_pos);
    for (;;) {
        ring_cell *cell = &cells[pos & MASK];
        const u64 sequence = load_acquire(&cell->sequence);
        if (sequence == pos + 1) {
            u64 wanted = pos;
            if (__atomic_compare_exchange_n(&dequeue_pos, &wanted, pos + 1, 0,
                                            __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) {
                // The acquire sequence load synchronizes with the producer's
                // release publication before this ordinary payload read.
                *value = cell->value;
                store_release(&cell->sequence, pos + CAPACITY);
                return 1;
            }
            pos = load_relaxed(&dequeue_pos);
        } else if (sequence < pos + 1) {
            return 0;
        } else {
            pos = load_relaxed(&dequeue_pos);
        }
    }
}

static u32 producer(void *parameter) {
    const u64 self = (u64)parameter;
    for (;;) {
        const u64 ticket = __atomic_fetch_add(&produce_ticket, 1, __ATOMIC_ACQ_REL);
        if (ticket >= MESSAGES)
            return 0;
        enqueue(expected(ticket + 1));
        if ((ticket % PRODUCERS) == self)
            Sleep(0);
    }
}

static u32 consumer(void *parameter) {
    const u64 self = (u64)parameter;
    while (load_acquire(&consumed_count) < MESSAGES) {
        u64 value = 0;
        if (!dequeue(&value)) {
            Sleep(0);
            continue;
        }
        const u64 delta = value - BASE;
        CHECK(delta % 17u == 0, 30);
        const u64 index = delta / 17u;
        CHECK(index >= 1 && index <= MESSAGES, 31);
        CHECK(__atomic_fetch_add(&seen[index], 1, __ATOMIC_ACQ_REL) == 0, 32);
        __atomic_fetch_add(&consumed_total, delta, __ATOMIC_ACQ_REL);
        __atomic_fetch_add(&consumed_count, 1, __ATOMIC_ACQ_REL);
        if ((index % CONSUMERS) == self)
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
    struct guest_thread producers[PRODUCERS];
    struct guest_thread consumers[CONSUMERS];
    enqueue_pos = 0;
    dequeue_pos = 0;
    produce_ticket = 0;
    consumed_count = 0;
    consumed_total = 0;
    for (u64 index = 0; index < CAPACITY; ++index) {
        cells[index].sequence = index;
        cells[index].value = 0;
    }
    for (u64 index = 0; index <= MESSAGES; ++index)
        seen[index] = 0;

    for (u64 index = 0; index < PRODUCERS; ++index)
        start(&producers[index], producer, (void *)index);
    for (u64 index = 0; index < CONSUMERS; ++index)
        start(&consumers[index], consumer, (void *)index);
    for (u64 index = 0; index < PRODUCERS; ++index)
        join(&producers[index], (u32)(80 + index * 4));
    for (u64 index = 0; index < CONSUMERS; ++index)
        join(&consumers[index], (u32)(96 + index * 4));

    CHECK(consumed_count == MESSAGES, 110);
    CHECK(consumed_total == EXPECTED_TOTAL, 111);
    for (u64 index = 1; index <= MESSAGES; ++index)
        CHECK(seen[index] == 1, 112);
    ExitProcess(0);
}
