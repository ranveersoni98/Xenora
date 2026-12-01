// SPDX-License-Identifier: GPL-3.0-or-later

// Original bounded lock-free ring-buffer stress fixture. It uses only the
// compiler's atomic builtins and the Win32 thread services Xenora already
// exposes; no runtime library and no third-party queue implementation.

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

#define SPSC_CAPACITY 16u
#define SPSC_MESSAGES 4096u

#define MPMC_CAPACITY 16u
#define MPMC_PRODUCERS 2u
#define MPMC_CONSUMERS 2u
#define MPMC_PER_PRODUCER 1024u
#define MPMC_MESSAGES (MPMC_PRODUCERS * MPMC_PER_PRODUCER)

static u64 load_acquire(volatile u64 *address) {
    return __atomic_load_n(address, __ATOMIC_ACQUIRE);
}

static void store_release(volatile u64 *address, u64 value) {
    __atomic_store_n(address, value, __ATOMIC_RELEASE);
}

// ---- Single producer, single consumer -------------------------------------

struct spsc_ring {
    volatile u64 head;
    volatile u64 tail;
    u64 values[SPSC_CAPACITY];
};

static struct spsc_ring spsc;
static volatile u64 spsc_consumer_error;

static u32 spsc_producer(void *unused) {
    (void)unused;
    for (u64 sequence = 1; sequence <= SPSC_MESSAGES; ++sequence) {
        for (;;) {
            const u64 head = load_acquire(&spsc.head);
            const u64 tail = load_acquire(&spsc.tail);
            if (tail - head < SPSC_CAPACITY)
                break;
            Sleep(0);
        }
        const u64 tail = load_acquire(&spsc.tail);
        spsc.values[tail & (SPSC_CAPACITY - 1)] = sequence;
        store_release(&spsc.tail, tail + 1);
    }
    return 0;
}

static u32 spsc_consumer(void *unused) {
    (void)unused;
    for (u64 expected = 1; expected <= SPSC_MESSAGES; ++expected) {
        for (;;) {
            const u64 head = load_acquire(&spsc.head);
            const u64 tail = load_acquire(&spsc.tail);
            if (tail != head) {
                const u64 value = spsc.values[head & (SPSC_CAPACITY - 1)];
                if (value != expected) {
                    spsc_consumer_error = 1;
                    return 1;
                }
                store_release(&spsc.head, head + 1);
                break;
            }
            Sleep(0);
        }
    }
    return 0;
}

// ---- Multiple producers, multiple consumers --------------------------------
//
// Every cell owns a sequence number. Initially cell i is free for enqueue
// position i. A producer may reserve a cell only while that sequence equals
// its enqueue position; publishing the value changes the sequence to position
// + 1. A consumer may reserve the cell only then, and after reading it makes
// the cell free for the position one capacity later. The position counters
// are monotone in this bounded test, so successful positions are unique and
// their order can be recorded directly.

struct mpmc_cell {
    volatile u64 sequence;
    u64 value;
};

struct mpmc_ring {
    volatile u64 enqueue_position;
    volatile u64 dequeue_position;
    struct mpmc_cell cells[MPMC_CAPACITY];
};

static struct mpmc_ring mpmc;
static volatile u64 consumed_total;
static volatile u64 seen[MPMC_MESSAGES];
static volatile u64 dequeue_order[MPMC_MESSAGES];
static volatile u64 consumer_errors[MPMC_CONSUMERS];

