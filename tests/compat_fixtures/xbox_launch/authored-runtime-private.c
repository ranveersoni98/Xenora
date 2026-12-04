// SPDX-License-Identifier: GPL-3.0-or-later
// Original fixture for the private xgameruntime.dll export surface: dynamic
// discovery of the six private names, InitializeApiImplEx2, QueryApiImpl for
// XThreadingImpl, task-queue slots 12/16/17/18/28, and the measured refusal of
// an unserved class and a foreign interface id.
typedef unsigned long long u64;
typedef unsigned int u32;

__declspec(dllimport) void *LoadLibraryA(const char *);
__declspec(dllimport) void *GetProcAddress(void *, const char *);
__declspec(dllimport) unsigned int FreeLibrary(void *);

typedef u64 (*fn_init2)(u32, u32, unsigned char, const void *);
typedef u64 (*fn_query)(const void *, const void *, void **);
typedef u64 (*fn_uninit)(void);
typedef u64 (*fn_unload)(void);

// XThreadingImpl's class id, also IXThreadingImpl's interface id.
static const unsigned char threading[16] = {
    0xcb, 0x7d, 0x3b, 0x07, 0xcf, 0x1f, 0x30, 0x40,
    0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28,
};
// An interface id no class serves.
static const unsigned char foreign_iid[16] = {
    0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
    0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00,
};

static int g_ran;
static int g_monitored;
static int g_work_ran;
static int g_completed_ran;

typedef struct XAsyncBlock {
    u64 queue;
    void *context;
    void (*callback)(struct XAsyncBlock *);
    unsigned char internal[32];
} XAsyncBlock;

static void on_dispatch(void *context) { *(int *)context = 1; }
static void on_monitor(void *context, u64 q, u32 port) {
    (void)q;
    (void)port;
    (*(int *)context)++;
}
static u64 on_async_work(XAsyncBlock *block) {
    if (block->context == (void *)0x1234ULL) g_work_ran++;
    return 0;
}
static void on_async_done(XAsyncBlock *block) {
    if (block->context == (void *)0x1234ULL) g_completed_ran++;
}

typedef u64 (*method)(void *, u64, u64, u64);
typedef u64 (*method0)(void *);
typedef u64 (*method1)(void *, u64);
typedef u64 (*method2)(void *, u64, u64);
typedef u64 (*method5)(void *, u64, u64, u64, u64);
typedef u64 (*method6)(void *, u64, u64, u64, u64, u64);

static method slot4(void *object, unsigned int index) {
    return (method)(((void **)*(void **)object)[index]);
}

static method1 slot1(void *object, unsigned int index) {
    return (method1)(((void **)*(void **)object)[index]);
}

static method2 slot2(void *object, unsigned int index) {
    return (method2)(((void **)*(void **)object)[index]);
}

static method5 slot5(void *object, unsigned int index) {
    return (method5)(((void **)*(void **)object)[index]);
}

static method6 slot6(void *object, unsigned int index) {
    return (method6)(((void **)*(void **)object)[index]);
}

