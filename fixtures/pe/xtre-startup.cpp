// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest fixture for the unified XTRE startup slice. It exercises the
// opt-in synthetic Gaming Runtime lifecycle and the public XAsync provider
// protocol through standard imports, then exits with the first failed check.
// Microsoft documents XGameRuntimeInitialize early and XGameRuntimeUninitialize
// late; the concrete queue and provider calls below are Xenora's synthetic
// Windows-shaped fixture, not Xbox behavior.

struct XAsyncBlock {
    void* queue;
    void* context;
    void* callback;
    unsigned char internal[32];
};

struct ProviderData {
    XAsyncBlock* async;
    unsigned long long bufferSize;
    void* buffer;
    void* context;
};

extern "C" {
__declspec(dllimport) long XGameRuntimeInitialize();
__declspec(dllimport) long XGameRuntimeUninitialize();
__declspec(dllimport) long XTaskQueueCreate(unsigned int, unsigned int, void**);
__declspec(dllimport) long XTaskQueueDispatch(void*, unsigned int, unsigned int);
__declspec(dllimport) void XTaskQueueCloseHandle(void*);
__declspec(dllimport) long XAsyncBegin(XAsyncBlock*, void*, const void*, const char*, void*);
__declspec(dllimport) long XAsyncSchedule(XAsyncBlock*, unsigned int);
__declspec(dllimport) void XAsyncComplete(XAsyncBlock*, long, unsigned long long);
__declspec(dllimport) long XAsyncGetStatus(XAsyncBlock*, bool);
__declspec(dllimport) long XAsyncGetResult(XAsyncBlock*, const void*, unsigned long long, void*, unsigned long long*);
__declspec(dllimport) void ExitProcess(unsigned int);
}

static unsigned int operations[5];
static int completion_seen;
static int cleanup_seen;
static const char payload[8] = {'x', 't', 'r', 'e', '-', 'o', 'k', '!'};

static long provider(unsigned int operation, ProviderData* data) {
    if (operation < 5) {
        operations[operation] += 1;
    }
    if (operation == 0) {
        XAsyncSchedule(data->async, 0);
        return 0;
    }
    if (operation == 1) {
        XAsyncComplete(data->async, 0, 8);
        return 0;
    }
    if (operation == 2) {
        char* out = static_cast<char*>(data->buffer);
        unsigned long long count = data->bufferSize < 8 ? data->bufferSize : 8;
        for (unsigned long long index = 0; index < count; index++) {
            out[index] = payload[index];
        }
        return 0;
    }
    // XAsyncProvider.h numbers Cleanup 4, after Begin, DoWork, GetResult
    // and Cancel. The merged provider table follows that declaration order.
    if (operation == 4) {
        cleanup_seen = 1;
        return 0;
    }
    return 0;
}

static void completion(XAsyncBlock*) {
    completion_seen = 1;
}

extern "C" void entry() {
    if (XGameRuntimeInitialize() != 0) {
        ExitProcess(10);
    }
    // The synthetic lifecycle models one linked library: a second initialize
    // is idempotent.
    if (XGameRuntimeInitialize() != 0) {
        ExitProcess(11);
    }

    void* queue = 0;
    if (XTaskQueueCreate(0, 0, &queue) != 0 || queue == 0) {
        ExitProcess(12);
    }

    XAsyncBlock block;
    block.queue = queue;
    block.context = 0;
    block.callback = reinterpret_cast<void*>(&completion);
    for (int index = 0; index < 32; index++) {
        block.internal[index] = 0;
    }
    if (XAsyncBegin(&block, 0, reinterpret_cast<const void*>(0x58545245), "xtre-startup",
                    reinterpret_cast<void*>(&provider)) != 0) {
        ExitProcess(13);
    }
    if (operations[0] != 1) {
        ExitProcess(14);
    }
    XTaskQueueDispatch(queue, 0, 0);
    if (operations[1] != 1) {
        ExitProcess(15);
    }
    XTaskQueueDispatch(queue, 1, 0);
    if (!completion_seen) {
        ExitProcess(16);
    }
    if (XAsyncGetStatus(&block, false) != 0) {
        ExitProcess(17);
    }
    char result[8];
    for (int index = 0; index < 8; index++) {
        result[index] = 0;
    }
    unsigned long long used = 0;
    if (XAsyncGetResult(&block, reinterpret_cast<const void*>(0x58545245), 8, result, &used) != 0) {
        ExitProcess(18);
    }
    if (used != 8) {
        ExitProcess(19);
    }
    for (int index = 0; index < 8; index++) {
        if (result[index] != payload[index]) {
            ExitProcess(20);
        }
    }
    if (operations[2] != 1 || !cleanup_seen) {
        ExitProcess(21);
    }

    // Active GDK queue handles make teardown terminal in the synthetic
    // lifecycle, so close the one this fixture opened before uninitializing.
    XTaskQueueCloseHandle(queue);
    if (XGameRuntimeUninitialize() != 0) {
        ExitProcess(30);
    }
    if (XGameRuntimeInitialize() != 0) {
        ExitProcess(31);
    }
    if (XGameRuntimeUninitialize() != 0) {
        ExitProcess(32);
    }
    ExitProcess(0);
}
