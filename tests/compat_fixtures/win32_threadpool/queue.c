// SPDX-License-Identifier: GPL-3.0-or-later
// Independently authored Win64 PE callback and cancellation witness.
typedef unsigned int u32;
typedef unsigned long long u64;
__declspec(dllimport) u32 GetCurrentThreadId(void);
__declspec(dllimport) void Sleep(u32);
__declspec(dllimport) int QueueUserWorkItem(u32 (*)(void*), void*, u32);
__declspec(dllimport) int CreateTimerQueueTimer(void**, void*, void (*)(void*, int), void*, u32, u32, u32);
__declspec(dllimport) int DeleteTimerQueueTimer(void*, void*, void*);
__declspec(dllimport) void* CreateThreadpoolWork(void (*)(void*, void*, void*), void*, void*);
__declspec(dllimport) void SubmitThreadpoolWork(void*);
__declspec(dllimport) void WaitForThreadpoolWorkCallbacks(void*, int);
__declspec(dllimport) void CloseThreadpoolWork(void*);
__declspec(dllimport) int CallbackMayRunLong(void*);
__declspec(dllimport) void DisassociateCurrentThreadFromCallback(void*);
static volatile u32 work_count, timer_count, cancelled_count, active_timer, finished_timer, bad;
static volatile u32 modern_count;
static u32 main_thread;
static u32 work(void* context) {
    if ((u64)context != 0x1234 || GetCurrentThreadId() == main_thread) bad = 1;
    work_count++;
    return 0;
}
static void timer(void* context, int fired) {
    if ((u64)context == 1) {
        if (!fired || GetCurrentThreadId() == main_thread) bad = 2;
        timer_count++;
    } else if ((u64)context == 3) {
        active_timer = 1;
        Sleep(5);
        finished_timer = 1;
    } else { cancelled_count++; }
}
static void modern(void* instance, void* context, void* object) {
    if (!instance || (u64)context != 0x5678 || !object) bad = 3;
    if (CallbackMayRunLong(instance) != 0) bad = 4;
    DisassociateCurrentThreadFromCallback(instance);
    modern_count++;
}
int launch_entry(void) {
    main_thread = GetCurrentThreadId();
    if (!QueueUserWorkItem(work, (void*)0x1234, 0)) return 10;
    void* first = 0;
    void* cancelled = 0;
    if (!CreateTimerQueueTimer(&first, 0, timer, (void*)1, 2, 0, 0) || !first) return 11;
    if (!CreateTimerQueueTimer(&cancelled, 0, timer, (void*)2, 100, 0, 0) || !cancelled) return 12;
    if (!DeleteTimerQueueTimer(0, cancelled, (void*)-1)) return 13;
    for (u32 n = 0; n < 100 && (work_count == 0 || timer_count == 0) && bad == 0; n++) Sleep(1);
    if (bad || work_count != 1 || timer_count != 1) return 20 + bad;
    if (!DeleteTimerQueueTimer(0, first, (void*)-1)) return 14;
    Sleep(110);
    if (cancelled_count != 0 || timer_count != 1) return 15;
    void* modern_work = CreateThreadpoolWork(modern, (void*)0x5678, 0);
    if (!modern_work) return 16;
    SubmitThreadpoolWork(modern_work);
    WaitForThreadpoolWorkCallbacks(modern_work, 0);
    if (modern_count != 1 || bad != 0) return 30 + bad;
    CloseThreadpoolWork(modern_work);
    void* running = 0;
    if (!CreateTimerQueueTimer(&running, 0, timer, (void*)3, 1, 0, 0)) return 17;
    for (u32 n = 0; n < 50 && !active_timer; n++) Sleep(1);
    if (!active_timer) return 18;
    if (!DeleteTimerQueueTimer(0, running, (void*)-1)) return 19;
    if (!finished_timer) return 21;
    return 0;
}
