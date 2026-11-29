// SPDX-License-Identifier: GPL-3.0-or-later
//
// The V4 application. It reads its configuration from standard input with
// ReadConsoleA (or with ReadFile when built with READFILE_INPUT), checks
// that it was relocated and its static TLS initialized, starts the synthetic
// Gaming Runtime, runs worker threads and task-queue callbacks, draws one
// frame, tears everything down and exits. A configuration problem exits with
// 20 (unparsable), 21 (missing key) or 22 (out of range) before any work.
//
// Built with UNSUPPORTED, it also imports a graphics call that does not exist.

typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)

IMPORT void EngineLog(const char *line);
IMPORT u64 GetStdHandle(u32 which);
IMPORT int ReadFile(u64 file, void *bytes, u32 size, u32 *read, void *overlapped);
IMPORT int ReadConsoleA(u64 console, void *bytes, u32 size, u32 *read, void *control);
IMPORT u64 CreateFileW(const u16 *path, u32 access, u32 share, void *security, u32 disposition,
                       u32 flags, u64 template_file);
IMPORT int WriteFile(u64 file, const void *bytes, u32 size, u32 *written, void *overlapped);
IMPORT int CloseHandle(u64 handle);
IMPORT u64 CreateThread(void *security, u64 stack, u32 (*entry)(void *), void *parameter,
                        u32 flags, u32 *id);
IMPORT u32 WaitForSingleObject(u64 handle, u32 milliseconds);
IMPORT int SwitchToThread(void);
IMPORT u32 GetEnvironmentVariableA(const char *name, char *value, u32 size);
IMPORT void ExitProcess(u32 status);

IMPORT int XGameRuntimeInitialize(void);
IMPORT void XGameRuntimeUninitialize(void);
IMPORT int XTaskQueueCreate(u32 work, u32 completion, void **queue);
IMPORT int XTaskQueueSubmitCallback(void *queue, u32 port, void *context,
                                    void (*callback)(void *, _Bool));
IMPORT _Bool XTaskQueueDispatch(void *queue, u32 port, u32 milliseconds);
IMPORT void XTaskQueueCloseHandle(void *queue);

IMPORT u32 XenoraCreateDevice(u64 *device);
IMPORT u32 XenoraCreateCommandQueue(u64 device, u32 type, u64 *queue);
IMPORT u32 XenoraCreateCommandAllocator(u64 device, u32 type, u64 *allocator);
IMPORT u32 XenoraCreateCommandList(u64 device, u64 allocator, u32 type, u64 *list);
IMPORT u32 XenoraCreateBuffer(u64 device, const void *data, u64 bytes, u64 *resource);
IMPORT u32 XenoraCreateRenderTarget(u64 device, u32 width, u32 height, u64 *resource);
IMPORT u32 XenoraSetVertexBuffer(u64 list, u32 slot, u64 resource, u64 offset, u64 stride);
IMPORT u32 XenoraSetRenderTarget(u64 list, u64 resource, u32 clear);
IMPORT u32 XenoraSetViewport(u64 list, u32 width, u32 height);
IMPORT u32 XenoraDraw(u64 list, u32 vertices, u32 instances, u32 start);
IMPORT u32 XenoraCloseCommandList(u64 list);
IMPORT u32 XenoraExecuteCommandLists(u64 queue, u64 list);
IMPORT u32 XenoraDestroyResource(u64 resource);
IMPORT u32 XenoraDestroyCommandList(u64 list);
IMPORT u32 XenoraDestroyCommandAllocator(u64 allocator);
IMPORT u32 XenoraDestroyCommandQueue(u64 queue);
IMPORT u32 XenoraDestroyDevice(u64 device);
#ifdef UNSUPPORTED
IMPORT u32 XenoraSetGraphicsRootConstantBufferView(u64 list, u32 parameter, u64 resource);
#endif

int _fltused = 0;

