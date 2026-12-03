// SPDX-License-Identifier: GPL-3.0-or-later
// Original PE guest: nested serialized callbacks must not overlap.
typedef unsigned int u32;
typedef unsigned long long u64;
__declspec(dllimport) long XTaskQueueCreate(u32, u32, void**);
__declspec(dllimport) long XTaskQueueSubmitCallback(void*, u32, void*, void (*)(void*, u32));
__declspec(dllimport) long XTaskQueueSubmitDelayedCallback(void*, u32, u32, void*, void (*)(void*, u32));
__declspec(dllimport) void XTaskQueueCloseHandle(void*);
__declspec(dllimport) long XTaskQueueTerminate(void*, u32, void*, void*);
__declspec(dllimport) u32 GetCurrentThreadId(void);
__declspec(dllimport) void Sleep(u32);
typedef struct { void* queue; void* context; void* callback; unsigned char internal[32]; } XAsyncBlock;
typedef struct { XAsyncBlock* async; u64 bufferSize; void* buffer; void* context; } ProviderData;
__declspec(dllimport) long XAsyncBegin(XAsyncBlock*, void*, const void*, const char*, void*);
__declspec(dllimport) long XAsyncSchedule(XAsyncBlock*, u32);
__declspec(dllimport) void XAsyncComplete(XAsyncBlock*, long, u64);
__declspec(dllimport) long XAsyncGetStatus(XAsyncBlock*, u32);
static void* queue;
static volatile u32 active;
static volatile u32 count;
static volatile u32 bad;
static u32 main_thread;
static volatile u32 async_complete;
static volatile u32 async_cleanup;
static volatile u32 provider_delay;
static volatile u32 delayed_count;

static void delayed_callback(void* context, u32 cancelled) {
    if ((u64)context != 0x55 || cancelled || GetCurrentThreadId() == main_thread) bad = 10;
    delayed_count++;
}

static long provider(u32 op, ProviderData* data) {
    if (GetCurrentThreadId() == main_thread && op != 0) bad = 7;
    if (op == 0) return XAsyncSchedule(data->async, provider_delay);
    if (op == 1) { XAsyncComplete(data->async, 0, 0); return 0; }
    if (op == 4) { async_cleanup++; return 0; }
    bad = 8;
    return 0;
}

static void completion(XAsyncBlock* block) {
    if (GetCurrentThreadId() == main_thread || XAsyncGetStatus(block, 0) != 0) bad = 9;
    async_complete++;
}

static void callback(void* context, u32 cancelled) {
    u64 which = (u64)context;
    if (cancelled || GetCurrentThreadId() == main_thread) bad = 1;
    if (active++) bad = 2;
    if (which == 1) {
        if (XTaskQueueSubmitCallback(queue, 0, (void*)2, callback) != 0) bad = 3;
        Sleep(1);
        if (count != 0) bad = 4;
        count = 1;
    } else if (which == 2) {
        if (count != 1) bad = 5;
        count = 2;
    } else bad = 6;
    active--;
}

int launch_entry(void) {
    main_thread = GetCurrentThreadId();
    if (XTaskQueueCreate(2, 2, &queue) != 0 || !queue) return 10;
    if (XTaskQueueSubmitCallback(queue, 0, (void*)1, callback) != 0) return 11;
    for (u32 i = 0; i < 100 && count != 2 && bad == 0; i++) Sleep(1);
    if (count != 2 || bad != 0) return bad ? 20 + (int)bad : 12;
    XAsyncBlock block;
    block.queue = queue;
    block.context = 0;
    block.callback = (void*)completion;
    for (u32 i = 0; i < 32; i++) block.internal[i] = 0;
    if (XAsyncBegin(&block, 0, (void*)0x1234, "queue", (void*)provider) != 0) return 13;
    for (u32 i = 0; i < 100 && !async_complete && bad == 0; i++) Sleep(1);
    if (async_complete != 1 || async_cleanup != 1 || bad != 0) return bad ? 20 + (int)bad : 14;
    void* parallel_queue = 0;
    if (XTaskQueueCreate(1, 1, &parallel_queue) != 0 || !parallel_queue) return 15;
    XAsyncBlock parallel_block;
    parallel_block.queue = parallel_queue;
    parallel_block.context = 0;
    parallel_block.callback = (void*)completion;
    for (u32 i = 0; i < 32; i++) parallel_block.internal[i] = 0;
    provider_delay = 5;
    if (XAsyncBegin(&parallel_block, 0, (void*)0x5678, "parallel", (void*)provider) != 0) return 16;
    for (u32 i = 0; i < 100 && async_complete != 2 && bad == 0; i++) Sleep(1);
    if (async_complete != 2 || async_cleanup != 2 || bad != 0) return bad ? 20 + (int)bad : 17;
    if (XTaskQueueSubmitDelayedCallback(parallel_queue, 0, 5, (void*)0x55, delayed_callback) != 0) return 30;
    if (delayed_count != 0) return 31;
    for (u32 i = 0; i < 100 && delayed_count == 0 && bad == 0; i++) Sleep(1);
    if (delayed_count != 1 || bad != 0) return 32;
    if (XTaskQueueTerminate(parallel_queue, 1, 0, 0) != 0) return 18;
    XTaskQueueCloseHandle(parallel_queue);
    if (XTaskQueueTerminate(queue, 1, 0, 0) != 0) return 19;
    XTaskQueueCloseHandle(queue);
    return 0;
}
