// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic-seeded guest synchronization stress.
//!
//! One original freestanding x86-64 Windows C program is compiled with the
//! native ARM64 mingw-w64 toolchain and run as translated guest code under the
//! guest-thread scheduler. A fixed xorshift seed derives the workload shape
//! (auto-reset handshake rounds, manual-reset waiter count), and every
//! assertion is an interleaving-independent exact count:
//!
//! * auto-reset events: one set releases exactly one wait and leaves the
//!   latch empty (a handshake, so no set can be collapsed by design);
//! * manual-reset events: one set wakes every parked waiter and stays set
//!   until reset;
//! * counting semaphores, maximum 1 and maximum 32767: acquires equal posts,
//!   a release at the maximum fails whole, and a blocked wait times out
//!   exactly when no token can arrive;
//! * mutex ownership: recursive acquisition, non-owner release refusal and
//!   exactly one `WAIT_ABANDONED` after the owner exits without releasing;
//! * SRW locks: shared holders overlap, a writer excludes them, and
//!   `TryAcquire` honours the requested mode.
//!
//! A lost signal is any `INFINITE` wait that returns `WAIT_TIMEOUT` (counted
//! in `lost`) or any wait that fails (counted in `phantom`). Every worker also
//! records the handle and kind it is parked on, so a failure names the waiting
//! thread's target. A guest-side supervisor joins every worker with a finite
//! timeout and records a `wedge` if one never finishes; the Rust supervisor
//! bounds the whole run on a worker thread, so a scheduler wedge fails the
//! test instead of hanging it. On failure the shared block is dumped with
//! per-slot wait targets, best-effort object snapshots and every
//! expected/actual exact-count pair. On success this file is a regression
//! guard.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use xenora_loader::ExitReason;
use xenora_loader::ImportRegistry;
use xenora_loader::memory::GuestMemory;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};

#[cfg(target_os = "macos")]
use std::path::Path;

/// The original guest witness. It maps its shared block at [`SHARED`] with
/// `VirtualAlloc`, so the Rust side can read the recorded state after the run.
const SOURCE: &str = r##"typedef unsigned long long u64;
typedef unsigned int u32;
typedef void *HANDLE;
typedef u32 (*START)(void *);

#define IMPORT __declspec(dllimport)
IMPORT HANDLE CreateThread(void *, u64, START, void *, u32, u32 *);
IMPORT void ExitThread(u32);
IMPORT int TerminateThread(HANDLE, u32);
IMPORT u32 WaitForSingleObject(HANDLE, u32);
IMPORT HANDLE CreateEventA(void *, int, int, const char *);
IMPORT int SetEvent(HANDLE);
IMPORT int ResetEvent(HANDLE);
IMPORT HANDLE CreateSemaphoreA(void *, int, int, const char *);
IMPORT int ReleaseSemaphore(HANDLE, int, int *);
IMPORT HANDLE CreateMutexA(void *, int, const char *);
IMPORT int ReleaseMutex(HANDLE);
IMPORT void AcquireSRWLockExclusive(void *);
IMPORT void AcquireSRWLockShared(void *);
IMPORT void ReleaseSRWLockExclusive(void *);
IMPORT void ReleaseSRWLockShared(void *);
IMPORT u32 TryAcquireSRWLockExclusive(void *);
IMPORT u32 TryAcquireSRWLockShared(void *);
IMPORT void Sleep(u32);
IMPORT int SwitchToThread(void);
IMPORT u32 GetCurrentThreadId(void);
IMPORT int CloseHandle(HANDLE);
IMPORT void ExitProcess(u32);
IMPORT u32 GetLastError(void);
IMPORT void *VirtualAlloc(void *, u64, u32, u32);

#define SHARED_ADDR 0x50000
#define INFINITE 0xFFFFFFFFu
#define WAIT_TIMEOUT 258u
#define WAIT_ABANDONED 0x80u
#define WAIT_FAILED 0xFFFFFFFFu
#define ERROR_NOT_OWNER 288u
#define ERROR_TOO_MANY_POSTS 298u

