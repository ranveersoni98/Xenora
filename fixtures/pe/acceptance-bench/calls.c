// SPDX-License-Identifier: GPL-3.0-or-later
//
// V8: the same loop calling either a runtime service or a local function, so
// the difference between the two builds is the cost of service dispatch.

typedef unsigned int u32;
typedef unsigned long long u64;

__declspec(dllimport) u32 GetCurrentProcessId(void);
__declspec(dllimport) void ExitProcess(u32 status);

#define CALLS 100000u

#ifdef LOCAL
__declspec(noinline) static u32 local_id(void) {
    volatile u32 id = 0x1000;
    return id;
}
#endif

void entry(void) {
    volatile u32 sum = 0;
    u32 first = 0;
#ifdef LOCAL
    u32 (*volatile call)(void) = local_id;
#else
    u32 (*volatile call)(void) = GetCurrentProcessId;
#endif
    first = call();
    for (u32 i = 0; i < CALLS; ++i) sum += call() == first;
    // Every call answered the same way.
    ExitProcess(sum == CALLS ? 0 : 1);
}
