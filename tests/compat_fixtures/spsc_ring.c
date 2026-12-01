// SPDX-License-Identifier: GPL-3.0-or-later

// Original single-producer/single-consumer ring-buffer litmus fixture. It uses
// ordinary payload accesses, atomic publication indexes and Win32 thread
// services only; no runtime library or third-party locking.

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
#define MESSAGES 1024u
#define BASE 0x51c5c00000000000ull
#define EXPECTED_TOTAL 8921600ull

static volatile u64 payload[CAPACITY];
static volatile u64 head;
static volatile u64 tail;
static volatile u64 consumer_total;

static u64 expected(u64 index) {
    return BASE + index * 17u;
}

static u32 producer(void *parameter) {
    (void)parameter;
    for (u64 index = 1; index <= MESSAGES; ++index) {
        const u64 write = index - 1;
        while (write - __atomic_load_n(&tail, __ATOMIC_ACQUIRE) >= CAPACITY)
            Sleep(0);
        // The payload store is ordinary. The strongly ordered head publication
        // below must not become visible to the consumer before it.
        payload[write & MASK] = expected(index);
        __atomic_store_n(&head, index, __ATOMIC_SEQ_CST);
        if ((index & 15) == 0)
            Sleep(0);
    }
    return 0;
}

static u32 consumer(void *parameter) {
    (void)parameter;
    u64 total = 0;
    for (u64 index = 1; index <= MESSAGES; ++index) {
        const u64 read = index - 1;
        while (__atomic_load_n(&head, __ATOMIC_ACQUIRE) == read)
            Sleep(0);
        const u64 value = payload[read & MASK];
        CHECK(value == expected(index), 30);
        total += value - BASE;
        // The tail publication must not pass the payload read above.
        __atomic_store_n(&tail, index, __ATOMIC_SEQ_CST);
        if ((index & 15) == 8)
            Sleep(0);
    }
    consumer_total = total;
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
    struct guest_thread producer_thread;
    struct guest_thread consumer_thread;
    head = 0;
    tail = 0;
    consumer_total = 0;
    for (u64 index = 0; index < CAPACITY; ++index)
        payload[index] = 0;

    start(&producer_thread, producer, 0);
    start(&consumer_thread, consumer, 0);
    join(&producer_thread, 80);
    join(&consumer_thread, 84);

    CHECK(head == MESSAGES && tail == MESSAGES, 90);
    CHECK(consumer_total == EXPECTED_TOTAL, 91);
    ExitProcess(0);
}