typedef struct {
    volatile u64 magic;
    volatile u64 phase;
    volatile u64 lost;
    volatile u64 phantom;
    volatile u64 violations;
    volatile u64 wedge;
    volatile u64 fail;
    volatile u64 observed[16];
    volatile u64 timeouts[16];
    volatile u64 wait_target[16];
    volatile u64 wait_kind[16];
    volatile u64 obj_handle[16];
    volatile u64 obj_state[16];
    volatile u64 expected[16];
    volatile u64 actual[16];
    volatile u64 max_readers;
} Shared;

#define S ((Shared *)SHARED_ADDR)

static void dump_objects(void);
#define CHECK(c) do { if (!(c)) { S->fail = __LINE__; dump_objects(); ExitProcess(0xE000u | (u32)(__LINE__ & 0xFFF)); } } while (0)

static u64 g_rng = 0x9E3779B97F4A7C15ULL;
static u64 rnd(void) {
    u64 x = g_rng;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    g_rng = x;
    return x;
}

static void inc(volatile u64 *p) { __atomic_fetch_add((u64 *)p, 1, __ATOMIC_SEQ_CST); }

static void setmax(volatile u64 *p, u64 v) {
    u64 old = *p;
    while (v > old) {
        if (__atomic_compare_exchange_n((u64 *)p, &old, v, 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)) break;
    }
}

static HANDLE g_threads[16];

static u32 wait_tracked(HANDLE h, u64 slot, u64 kind) {
    S->wait_target[slot] = (u64)h;
    S->wait_kind[slot] = kind;
    u32 r = WaitForSingleObject(h, INFINITE);
    S->wait_target[slot] = 0;
    S->wait_kind[slot] = 0;
    if (r == WAIT_TIMEOUT) inc(&S->lost);
    else if (r == WAIT_FAILED) inc(&S->phantom);
    return r;
}

static void join_thread(HANDLE t) {
    u32 r = WaitForSingleObject(t, 5000);
    if (r != 0) { inc(&S->wedge); TerminateThread(t, 1); }
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t);
}

/* --- auto-reset event: one signal, one wake, handshake --------------- */
static HANDLE g_auto_data, g_auto_ack;

static u32 auto_consumer(void *arg) {
    u64 rounds = (u64)arg;
    for (u64 i = 0; i < rounds; i++) {
        u32 r = wait_tracked(g_auto_data, 0, 1);
        CHECK(r == 0);
        inc(&S->observed[0]);
        CHECK(SetEvent(g_auto_ack));
    }
    return 0;
}

static void scenario_auto(u64 rounds) {
    S->phase = 1;
    g_auto_data = CreateEventA(0, 0, 0, 0);
    g_auto_ack = CreateEventA(0, 0, 0, 0);
    CHECK(g_auto_data != 0 && g_auto_ack != 0);
    HANDLE t = CreateThread(0, 0, auto_consumer, (void *)rounds, 0, 0);
    CHECK(t != 0);
    for (u64 i = 0; i < rounds; i++) {
        CHECK(SetEvent(g_auto_data));
        CHECK(WaitForSingleObject(g_auto_ack, INFINITE) == 0);
    }
    join_thread(t);
    S->expected[0] = rounds;
    S->actual[0] = S->observed[0];
    CHECK(S->observed[0] == rounds);
    /* The auto-reset latch is consumed exactly once by each signal. */
    CHECK(WaitForSingleObject(g_auto_data, 0) == WAIT_TIMEOUT);
    CHECK(WaitForSingleObject(g_auto_ack, 0) == WAIT_TIMEOUT);
    CloseHandle(g_auto_data);
    CloseHandle(g_auto_ack);
}

/* --- manual-reset event: one set wakes every parked waiter ---------- */
static HANDLE g_manual;

static u32 manual_waiter(void *arg) {
    u64 id = (u64)arg;
    u32 r = wait_tracked(g_manual, id, 1);
    if (r == 0) inc(&S->observed[id]);
    else if (r == WAIT_TIMEOUT) inc(&S->timeouts[id]);
    else inc(&S->phantom);
    return 0;
}

