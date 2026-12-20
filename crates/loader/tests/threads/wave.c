// SPDX-License-Identifier: GPL-3.0-or-later
//
// Overlap witness for the concurrent scheduler's parallel wave. Each worker
// keeps a private counter and scans every peer's counter twice in a row:
// `slots` is volatile, so the two reads are never merged or reordered, and a
// peer whose counter changed between them executed during the scan. `out[7]`
// records the largest number of threads ever seen executing at once (the
// scanner itself included). A scheduler that dispatches one slice at a time
// can never report more than two; a wave of N reports N.
//
// `scan` and `tick` are separate no-inline functions so no loop body holds
// both a memory read and its own backedge: the DBT forces such reads through
// the shared semantics, which a shared slice retries exclusively.

typedef unsigned long long u64;
typedef unsigned int u32;
typedef void *HANDLE;
typedef u32 (*START)(void *);

#define IMPORT __declspec(dllimport)
IMPORT HANDLE CreateThread(void *, u64, START, void *, u32, u32 *);
IMPORT u32 WaitForMultipleObjects(u32, const HANDLE *, int, u32);
IMPORT u32 WaitForSingleObject(HANDLE, u32);
IMPORT HANDLE CreateEventA(void *, int, int, const char *);
IMPORT int SetEvent(HANDLE);
IMPORT int CloseHandle(HANDLE);

#define INFINITE 0xFFFFFFFFu
#define THREAD(n) ((void *)(u64)(n))
#define WAVE_WORKERS 10
#define WAVE_SCANS 4000

struct wave_shared {
    volatile u64 out[8];
    volatile u64 slots[16];
    HANDLE handles[WAVE_WORKERS];
    HANDLE start;
};
#define S ((struct wave_shared *)0x50000)

static void __attribute__((noinline)) tick(u64 index) {
    S->slots[index] = S->slots[index] + 1;
}

static u64 __attribute__((noinline)) scan(u64 index) {
    u64 before0 = S->slots[0], before1 = S->slots[1];
    u64 before2 = S->slots[2], before3 = S->slots[3];
    u64 before4 = S->slots[4], before5 = S->slots[5];
    u64 before6 = S->slots[6], before7 = S->slots[7];
    u64 before8 = S->slots[8], before9 = S->slots[9];
    u64 after0 = S->slots[0], after1 = S->slots[1];
    u64 after2 = S->slots[2], after3 = S->slots[3];
    u64 after4 = S->slots[4], after5 = S->slots[5];
    u64 after6 = S->slots[6], after7 = S->slots[7];
    u64 after8 = S->slots[8], after9 = S->slots[9];
    u64 active = 1; // this thread is executing the scan
    if (index != 0 && before0 != after0) active++;
    if (index != 1 && before1 != after1) active++;
    if (index != 2 && before2 != after2) active++;
    if (index != 3 && before3 != after3) active++;
    if (index != 4 && before4 != after4) active++;
    if (index != 5 && before5 != after5) active++;
    if (index != 6 && before6 != after6) active++;
    if (index != 7 && before7 != after7) active++;
    if (index != 8 && before8 != after8) active++;
    if (index != 9 && before9 != after9) active++;
    return active;
}

static u32 worker(void *parameter) {
    u64 index = (u64)parameter;
    u64 best = 0;
    for (u64 step = 0; step < WAVE_SCANS; step++) {
        u64 active = scan(index);
        if (active > best) best = active;
        tick(index);
    }
    u64 seen = S->out[7];
    while (best > seen &&
           !__atomic_compare_exchange_n(&S->out[7], &seen, best, 0,
                                        __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)) {
    }
    return 0;
}

void main_wave(void) {
    for (u64 i = 0; i < WAVE_WORKERS; i++) S->handles[i] = CreateThread(0, 0, worker, THREAD(i), 0, 0);
    S->out[6] = WaitForMultipleObjects(WAVE_WORKERS, S->handles, 1, INFINITE);
    for (u64 i = 0; i < WAVE_WORKERS; i++) CloseHandle(S->handles[i]);
}

// The main guest thread is an executing slice too: it starts nine workers,
// releases them together, then scans the same counters as index 9 before it
// joins them. Only a scheduler that admits main into the wave can have ten
// scanners running at once, and every one of the ten counters must still read
// exactly WAVE_SCANS.
#define WAVE_SELF_WORKERS 9

static u32 waits_then_worker(void *parameter) {
    WaitForSingleObject(S->start, INFINITE);
    return worker(parameter);
}

void main_wave_self(void) {
    S->start = CreateEventA(0, 1, 0, 0);
    for (u64 i = 0; i < WAVE_SELF_WORKERS; i++)
        S->handles[i] = CreateThread(0, 0, waits_then_worker, THREAD(i), 0, 0);
    SetEvent(S->start);
    worker(THREAD(WAVE_SELF_WORKERS));
    S->out[6] = WaitForMultipleObjects(WAVE_SELF_WORKERS, S->handles, 1, INFINITE);
    for (u64 i = 0; i < WAVE_SELF_WORKERS; i++) CloseHandle(S->handles[i]);
}