int launch_entry(void) {
    void *module = LoadLibraryA("xgameruntime.dll");
    if (module == 0) return 1;

    fn_init2 init = (fn_init2)GetProcAddress(module, "InitializeApiImplEx2");
    fn_query query = (fn_query)GetProcAddress(module, "QueryApiImpl");
    fn_uninit uninit = (fn_uninit)GetProcAddress(module, "UninitializeApiImpl");
    fn_unload unload = (fn_unload)GetProcAddress(module, "DllCanUnloadNow");
    void *plain_init = GetProcAddress(module, "InitializeApiImpl");
    void *error_report = GetProcAddress(module, "XErrorReport");
    if (init == 0 || query == 0 || uninit == 0 || unload == 0) return 2;
    if (plain_init == 0 || error_report == 0) return 2;
    // Ordinal 4 names the same InitializeApiImplEx2 entry as the named lookup.
    if (GetProcAddress(module, (const char *)4) != (void *)init) return 3;

    if (init(10002, 7901, 2, 0) != 0) return 4;
    void *object = 0;
    if (query(threading, threading, &object) != 0 || object == 0) return 5;

    u64 queue = 0;
    // Slot 12: XTaskQueueCreate(MANUAL, MANUAL, &queue).
    if (slot4(object, 12)(object, 0, 0, (u64)&queue) != 0 || queue == 0) return 6;
    // Slot 28: XTaskQueueIsEmpty(queue, MANUAL).
    if (slot4(object, 28)(object, queue, 0, 0) != 1) return 7;
    // Slot 18: XTaskQueueSubmitCallback(queue, MANUAL, &g_ran, callback).
    if (slot5(object, 18)(object, queue, 0, (u64)&g_ran, (u64)&on_dispatch) != 0) return 8;
    if (slot4(object, 28)(object, queue, 0, 0) != 0) return 9;
    // Slot 16: XTaskQueueDispatch(queue, MANUAL, 0) runs the callback.
    if (slot4(object, 16)(object, queue, 0, 0) != 1) return 10;
    if (g_ran != 1) return 11;
    if (slot4(object, 28)(object, queue, 0, 0) != 1) return 12;
    // Slot 17: XTaskQueueCloseHandle(queue).
    if (slot4(object, 17)(object, queue, 0, 0) != 0) return 13;
    // Slot 25: XTaskQueueGetCurrentProcessTaskQueue(&current) succeeds and
    // hands back the process queue Xenora materializes on first use.
    u64 current = 0;
    if (slot4(object, 25)(object, (u64)&current, 0, 0) == 0) return 14;
    if (current == 0) return 14;

    // Slot 23/24: RegisterMonitor / UnregisterMonitor on an IMMEDIATE queue (3, 3),
    // plus Slot 6 (XAsyncRun), Slot 3 (XAsyncGetStatus), Slot 11 (XAsyncGetResult).
    u64 imm_queue = 0;
    if (slot4(object, 12)(object, 3, 3, (u64)&imm_queue) != 0 || imm_queue == 0) return 21;
    u64 mon_token = 0;
    if (slot5(object, 23)(object, imm_queue, (u64)&g_monitored, (u64)&on_monitor, (u64)&mon_token) != 0 || mon_token == 0) return 22;

    XAsyncBlock block;
    for (unsigned int i = 0; i < sizeof(block); ++i) ((unsigned char *)&block)[i] = 0;
    block.queue = imm_queue;
    block.context = (void *)0x1234ULL;
    block.callback = on_async_done;
    if (slot2(object, 6)(object, (u64)&block, (u64)&on_async_work) != 0) return 23;
    if (g_work_ran != 1 || g_completed_ran != 1 || g_monitored != 2) return 24;
    if (slot2(object, 3)(object, (u64)&block, 0) != 0) return 25;
    if (slot6(object, 11)(object, (u64)&block, 0, 0, 0, 0) != 0x80070032ULL) return 26;

    slot2(object, 24)(object, imm_queue, mon_token);
    if (slot4(object, 17)(object, imm_queue, 0, 0) != 0) return 27;

    // Slots 27/29/30: XThreadSetTimeSensitive / AssertNotTimeSensitive / IsTimeSensitive.
    if (slot1(object, 30)(object, 0) != 0) return 28;
    if (slot1(object, 27)(object, 1) != 0) return 29;
    if (slot1(object, 30)(object, 0) != 1) return 30;
    if (slot1(object, 27)(object, 0) != 0) return 31;
    if (slot1(object, 30)(object, 0) != 0) return 32;
    slot1(object, 29)(object, 0);

    // Slot 8: XAsyncBeginAlloc remains explicitly E_NOTIMPL.
    if (slot1(object, 8)(object, 0) != 0x80004001ULL) return 33;

    // An unserved class answers HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED).
    void *refused = (void *)1;
    if (query(foreign_iid, foreign_iid, &refused) != 0x80070032) return 15;
    if (refused != 0) return 15;
    // A served class with a foreign interface id answers E_NOINTERFACE.
    refused = (void *)1;
    if (query(threading, foreign_iid, &refused) != 0x80004002) return 16;
    if (refused != 0) return 16;

    if (((method0)(((void **)*(void **)object)[2]))(object) != 0) return 17;
    if (uninit() != 0) return 18;
    if (unload() != 0) return 19;
    if (FreeLibrary(module) != 1) return 20;
    return 0;
}