static void scenario_manual(u64 n) {
    S->phase = 2;
    g_manual = CreateEventA(0, 1, 0, 0);
    CHECK(g_manual != 0);
    for (u64 i = 0; i < n; i++) { S->observed[i] = 0; S->timeouts[i] = 0; }
    for (u64 i = 0; i < n; i++) {
        g_threads[i] = CreateThread(0, 0, manual_waiter, (void *)i, 0, 0);
        CHECK(g_threads[i] != 0);
    }
    Sleep(5);
    CHECK(SetEvent(g_manual));
    for (u64 i = 0; i < n; i++) join_thread(g_threads[i]);
    u64 woken = 0;
    for (u64 i = 0; i < n; i++) {
        CHECK(S->observed[i] == 1);
        CHECK(S->timeouts[i] == 0);
        woken += S->observed[i];
    }
    S->expected[1] = n;
    S->actual[1] = woken;
    /* Manual-reset stays signaled, then clears on reset. */
    CHECK(WaitForSingleObject(g_manual, 0) == 0);
    CHECK(ResetEvent(g_manual));
    CHECK(WaitForSingleObject(g_manual, 0) == WAIT_TIMEOUT);
    CloseHandle(g_manual);
}

/* --- counting semaphore, maximum 1: mutual exclusion ---------------- */
static HANDLE g_sem1;
static volatile u64 g_inside;
static volatile u64 g_sem1_acq;

static u32 sem1_worker(void *arg) {
    u64 id = 1 + (u64)arg;
    for (u64 i = 0; i < 4; i++) {
        u32 r = wait_tracked(g_sem1, id, 2);
        CHECK(r == 0);
        inc(&g_sem1_acq);
        if (__atomic_exchange_n(&g_inside, 1, __ATOMIC_SEQ_CST) != 0) inc(&S->violations);
        for (volatile int k = 0; k < 2; k++) SwitchToThread();
        __atomic_store_n(&g_inside, 0, __ATOMIC_SEQ_CST);
        int prev = -1;
        if (!ReleaseSemaphore(g_sem1, 1, &prev)) inc(&S->violations);
        if (prev != 0) inc(&S->violations);
    }
    return 0;
}

static void scenario_sem1(u64 workers) {
    S->phase = 3;
    g_inside = 0;
    g_sem1_acq = 0;
    g_sem1 = CreateSemaphoreA(0, 1, 1, 0);
    CHECK(g_sem1 != 0);
    for (u64 i = 0; i < workers; i++) {
        g_threads[i] = CreateThread(0, 0, sem1_worker, (void *)i, 0, 0);
        CHECK(g_threads[i] != 0);
    }
    for (u64 i = 0; i < workers; i++) join_thread(g_threads[i]);
    S->expected[2] = workers * 4;
    S->actual[2] = g_sem1_acq;
    CHECK(g_sem1_acq == workers * 4);
    /* One token is back: take it, then a blocked wait must time out exactly. */
    CHECK(WaitForSingleObject(g_sem1, 0) == 0);
    CHECK(WaitForSingleObject(g_sem1, 20) == WAIT_TIMEOUT);
    CHECK(WaitForSingleObject(g_sem1, 0) == WAIT_TIMEOUT);
    int prev = -1;
    CHECK(ReleaseSemaphore(g_sem1, 1, &prev) && prev == 0);
    /* At maximum: a further release fails whole. */
    CHECK(!ReleaseSemaphore(g_sem1, 1, &prev));
    CHECK(GetLastError() == ERROR_TOO_MANY_POSTS);
    CHECK(WaitForSingleObject(g_sem1, 0) == 0);
    CloseHandle(g_sem1);
}

/* --- counting semaphore, maximum 32767 ------------------------------ */
static HANDLE g_big;
static volatile u64 g_big_taken;

static u32 big_consumer(void *arg) {
    u64 id = 8 + (u64)arg;
    for (u64 i = 0; i < 500; i++) {
        u32 r = wait_tracked(g_big, id, 2);
        CHECK(r == 0);
        inc(&g_big_taken);
    }
    return 0;
}