static int mpmc_try_push(u64 value) {
    u64 position = load_acquire(&mpmc.enqueue_position);
    for (;;) {
        struct mpmc_cell *cell = &mpmc.cells[position & (MPMC_CAPACITY - 1)];
        const u64 sequence = load_acquire(&cell->sequence);
        if (sequence == position) {
            if (__atomic_compare_exchange_n(
                    &mpmc.enqueue_position, &position, position + 1, 0,
                    __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) {
                cell->value = value;
                store_release(&cell->sequence, position + 1);
                return 1;
            }
            // A failed compare-exchange reloads position with the current value.
        } else if (sequence < position) {
            return 0;
        } else {
            position = load_acquire(&mpmc.enqueue_position);
        }
    }
}

static int mpmc_try_pop(u64 *value, u64 *position_out) {
    u64 position = load_acquire(&mpmc.dequeue_position);
    for (;;) {
        struct mpmc_cell *cell = &mpmc.cells[position & (MPMC_CAPACITY - 1)];
        const u64 sequence = load_acquire(&cell->sequence);
        if (sequence == position + 1) {
            if (__atomic_compare_exchange_n(
                    &mpmc.dequeue_position, &position, position + 1, 0,
                    __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) {
                *value = cell->value;
                *position_out = position;
                store_release(&cell->sequence, position + MPMC_CAPACITY);
                return 1;
            }
        } else if (sequence < position + 1) {
            return 0;
        } else {
            position = load_acquire(&mpmc.dequeue_position);
        }
    }
}

static u64 message(u64 producer, u64 sequence) {
    return ((producer + 1) << 56) | sequence;
}

static u32 mpmc_producer(void *parameter) {
    const u64 producer = (u64)parameter;
    for (u64 sequence = 0; sequence < MPMC_PER_PRODUCER; ++sequence) {
        while (!mpmc_try_push(message(producer, sequence)))
            Sleep(0);
    }
    return 0;
}

static u32 mpmc_consumer(void *parameter) {
    const u64 consumer = (u64)parameter;
    while (load_acquire(&consumed_total) < MPMC_MESSAGES) {
        u64 value = 0;
        u64 position = 0;
        if (!mpmc_try_pop(&value, &position)) {
            Sleep(0);
            continue;
        }
        dequeue_order[position] = value;
        const u64 producer = (value >> 56) - 1;
        const u64 sequence = value & 0x00ffffffffffffffull;
        if (producer >= MPMC_PRODUCERS || sequence >= MPMC_PER_PRODUCER) {
            consumer_errors[consumer] = 1;
            return 1;
        }
        const u64 slot = producer * MPMC_PER_PRODUCER + sequence;
        if (__atomic_fetch_or(&seen[slot], 1, __ATOMIC_ACQ_REL) != 0) {
            consumer_errors[consumer] = 2;
            return 2;
        }
        __atomic_fetch_add(&consumed_total, 1, __ATOMIC_ACQ_REL);
    }
    return 0;
}

// ---- Guest driver -----------------------------------------------------------

struct guest_thread {
    u64 handle;
    u32 (*entry)(void *);
    void *parameter;
};

static void start(struct guest_thread *thread, u32 (*entry)(void *), void *parameter) {
    thread->entry = entry;
    thread->parameter = parameter;
    thread->handle = CreateThread(0, 0, thread->entry, thread->parameter, 0, 0);
    CHECK(thread->handle != 0, 70);
}

static void join(struct guest_thread *thread, u32 check) {
    u32 status = 0xffffffffu;
    CHECK(WaitForSingleObject(thread->handle, 1000) == 0, check);
    CHECK(GetExitCodeThread(thread->handle, &status) && status == 0, check + 1);
    CHECK(CloseHandle(thread->handle), check + 2);
}

static void run_spsc(void) {
    struct guest_thread threads[2];
    spsc.head = 0;
    spsc.tail = 0;
    spsc_consumer_error = 0;
    start(&threads[0], spsc_producer, 0);
    start(&threads[1], spsc_consumer, 0);
    join(&threads[0], 80);
    join(&threads[1], 84);
    CHECK(spsc_consumer_error == 0, 88);
    CHECK(spsc.head == SPSC_MESSAGES && spsc.tail == SPSC_MESSAGES, 89);
}

static void run_mpmc(void) {
    struct guest_thread producers[MPMC_PRODUCERS];
    struct guest_thread consumers[MPMC_CONSUMERS];
    mpmc.enqueue_position = 0;
    mpmc.dequeue_position = 0;
    consumed_total = 0;
    for (u64 index = 0; index < MPMC_CAPACITY; ++index) {
        mpmc.cells[index].sequence = index;
        mpmc.cells[index].value = 0;
    }
    for (u64 index = 0; index < MPMC_MESSAGES; ++index) {
        seen[index] = 0;
        dequeue_order[index] = 0;
    }
    for (u64 index = 0; index < MPMC_CONSUMERS; ++index)
        consumer_errors[index] = 0;

    for (u64 index = 0; index < MPMC_PRODUCERS; ++index)
        start(&producers[index], mpmc_producer, (void *)index);
    for (u64 index = 0; index < MPMC_CONSUMERS; ++index)
        start(&consumers[index], mpmc_consumer, (void *)index);
    for (u64 index = 0; index < MPMC_PRODUCERS; ++index)
        join(&producers[index], (u32)(90 + index * 4));
    for (u64 index = 0; index < MPMC_CONSUMERS; ++index)
        join(&consumers[index], (u32)(100 + index * 4));

    CHECK(consumed_total == MPMC_MESSAGES, 110);
    for (u64 index = 0; index < MPMC_CONSUMERS; ++index)
        CHECK(consumer_errors[index] == 0, (u32)(111 + index));
    for (u64 index = 0; index < MPMC_MESSAGES; ++index)
        CHECK(seen[index] == 1, 114);

    u64 expected[MPMC_PRODUCERS];
    for (u64 index = 0; index < MPMC_PRODUCERS; ++index)
        expected[index] = 0;
    for (u64 position = 0; position < MPMC_MESSAGES; ++position) {
        const u64 value = dequeue_order[position];
        const u64 producer = (value >> 56) - 1;
        const u64 sequence = value & 0x00ffffffffffffffull;
        CHECK(producer < MPMC_PRODUCERS && sequence < MPMC_PER_PRODUCER, 115);
        CHECK(sequence == expected[producer], 116);
        expected[producer] = sequence + 1;
    }
    for (u64 index = 0; index < MPMC_PRODUCERS; ++index)
        CHECK(expected[index] == MPMC_PER_PRODUCER, 117);
}

void entry(void) {
    run_spsc();
    run_mpmc();
    ExitProcess(0);
}
