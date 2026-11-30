// SPDX-License-Identifier: GPL-3.0-or-later
//
// V8: one loop built three ways. It calls a runtime service, calls a local
// function (LOCAL) or makes no call at all (EMPTY). The empty build is the
// loop's own cost.

typedef unsigned int u32;
typedef unsigned long long u64;

__declspec(dllimport) u32 GetCurrentProcessId(void);
__declspec(dllimport) void ExitProcess(u32 status);

#define CALLS 100000u

#if defined(LOCAL)
__declspec(noinline) static u32 local_id(void) {
    volatile u32 id = 0x1000;
    return id;
}
#endif

void entry(void) {
    volatile u32 sum = 0;
#if defined(EMPTY)
    volatile u32 value = 0x1000;
#define CALL() value
#else
#if defined(LOCAL)
    u32 (*volatile call)(void) = local_id;
#else
    u32 (*volatile call)(void) = GetCurrentProcessId;
#endif
#define CALL() call()
#endif
    const u32 first = CALL();
    for (u32 i = 0; i < CALLS; ++i) sum += CALL() == first;
    // Every call answered the same way.
    ExitProcess(sum == CALLS ? 0 : 1);
}