static u32 big_parked(void *arg) {
    (void)arg;
    u32 r = wait_tracked(g_big, 15, 2);
    CHECK(r == 0);
    inc(&g_big_taken);
    inc(&S->observed[15]);
    return 0;
}

static void scenario_big(u64 workers) {
    S->phase = 4;
    g_big_taken = 0;
    g_big = CreateSemaphoreA(0, 0, 32767, 0);
    CHECK(g_big != 0);
    int prev = -1;
    u64 expected = 0;
    CHECK(ReleaseSemaphore(g_big, 32767, &prev) && prev == 0);
    expected = 32767;
    CHECK(!ReleaseSemaphore(g_big, 1, &prev));
    CHECK(GetLastError() == ERROR_TOO_MANY_POSTS);
    for (u64 i = 0; i < workers; i++) {
        g_threads[i] = CreateThread(0, 0, big_consumer, (void *)i, 0, 0);
        CHECK(g_threads[i] != 0);
    }
    for (u64 i = 0; i < workers; i++) join_thread(g_threads[i]);
    expected -= workers * 500;
    CHECK(g_big_taken == workers * 500);
    /* Fill exactly to the maximum, then the next release fails whole. */
    u64 room = 32767 - expected;
    CHECK(ReleaseSemaphore(g_big, (int)room, &prev) && (u64)prev == expected);
    expected = 32767;
    CHECK(!ReleaseSemaphore(g_big, 1, &prev));
    CHECK(GetLastError() == ERROR_TOO_MANY_POSTS);
    CHECK(expected == 32767);
    CloseHandle(g_big);

    /* A waiter parks on an empty large-max semaphore and wakes on one post. */
    g_big = CreateSemaphoreA(0, 0, 32767, 0);
    CHECK(g_big != 0);
    HANDLE parked = CreateThread(0, 0, big_parked, 0, 0, 0);
    CHECK(parked != 0);
    Sleep(5);
    CHECK(ReleaseSemaphore(g_big, 1, &prev) && prev == 0);
    join_thread(parked);
    CHECK(S->observed[15] == 1);
    S->expected[3] = workers * 500 + 1;
    S->actual[3] = g_big_taken;
    CHECK(g_big_taken == workers * 500 + 1);
    CloseHandle(g_big);
}

/* --- mutex: ownership, recursion and abandonment -------------------- */
static HANDLE g_mutex, g_phase, g_go;
static volatile u64 g_abandoned;

static u32 mutex_holder(void *arg) {
    (void)arg;
    CHECK(WaitForSingleObject(g_mutex, INFINITE) == 0);
    CHECK(SetEvent(g_phase));
    CHECK(WaitForSingleObject(g_go, INFINITE) == 0);
    CHECK(ReleaseMutex(g_mutex));
    return 0;
}

static u32 mutex_thief(void *arg) {
    (void)arg;
    CHECK(!ReleaseMutex(g_mutex));
    CHECK(GetLastError() == ERROR_NOT_OWNER);
    return 0;
}

static u32 abandoned_owner(void *arg) {
    (void)arg;
    CHECK(WaitForSingleObject(g_mutex, INFINITE) == 0);
    CHECK(SetEvent(g_phase));
    ExitThread(7);
    return 0;
}