static u32 failures;
static void require(int holds) { failures += !holds; }

// Static TLS of the executable with a callback.
__declspec(allocate(".data")) static u32 tls_template[2] = {0x41505021u, 0};
static u32 tls_index;
static void tls_callback(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) EngineLog("app:tls-callback");
}
__declspec(allocate(".data")) static void *tls_callbacks[2] = {(void *)tls_callback, 0};
struct tls_directory {
    u64 start, end, index, callbacks;
    u32 zero_fill, characteristics;
};
#pragma section(".rdata$T", read)
__declspec(allocate(".rdata$T")) const struct tls_directory _tls_used = {
    (u64)tls_template, (u64)(tls_template + 2), (u64)&tls_index, (u64)tls_callbacks, 0, 0};

static u32 tls_word(void) {
    u64 array;
    __asm__ volatile("movq %%gs:0x58, %0" : "=r"(array));
    return ((u32 **)array)[tls_index][0];
}

// A pointer table that only works if the image's relocations were applied.
static const char *const volatile keys[3] = {"workers", "rounds", "frames"};

struct settings {
    u32 workers, rounds, frames;
};

static void reject(u32 status, const char *why) {
    EngineLog(why);
    ExitProcess(status);
}

// Parse "key=decimal" lines. Every key is required exactly once.
static u32 read_input(char *text, u32 capacity) {
    const u64 input = GetStdHandle((u32)-10);
    u32 length = 0;
    while (length < capacity) {
        u32 count = 0;
#ifdef READFILE_INPUT
        if (!ReadFile(input, text + length, capacity - length, &count, 0)) break;
#else
        if (!ReadConsoleA(input, text + length, capacity - length, &count, 0)) break;
#endif
        if (count == 0) break;
        length += count;
    }
    return length;
}

static struct settings configure(void) {
    char text[256];
    text[read_input(text, sizeof text - 1)] = 0;
    u32 values[3] = {0, 0, 0}, seen = 0;
    const char *p = text;
    while (*p) {
        int key = -1;
        for (int k = 0; k < 3 && key < 0; ++k) {
            const char *name = keys[k], *q = p;
            while (*name && *q == *name) ++name, ++q;
            if (!*name && *q == '=') key = k, p = q + 1;
        }
        if (key < 0 || (seen & (1u << key)) || *p < '0' || *p > '9') {
            reject(20, "app:config-unparsable");
        }
        u32 value = 0;
        while (*p >= '0' && *p <= '9' && value < 100000) value = value * 10 + (u32)(*p++ - '0');
        if (*p == '\r') ++p;
        if (*p != '\n') reject(20, "app:config-unparsable");
        ++p;
        values[key] = value;
        seen |= 1u << key;
    }
    if (seen != 7) reject(21, "app:config-incomplete");
    if (values[0] < 1 || values[0] > 8 || values[1] < 1 || values[1] > 1000 || values[2] > 4) {
        reject(22, "app:config-out-of-range");
    }
    const struct settings settings = {values[0], values[1], values[2]};
    return settings;
}

static volatile u64 total;
static u32 rounds;
static u32 worker(void *parameter) {
    const u64 weight = (u64)parameter;
    for (u32 r = 0; r < rounds; ++r) {
        __atomic_add_fetch(&total, weight * r, __ATOMIC_SEQ_CST);
        if (r % 16 == 0) SwitchToThread();
    }
    return 0;
}

static volatile u32 callbacks_run;
static void queued(void *context, _Bool canceled) {
    (void)context;
    if (!canceled) ++callbacks_run;
}

static float triangle[3][4] = {{-1, -1, 0.5f, 1}, {3, -1, 0.5f, 1}, {-1, 3, 0.5f, 1}};

