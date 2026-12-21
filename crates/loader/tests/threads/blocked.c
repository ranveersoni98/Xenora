// SPDX-License-Identifier: GPL-3.0-or-later
//
// Blocked-versus-runnable witness for the guest thread scheduler. One worker
// parks in a wait; the other keeps executing and is the only thread that can
// end that wait. Every counter is exact, so a scheduler that stopped the
// runnable worker while the first was blocked would time out instead of
// reaching the asserted values, and a wait that lost its wake would never
// clear `done`.
//
// Both wait shapes the release-driven host park covers are exercised: a
// kernel-object wait (event) and a same-process address wait (WaitOnAddress),
// whose word is the actual waitable a parked host worker sleeps on.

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
IMPORT int WaitOnAddress(volatile void *, void *, u64, u32);
IMPORT void WakeByAddressSingle(const void *);

#define INFINITE 0xFFFFFFFFu
#define TICKS 2000

struct blocked_shared {
    volatile u64 blocked; // set by the waiter before it parks
    volatile u64 ticks;   // the runner's progress while it is parked
    volatile u64 done;    // set by the waiter after it woke
    volatile u32 word;    // address-wait compare word
    volatile u32 expected;
    volatile u64 joined; // main's WaitForMultipleObjects result
    HANDLE event;
    HANDLE handles[2];
};
#define S ((struct blocked_shared *)0x50000)

static u32 waiter_object(void *parameter) {
    (void)parameter;
    S->blocked = 1;
    WaitForSingleObject(S->event, INFINITE);
    S->done = 1;
    return 0;
}

static u32 runner_object(void *parameter) {
    (void)parameter;
    while (S->blocked == 0) {
    }
    for (u64 i = 0; i < TICKS; i++) S->ticks = S->ticks + 1;
    SetEvent(S->event);
    return 0;
}

void main_blocked_object(void) {
    S->event = CreateEventA(0, 0, 0, 0);
    S->handles[0] = CreateThread(0, 0, waiter_object, 0, 0, 0);
    S->handles[1] = CreateThread(0, 0, runner_object, 0, 0, 0);
    S->joined = WaitForMultipleObjects(2, S->handles, 1, INFINITE);
    for (u64 i = 0; i < 2; i++) CloseHandle(S->handles[i]);
    CloseHandle(S->event);
}

static u32 waiter_word(void *parameter) {
    (void)parameter;
    S->blocked = 1;
    while (WaitOnAddress(&S->word, (void *)&S->expected, 4, INFINITE) == 0) {
    }
    S->done = 1;
    return 0;
}

static u32 runner_word(void *parameter) {
    (void)parameter;
    while (S->blocked == 0) {
    }
    for (u64 i = 0; i < TICKS; i++) S->ticks = S->ticks + 1;
    S->word = 1;
    WakeByAddressSingle((const void *)&S->word);
    return 0;
}

void main_blocked_word(void) {
    S->word = 0;
    S->expected = 0;
    S->handles[0] = CreateThread(0, 0, waiter_word, 0, 0, 0);
    S->handles[1] = CreateThread(0, 0, runner_word, 0, 0, 0);
    S->joined = WaitForMultipleObjects(2, S->handles, 1, INFINITE);
    for (u64 i = 0; i < 2; i++) CloseHandle(S->handles[i]);
}