static void scenario_mutex(void) {
    S->phase = 5;
    g_mutex = CreateMutexA(0, 0, 0);
    g_phase = CreateEventA(0, 0, 0, 0);
    g_go = CreateEventA(0, 0, 0, 0);
    CHECK(g_mutex != 0 && g_phase != 0 && g_go != 0);
    HANDLE holder = CreateThread(0, 0, mutex_holder, 0, 0, 0);
    CHECK(holder != 0);
    CHECK(WaitForSingleObject(g_phase, INFINITE) == 0);
    CHECK(WaitForSingleObject(g_mutex, 0) == WAIT_TIMEOUT);
    HANDLE thief = CreateThread(0, 0, mutex_thief, 0, 0, 0);
    join_thread(thief);
    CHECK(SetEvent(g_go));
    join_thread(holder);
    /* Free, then recursive ownership needs one release per acquisition. */
    CHECK(WaitForSingleObject(g_mutex, 0) == 0);
    CHECK(WaitForSingleObject(g_mutex, 0) == 0);
    CHECK(ReleaseMutex(g_mutex));
    CHECK(ReleaseMutex(g_mutex));
    CHECK(WaitForSingleObject(g_mutex, 0) == WAIT_TIMEOUT);
    /* The owner ends without releasing: exactly one wait is abandoned. */
    HANDLE abandoned = CreateThread(0, 0, abandoned_owner, 0, 0, 0);
    CHECK(abandoned != 0);
    CHECK(WaitForSingleObject(g_phase, INFINITE) == 0);
    join_thread(abandoned);
    u32 r = WaitForSingleObject(g_mutex, INFINITE);
    if (r == WAIT_ABANDONED) inc(&g_abandoned);
    CHECK(r == WAIT_ABANDONED);
    CHECK(ReleaseMutex(g_mutex));
    CHECK(WaitForSingleObject(g_mutex, 0) == WAIT_TIMEOUT);
    S->expected[4] = 1;
    S->actual[4] = g_abandoned;
    CloseHandle(g_mutex);
    CloseHandle(g_phase);
    CloseHandle(g_go);
}

/* --- SRW lock: shared readers overlap, writers exclude --------------- */
static u64 g_srw;
static volatile u64 g_readers, g_writer, g_srw_overlap;

static u32 srw_reader(void *arg) {
    (void)arg;
    for (u64 i = 0; i < 40; i++) {
        AcquireSRWLockShared(&g_srw);
        u64 r = __atomic_add_fetch(&g_readers, 1, __ATOMIC_SEQ_CST);
        setmax(&S->max_readers, r);
        if (__atomic_load_n(&g_writer, __ATOMIC_SEQ_CST)) inc(&S->violations);
        for (volatile int k = 0; k < 2; k++) SwitchToThread();
        __atomic_sub_fetch(&g_readers, 1, __ATOMIC_SEQ_CST);
        ReleaseSRWLockShared(&g_srw);
    }
    return 0;
}

static u32 srw_writer(void *arg) {
    (void)arg;
    for (u64 i = 0; i < 40; i++) {
        AcquireSRWLockExclusive(&g_srw);
        __atomic_store_n(&g_writer, 1, __ATOMIC_SEQ_CST);
        if (__atomic_load_n(&g_readers, __ATOMIC_SEQ_CST)) inc(&S->violations);
        SwitchToThread();
        __atomic_store_n(&g_writer, 0, __ATOMIC_SEQ_CST);
        ReleaseSRWLockExclusive(&g_srw);
    }
    return 0;
}

static HANDLE g_srw_hold, g_srw_release;

static u32 srw_holder(void *arg) {
    (void)arg;
    AcquireSRWLockShared(&g_srw);
    CHECK(SetEvent(g_srw_hold));
    CHECK(WaitForSingleObject(g_srw_release, INFINITE) == 0);
    ReleaseSRWLockShared(&g_srw);
    return 0;
}

static void scenario_srw(void) {
    S->phase = 6;
    g_srw = 0;
    g_readers = 0;
    g_writer = 0;
    for (u64 i = 0; i < 3; i++) {
        g_threads[i] = CreateThread(0, 0, srw_reader, 0, 0, 0);
        CHECK(g_threads[i] != 0);
    }
    for (u64 i = 3; i < 5; i++) {
        g_threads[i] = CreateThread(0, 0, srw_writer, 0, 0, 0);
        CHECK(g_threads[i] != 0);
    }
    for (u64 i = 0; i < 5; i++) join_thread(g_threads[i]);
    CHECK(S->violations == 0);

    /* Deterministic overlap: a second shared holder enters while one holds. */
    g_srw_hold = CreateEventA(0, 0, 0, 0);
    g_srw_release = CreateEventA(0, 0, 0, 0);
    CHECK(g_srw_hold != 0 && g_srw_release != 0);
    HANDLE holder = CreateThread(0, 0, srw_holder, 0, 0, 0);
    CHECK(holder != 0);
    CHECK(WaitForSingleObject(g_srw_hold, INFINITE) == 0);
    AcquireSRWLockShared(&g_srw);
    if ((TryAcquireSRWLockExclusive(&g_srw) & 0xFF) == 0) g_srw_overlap = 1;
    ReleaseSRWLockShared(&g_srw);
    CHECK(SetEvent(g_srw_release));
    join_thread(holder);
    S->expected[5] = 1;
    S->actual[5] = g_srw_overlap;

    AcquireSRWLockExclusive(&g_srw);
    CHECK((TryAcquireSRWLockExclusive(&g_srw) & 0xFF) == 0);
    CHECK((TryAcquireSRWLockShared(&g_srw) & 0xFF) == 0);
    ReleaseSRWLockExclusive(&g_srw);
    CHECK((TryAcquireSRWLockExclusive(&g_srw) & 0xFF) != 0);
    ReleaseSRWLockExclusive(&g_srw);
    CloseHandle(g_srw_hold);
    CloseHandle(g_srw_release);
}