static void draw_frames(u32 count) {
    u64 device = 0, queue = 0, target = 0, buffer = 0;
    require(XenoraCreateDevice(&device) == 0);
    require(XenoraCreateCommandQueue(device, 0, &queue) == 0);
    require(XenoraCreateRenderTarget(device, 4, 4, &target) == 0);
    require(XenoraCreateBuffer(device, triangle, sizeof triangle, &buffer) == 0);
    for (u32 i = 0; i < count; ++i) {
        u64 allocator = 0, list = 0;
        require(XenoraCreateCommandAllocator(device, 0, &allocator) == 0);
        require(XenoraCreateCommandList(device, allocator, 0, &list) == 0);
        require(XenoraSetViewport(list, 4, 4) == 0);
        require(XenoraSetRenderTarget(list, target, 0xff000000u) == 0);
        require(XenoraSetVertexBuffer(list, 0, buffer, 0, 16) == 0);
        require(XenoraDraw(list, 3, 1, 0) == 0);
        require(XenoraCloseCommandList(list) == 0);
        require(XenoraExecuteCommandLists(queue, list) == 0);
        require(XenoraDestroyCommandList(list) == 0);
        require(XenoraDestroyCommandAllocator(allocator) == 0);
    }
    require(XenoraDestroyResource(buffer) == 0);
    require(XenoraDestroyResource(target) == 0);
    require(XenoraDestroyCommandQueue(queue) == 0);
    require(XenoraDestroyDevice(device) == 0);
}

// "key=value" lines in decimal.
static u32 append(char *out, u32 at, const char *key, u64 value) {
    while (*key) out[at++] = *key++;
    char digits[20];
    u32 n = 0;
    do digits[n++] = (char)('0' + value % 10), value /= 10;
    while (value);
    while (n) out[at++] = digits[--n];
    out[at++] = '\n';
    return at;
}

void entry(void) {
    EngineLog("app:entry");
    const struct settings settings = configure();
    EngineLog("app:configured");

    require(tls_word() == 0x41505021u);
    // The package is mapped away from the preferred base 0x140000000.
    const u64 here = (u64)&entry;
    require(here >= 0x100000000ull && here < 0x140000000ull);
    char scope[16];
    require(GetEnvironmentVariableA("XENORA_STORAGE_SCOPE", scope, sizeof scope) == 9);

    require(XGameRuntimeInitialize() == 0);
    void *tasks = 0;
    require(XTaskQueueCreate(0, 0, &tasks) == 0);
    EngineLog("app:runtime-ready");

    rounds = settings.rounds;
    u64 threads[8];
    for (u64 i = 0; i < settings.workers; ++i) {
        threads[i] = CreateThread(0, 0, worker, (void *)(i + 1), 0, 0);
        require(threads[i] != 0);
        require(XTaskQueueSubmitCallback(tasks, 0, 0, queued) == 0);
    }
    while (XTaskQueueDispatch(tasks, 0, 0)) {}
    for (u32 i = 0; i < settings.workers; ++i) {
        require(WaitForSingleObject(threads[i], 0xffffffffu) == 0);
        require(CloseHandle(threads[i]));
    }
    EngineLog("app:workers-done");

    draw_frames(settings.frames);
#ifdef UNSUPPORTED
    require(XenoraSetGraphicsRootConstantBufferView(0, 0, 0) == 0);
#endif
    EngineLog("app:frames-done");

    char result[96];
    u32 length = append(result, 0, "total=", total);
    length = append(result, length, "callbacks=", callbacks_run);
    length = append(result, length, "failures=", failures);
    static const u16 path[] = {'C', ':', '\\', 'v', '4', '.', 'r', 'e', 's', 0};
    const u64 file = CreateFileW(path, 0x40000000u, 0, 0, 2, 0, 0);
    u32 written = 0;
    require(file != ~0ull && WriteFile(file, result, length, &written, 0) && CloseHandle(file));

    XTaskQueueCloseHandle(tasks);
    XGameRuntimeUninitialize();
    EngineLog("app:teardown");
    ExitProcess(failures != 0);
}
