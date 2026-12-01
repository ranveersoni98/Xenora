// SPDX-License-Identifier: GPL-3.0-or-later

// Original message-passing litmus fixture. It uses ordinary data accesses,
// locked publication and acknowledgement, and Win32 thread services only.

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
#define ROUNDS 64u

static volatile u64 payload[THREADS][ROUNDS];
static volatile u64 observed[THREADS][ROUNDS];
static volatile u64 publish[ROUNDS][THREADS];
static volatile u64 acknowledge[ROUNDS][THREADS];

static u64 expected(u64 thread, u64 round) {
    return 0xc0ffee0000000000ull + round * 16u + thread;
}

static u32 consumer(void *parameter) {
    const u64 self = (u64)parameter;
    for (u64 round = 0; round < ROUNDS; ++round) {
        // The flag read is intentionally ordinary. On the guest architecture
        // it cannot be reordered after the dependent payload read below.
        while (*(volatile u64 *)&publish[round][self] == 0)
            Sleep(0);
        const u64 value = *(volatile u64 *)&payload[self][round];
        CHECK(value == expected(self, round), (u32)(30 + self));
        observed[self][round] = value;
        // The acknowledgement is also a locked publication. It must not pass
        // the payload read above.
        CHECK(__sync_val_compare_and_swap(&acknowledge[round][self], 0, 1) == 0,
              (u32)(40 + self));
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
    for (u64 index = 0; index < THREADS; ++index)
        start(&threads[index], consumer, (void *)index);

    for (u64 round = 0; round < ROUNDS; ++round) {
        for (u64 thread = 0; thread < THREADS; ++thread) {
            // Write the payload with an ordinary store, then publish the flag
            // with LOCK CMPXCHG. The store must not pass the publication.
            payload[thread][round] = expected(thread, round);
            CHECK(__sync_val_compare_and_swap(&publish[round][thread], 0, 1) == 0, 50);
        }
        for (u64 thread = 0; thread < THREADS; ++thread) {
            while (*(volatile u64 *)&acknowledge[round][thread] == 0)
                Sleep(0);
        }
    }

    for (u64 index = 0; index < THREADS; ++index)
        join(&threads[index], (u32)(80 + index * 4));

    u64 total = 0;
    for (u64 thread = 0; thread < THREADS; ++thread) {
        for (u64 round = 0; round < ROUNDS; ++round) {
            CHECK(observed[thread][round] == expected(thread, round), 96);
            total += observed[thread][round] - 0xc0ffee0000000000ull;
        }
    }
    // sum(thread + round * 16) for four threads and 64 rounds.
    CHECK(total == 129408u, 97);
    ExitProcess(0);
}