/* Best-effort object snapshot for a failed CHECK: handles plus the logical
   counters each scenario maintains. Diagnostic only; values race. */
static void dump_objects(void) {
    S->obj_handle[0] = (u64)g_auto_data;
    S->obj_state[0] = 0;
    S->obj_handle[1] = (u64)g_manual;
    S->obj_state[1] = 0;
    S->obj_handle[2] = (u64)g_sem1;
    S->obj_state[2] = g_sem1_acq;
    S->obj_handle[3] = (u64)g_big;
    S->obj_state[3] = g_big_taken;
    S->obj_handle[4] = (u64)g_mutex;
    S->obj_state[4] = g_abandoned;
    S->obj_handle[5] = (u64)&g_srw;
    S->obj_state[5] = (g_readers & 0xFFFF) | (g_writer << 16) | (S->max_readers << 32);
}

void start(void) {
    void *shared = VirtualAlloc((void *)SHARED_ADDR, 0x1000, 0x3000, 4);
    if (shared != (void *)SHARED_ADDR) ExitProcess(1);
    S->magic = 0x584E53594E435354ULL;
    for (u64 i = 0; i < 16; i++) {
        S->expected[i] = 0;
        S->actual[i] = 0;
    }
    u64 auto_rounds = 64 + (rnd() & 63);
    u64 manual_waiters = 4 + (rnd() & 3);

    scenario_auto(auto_rounds);
    scenario_manual(manual_waiters);
    scenario_sem1(4);
    scenario_big(4);
    scenario_mutex();
    scenario_srw();

    S->expected[6] = 0;
    S->actual[6] = S->lost;
    S->expected[7] = 0;
    S->actual[7] = S->phantom;
    S->expected[8] = 0;
    S->actual[8] = S->violations;
    S->expected[9] = 0;
    S->actual[9] = S->wedge;
    S->phase = 99;
    CHECK(S->lost == 0);
    CHECK(S->phantom == 0);
    CHECK(S->violations == 0);
    CHECK(S->wedge == 0);
    ExitProcess(0);
}
"##;

/// Guest address of the shared diagnostic block.
const SHARED: u64 = 0x50000;
/// `XNSYNCST`: written by the guest once the block is mapped.
const MAGIC: u64 = 0x584E_5359_4E43_5354;

// Field indices in `struct Shared`, in declaration order (all u64).
const F_MAGIC: u64 = 0;
const F_PHASE: u64 = 1;
const F_LOST: u64 = 2;
const F_PHANTOM: u64 = 3;
const F_VIOLATIONS: u64 = 4;
const F_WEDGE: u64 = 5;
const F_FAIL: u64 = 6;
const F_OBSERVED: u64 = 7;
const F_TIMEOUTS: u64 = 23;
const F_WAIT_TARGET: u64 = 39;
const F_WAIT_KIND: u64 = 55;
const F_OBJ_HANDLE: u64 = 71;
const F_OBJ_STATE: u64 = 87;
const F_EXPECTED: u64 = 103;
const F_ACTUAL: u64 = 119;
const F_MAX_READERS: u64 = 135;

