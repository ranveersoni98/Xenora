// SPDX-License-Identifier: GPL-3.0-or-later

// Original freestanding Win64 desktop timer witnesses. Only the ABI fields
// needed by the public calls are declared here, without Windows SDK headers.
// Public contracts:
// https://github.com/MicrosoftDocs/sdk-api/tree/docs/sdk-api-src/content/synchapi
// https://github.com/MicrosoftDocs/sdk-api/tree/docs/sdk-api-src/content/profileapi
// https://github.com/MicrosoftDocs/sdk-api/blob/docs/sdk-api-src/content/timeapi/nf-timeapi-timegettime.md

#ifndef CASE
#define CASE 0
#endif

#define IMPORT __declspec(dllimport)

typedef unsigned int U32;
typedef unsigned long long U64;
typedef long long I64;
typedef void *Handle;

typedef struct {
    I64 QuadPart;
} LargeInteger;

_Static_assert(sizeof(U32) == 4 && sizeof(LargeInteger) == 8 && sizeof(Handle) == 8,
               "Win64 timer ABI");

IMPORT __declspec(noreturn) void ExitProcess(U32 status);
IMPORT int QueryPerformanceCounter(LargeInteger *counter);
IMPORT int QueryPerformanceFrequency(LargeInteger *frequency);

#define MIN_ELAPSED_MS 20u

static int read_counter(LargeInteger *counter) {
    return QueryPerformanceCounter(counter) && counter->QuadPart >= 0;
}

static int elapsed_enough(LargeInteger before, LargeInteger after,
                          LargeInteger frequency) {
    if (after.QuadPart < before.QuadPart)
        return 0;
    U64 hz = (U64)frequency.QuadPart;
    U64 elapsed = (U64)after.QuadPart - (U64)before.QuadPart;
    // Round the lower bound up to full ticks without multiplying an
    // arbitrary 64-bit frequency before dividing. A generous lower bound
    // permits the host's timer granularity without accepting an immediate return.
    U64 minimum = (hz / 1000u) * MIN_ELAPSED_MS +
                  ((hz % 1000u) * MIN_ELAPSED_MS + 999u) / 1000u;
    return elapsed >= minimum;
}

#if CASE == 0

typedef struct {
    void *opaque;
} SrwLock;

typedef struct {
    void *opaque;
} ConditionVariable;

_Static_assert(sizeof(SrwLock) == 8 && sizeof(ConditionVariable) == 8,
               "Win64 synchronization object width");

IMPORT void InitializeSRWLock(SrwLock *lock);
IMPORT void InitializeConditionVariable(ConditionVariable *condition);
IMPORT void AcquireSRWLockExclusive(SrwLock *lock);
IMPORT void ReleaseSRWLockExclusive(SrwLock *lock);
IMPORT int SleepConditionVariableSRW(ConditionVariable *condition,
                                    SrwLock *lock, U32 milliseconds, U32 flags);
IMPORT U32 GetLastError(void);

#define ERROR_TIMEOUT 1460u

static U32 run(void) {
    LargeInteger frequency, before, after;
    if (!QueryPerformanceFrequency(&frequency) || frequency.QuadPart <= 0)
        return 10;
    if (!read_counter(&before) || !read_counter(&after))
        return 11;
    if (after.QuadPart < before.QuadPart)
        return 12;

    SrwLock lock;
    ConditionVariable condition;
    InitializeSRWLock(&lock);
    InitializeConditionVariable(&condition);
    AcquireSRWLockExclusive(&lock);
    if (!read_counter(&before)) {
        ReleaseSRWLockExclusive(&lock);
        return 13;
    }

    // No other thread can satisfy the condition. Account for permitted
    // spurious wakes by retrying a bounded number of finite blocking waits.
    // Each call must release and reacquire the exclusive SRW lock.
    int timed_out = 0;
    for (U32 attempt = 0; attempt < 8u; ++attempt) {
        if (!SleepConditionVariableSRW(&condition, &lock, 50u, 0u)) {
            if (GetLastError() != ERROR_TIMEOUT) {
                ReleaseSRWLockExclusive(&lock);
                return 15;
            }
            timed_out = 1;
            break;
        }
    }
    ReleaseSRWLockExclusive(&lock);
    if (!timed_out)
        return 14;
    if (!read_counter(&after))
        return 16;
    if (!elapsed_enough(before, after, frequency))
        return 17;
    return 0;
}

#elif CASE == 1

typedef void (*TimerApcRoutine)(void *context, U32 time_low, U32 time_high);

IMPORT Handle CreateWaitableTimerW(void *attributes, int manual_reset,
                                   const unsigned short *name);
IMPORT int SetWaitableTimer(Handle timer, const LargeInteger *due_time,
                            int period, TimerApcRoutine completion,
                            void *context, int resume);
IMPORT U32 WaitForSingleObject(Handle object, U32 milliseconds);
IMPORT int CloseHandle(Handle object);

#define WAIT_OBJECT_0 0u
#define WAIT_TIMEOUT 258u

static U32 check_timer(Handle timer, LargeInteger frequency) {
    LargeInteger before, after;
    if (!read_counter(&before))
        return 22;

    // A negative due time is relative to the call; units are 100 ns.
    // Use a one-shot synchronization timer, which auto-resets on a wait.
    LargeInteger due = { -500000LL };
    if (!SetWaitableTimer(timer, &due, 0, (TimerApcRoutine)0, (void *)0, 0))
        return 23;
    if (WaitForSingleObject(timer, 2000u) != WAIT_OBJECT_0)
        return 24;

    if (!read_counter(&after))
        return 25;
    if (!elapsed_enough(before, after, frequency))
        return 26;
    if (WaitForSingleObject(timer, 0u) != WAIT_TIMEOUT)
        return 28;
    return 0;
}

static U32 run(void) {
    LargeInteger frequency;
    if (!QueryPerformanceFrequency(&frequency) || frequency.QuadPart <= 0)
        return 20;
    Handle timer = CreateWaitableTimerW((void *)0, 0, (const unsigned short *)0);
    if (!timer)
        return 21;
    U32 result = check_timer(timer, frequency);
    if (!CloseHandle(timer) && result == 0)
        return 29;
    return result;
}

#elif CASE == 2

IMPORT U32 timeGetTime(void);
IMPORT void Sleep(U32 milliseconds);

// Keep the multimedia clock witness separate so a missing waitable timer
// import cannot hide the timeGetTime boundary, or vice versa.
static U32 run(void) {
    LargeInteger frequency, before, after;
    if (!QueryPerformanceFrequency(&frequency) || frequency.QuadPart <= 0)
        return 30;
    if (!read_counter(&before))
        return 31;
    U32 milliseconds_before = timeGetTime();
    Sleep(50u);
    U32 milliseconds_after = timeGetTime();
    if (!read_counter(&after))
        return 32;
    if (!elapsed_enough(before, after, frequency))
        return 33;
    // Unsigned subtraction preserves elapsed time across one 32-bit wrap.
    // Allow coarse multimedia clock resolution while rejecting immediate
    // return or an implausibly large backward jump.
    U32 elapsed_ms = milliseconds_after - milliseconds_before;
    if (elapsed_ms < 10u || elapsed_ms > 60000u)
        return 34;
    return 0;
}

#else
#error Unsupported timer witness CASE
#endif

void entry(void) {
    ExitProcess(run());
}