/// Exact-count pairs the guest records: (label, slot).
const PAIRS: [&str; 10] = [
    "auto-reset handshake rounds observed",
    "manual-reset waiters woken",
    "semaphore(max 1) acquisitions",
    "semaphore(max 32767) tokens taken",
    "abandoned mutex waits",
    "SRW shared-overlap proof",
    "lost signals",
    "phantom signals",
    "ownership/exclusion violations",
    "supervisor wedges",
];

/// Scheduling quanta. Different quanta perturb the interleaving; every exact
/// count is an invariant, so both runs must agree with their own workload.
const QUANTA: [usize; 2] = [7, 64];

/// The guest entry and all its threads share this instruction budget.
const BUDGET: usize = 60_000_000;

/// Bound for the whole supervised run on a worker thread.
const SUPERVISOR: Duration = Duration::from_secs(240);

struct Summary {
    exit: ExitReason,
    magic: u64,
    pairs: Vec<(u64, u64)>,
    detail: String,
}

#[test]
fn seeded_guest_sync_stress_has_no_lost_signals_or_ownership_slips() {
    let executable = build_witness();
    let bytes = std::fs::read(&executable).expect("read the compiled witness");

    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut outcomes = Vec::new();
        for quantum in QUANTA {
            match run_one(&bytes, quantum) {
                Ok(summary) => outcomes.push((quantum, summary)),
                Err(error) => {
                    let _ = sender.send(Err(error));
                    return;
                }
            }
        }
        let _ = sender.send(Ok(outcomes));
    });

    let outcomes = match receiver.recv_timeout(SUPERVISOR) {
        Ok(Ok(outcomes)) => outcomes,
        Ok(Err(error)) => panic!("{error}"),
        Err(mpsc::RecvTimeoutError::Timeout) => panic!(
            "supervisor: the sync stress did not return within {SUPERVISOR:?}. \
             A guest thread is wedged in a wait whose object was never signaled; \
             the shared block cannot be read because the scheduler never returned. \
             Re-run with XENORA_POLL_TRACE=1 for the object each waiter polls"
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("supervisor: the sync stress worker thread panicked before returning")
        }
    };

    for (quantum, summary) in outcomes {
        assert_eq!(
            summary.magic, MAGIC,
            "quantum {quantum}: the guest never published its shared block\n{}",
            summary.detail
        );
        assert_eq!(
            summary.exit,
            ExitReason::ProcessExit(0),
            "quantum {quantum}: guest exited early\n{}",
            summary.detail
        );
        for (slot, (expected, actual)) in summary.pairs.iter().enumerate() {
            assert_eq!(
                actual, expected,
                "quantum {quantum}: exact count {slot} ({}): expected {expected}, got {actual}\n{}",
                PAIRS[slot], summary.detail
            );
        }
    }
}

fn run_one(bytes: &[u8], quantum: usize) -> Result<Summary, String> {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let layout = StartupLayout {
        image_base: 0x2_5000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let result = run_synthetic_startup_scheduled(
        bytes,
        layout,
        imports,
        Arc::clone(&state),
        BUDGET,
        quantum,
        |_| {},
    )
    .map_err(|error| format!("quantum {quantum}: startup failed: {error}"))?;

    let memory = &result.image.memory;
    let read = |index: u64| memory.read_u64(SHARED + 8 * index).unwrap_or(u64::MAX);
    let pairs = (0..PAIRS.len() as u64)
        .map(|slot| (read(F_EXPECTED + slot), read(F_ACTUAL + slot)))
        .collect();
    Ok(Summary {
        exit: result.execution.exit_reason,
        magic: read(F_MAGIC),
        pairs,
        detail: describe(memory),
    })
}

/// Print the shared block: counters, every guest thread's wait target, the
/// best-effort object snapshots and the exact-count pairs.
fn describe(memory: &GuestMemory) -> String {
    let read = |index: u64| memory.read_u64(SHARED + 8 * index).unwrap_or(u64::MAX);
    let mut text = format!(
        "shared block: magic={:#x} phase={} lost={} phantom={} violations={} wedge={} \
         fail_line={} max_readers={}\n",
        read(F_MAGIC),
        read(F_PHASE),
        read(F_LOST),
        read(F_PHANTOM),
        read(F_VIOLATIONS),
        read(F_WEDGE),
        read(F_FAIL),
        read(F_MAX_READERS),
    );
    for slot in 0..16 {
        let target = read(F_WAIT_TARGET + slot);
        let kind = read(F_WAIT_KIND + slot);
        let observed = read(F_OBSERVED + slot);
        let timeouts = read(F_TIMEOUTS + slot);
        if target != 0 || observed != 0 || timeouts != 0 {
            let kind = match kind {
                1 => "event",
                2 => "semaphore",
                3 => "mutex",
                4 => "SRW lock",
                _ => "none",
            };
            text.push_str(&format!(
                "  guest thread slot {slot}: wait_target={target:#x} ({kind}) \
                 observed={observed} timeouts={timeouts}\n"
            ));
        }
    }
    for object in 0..16 {
        let handle = read(F_OBJ_HANDLE + object);
        if handle != 0 {
            text.push_str(&format!(
                "  object {object}: handle={handle:#x} state={:#x}\n",
                read(F_OBJ_STATE + object)
            ));
        }
    }
    for (slot, (expected, actual)) in (0..PAIRS.len() as u64)
        .map(|slot| (read(F_EXPECTED + slot), read(F_ACTUAL + slot)))
        .enumerate()
    {
        let mismatch = if expected == actual {
            ""
        } else {
            "  <-- MISMATCH"
        };
        text.push_str(&format!(
            "  exact count {slot} ({}): expected={expected} actual={actual}{mismatch}\n",
            PAIRS[slot]
        ));
    }
    text
}

fn build_witness() -> PathBuf {
    let output = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("sync-stress-{}", std::process::id()));
    std::fs::create_dir_all(&output).expect("create the witness directory");
    let source = output.join("sync_stress.c");
    std::fs::write(&source, SOURCE).expect("write the witness source");
    let executable = output.join("sync_stress.exe");

    let compiler = guest_compiler();
    let build = Command::new(&compiler)
        .args([
            "-O1",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-ffreestanding",
            "-fno-stack-protector",
            "-nostdlib",
            "-nostartfiles",
            "-Wl,-e,start",
        ])
        .arg(&source)
        .args(["-lkernel32", "-o"])
        .arg(&executable)
        .output()
        .unwrap_or_else(|error| panic!("run {}: {error}", compiler.display()));
    assert!(
        build.status.success(),
        "witness build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    executable
}

fn guest_compiler() -> PathBuf {
    let compiler = std::env::var_os("MINGW_GCC")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let homebrew = PathBuf::from("/opt/homebrew/bin/x86_64-w64-mingw32-gcc");
            if homebrew.is_file() {
                homebrew
            } else {
                PathBuf::from("x86_64-w64-mingw32-gcc")
            }
        });
    #[cfg(target_os = "macos")]
    {
        let compiler = if compiler.components().count() == 1 {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|directory| directory.join(&compiler))
                .find(|path| path.is_file())
                .expect("find a native mingw-w64 compiler (set MINGW_GCC)")
        } else {
            compiler
        };
        require_arm64(&compiler);
        for program in ["cc1", "as", "ld", "collect2"] {
            let output = Command::new(&compiler)
                .arg(format!("-print-prog-name={program}"))
                .output()
                .expect("locate a mingw-w64 component");
            assert!(output.status.success(), "locate mingw-w64 {program}");
            require_arm64(Path::new(String::from_utf8_lossy(&output.stdout).trim()));
        }
        compiler
    }
    #[cfg(not(target_os = "macos"))]
    {
        compiler
    }
}

#[cfg(target_os = "macos")]
fn require_arm64(tool: &Path) {
    let archs = Command::new("lipo")
        .arg("-archs")
        .arg(tool)
        .output()
        .expect("run lipo");
    assert!(
        archs.status.success()
            && String::from_utf8_lossy(&archs.stdout)
                .split_whitespace()
                .any(|arch| arch == "arm64"),
        "native ARM64 host tool required: {}",
        tool.display()
    );
}
