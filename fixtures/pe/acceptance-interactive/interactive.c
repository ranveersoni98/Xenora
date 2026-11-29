// SPDX-License-Identifier: GPL-3.0-or-later
//
// V6: an original interactive scene on the shared persistent-session ABI.
// Each input moves an integer camera, a background thread advances the
// object's wobble, the object is perspective-projected and drawn once, and the
// application state is appended to a journal. All projection is integer
// arithmetic in quarter pixels, so the host can predict every vertex.
//
// Input bits: 1 forward, 2 back, 4 left, 8 right, 16 turn, 32 next colour,
// 64 up, 128 down. Two bits are fault injections for negative controls:
// 0x40000000 makes shutdown keep an event open; 0x80000000 presents without
// drawing.

#include <stdint.h>

#include "../authored-session/xenora-session-v1.h"

typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)

IMPORT u64 CreateThread(void *security, u64 stack, u32 (*entry)(void *), void *parameter,
                        u32 flags, u32 *id);
IMPORT u64 CreateEventW(void *security, int manual_reset, int initial, const u16 *name);
IMPORT int SetEvent(u64 event);
IMPORT u32 WaitForSingleObject(u64 handle, u32 milliseconds);
IMPORT int CloseHandle(u64 handle);
IMPORT u64 CreateFileW(const u16 *path, u32 access, u32 share, void *security, u32 disposition,
                       u32 flags, u64 template_file);
IMPORT int WriteFile(u64 file, const void *bytes, u32 size, u32 *written, void *overlapped);
IMPORT void ExitProcess(u32 status);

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

int _fltused = 0;

static void require(int holds, u32 status) {
    if (!holds) ExitProcess(status);
}

struct state {
    int camera_x, camera_y, camera_z;
    int turn, colour;
    volatile int wobble, ticks;
};
static struct state state;

// The background task: one step per frame, quiescent at the input boundary.
static u64 tick_event, done_event;
static volatile int stopping;
static u32 background(void *parameter) {
    (void)parameter;
    for (;;) {
        require(WaitForSingleObject(tick_event, 0xffffffffu) == 0, 20);
        if (stopping) return 0;
        state.wobble = (state.wobble + 1) % 8;
        state.ticks = state.ticks + 1;
        require(SetEvent(done_event), 21);
    }
}

static int clamp(int value, int low, int high) {
    return value < low ? low : value > high ? high : value;
}

static void apply(u32 input) {
    state.camera_z = clamp(state.camera_z + (input & 1 ? 2 : 0) - (input & 2 ? 2 : 0), -40, 40);
    state.camera_x = clamp(state.camera_x - (input & 4 ? 2 : 0) + (input & 8 ? 2 : 0), -20, 20);
    state.camera_y = clamp(state.camera_y + (input & 64 ? 2 : 0) - (input & 128 ? 2 : 0), -20, 20);
    if (input & 16) state.turn = (state.turn + 1) & 3;
    if (input & 32) state.colour = (state.colour + 1) % 4;
}

static float vertices[3][4];

static void project(void) {
    static const int model[3][2] = {{-10, -8}, {10, -8}, {0, 12}};
    const int swing = state.wobble < 4 ? state.wobble : 8 - state.wobble;
    const int depth = 64 + 2 * swing - state.camera_z;
    for (int i = 0; i < 3; ++i) {
        int x = model[i][0], y = model[i][1];
        // Quarter turns about the view axis.
        for (int t = 0; t < state.turn; ++t) {
            const int old = x;
            x = y;
            y = -old;
        }
        const int screen_x = 128 + (x - state.camera_x) * 192 / depth;
        const int screen_y = 128 - (y - state.camera_y) * 192 / depth;
        vertices[i][0] = (float)screen_x / 128.0f - 1.0f;
        vertices[i][1] = 1.0f - (float)screen_y / 128.0f;
        vertices[i][2] = 0.5f;
        vertices[i][3] = 1.0f;
    }
}

static u64 device, queue, target, buffer;

static void draw(void) {
    static const u32 clear[4] = {0xff000000u, 0xff800000u, 0xff006000u, 0xff404040u};
    u64 allocator = 0, list = 0;
    require(XenoraCreateCommandAllocator(device, 0, &allocator) == 0, 30);
    require(XenoraCreateCommandList(device, allocator, 0, &list) == 0, 31);
    require(XenoraSetViewport(list, 64, 64) == 0, 32);
    require(XenoraSetRenderTarget(list, target, clear[state.colour]) == 0, 33);
    require(XenoraSetVertexBuffer(list, 0, buffer, 0, 16) == 0, 34);
    require(XenoraDraw(list, 3, 1, 0) == 0, 35);
    require(XenoraCloseCommandList(list) == 0, 36);
    require(XenoraExecuteCommandLists(queue, list) == 0, 37);
    require(XenoraDestroyCommandList(list) == 0, 38);
    require(XenoraDestroyCommandAllocator(allocator) == 0, 39);
}

void entry(void) {
    require(XenoraCreateDevice(&device) == 0, 1);
    require(XenoraCreateCommandQueue(device, 0, &queue) == 0, 2);
    require(XenoraCreateRenderTarget(device, 64, 64, &target) == 0, 3);
    require(XenoraCreateBuffer(device, vertices, sizeof vertices, &buffer) == 0, 4);
    tick_event = CreateEventW(0, 0, 0, 0);
    done_event = CreateEventW(0, 0, 0, 0);
    const u64 worker = CreateThread(0, 0, background, 0, 0, 0);
    require(tick_event && done_event && worker, 5);
    static const u16 path[] = {'C', ':', '\\', 'v', '6', '.', 'b', 'i', 'n', 0};
    const u64 journal = CreateFileW(path, 0x40000000u, 0, 0, 2, 0, 0);
    require(journal != ~0ull, 6);

    u32 input = 0, keep_event = 0;
    while (XenoraSessionNextInput(&input)) {
        keep_event |= input & 0x40000000u;
        apply(input);
        require(SetEvent(tick_event), 7);
        require(WaitForSingleObject(done_event, 0xffffffffu) == 0, 8);
        project();
        if (!(input & 0x80000000u)) draw();
        const int entry_values[8] = {(int)input,      state.camera_x, state.camera_y,
                                     state.camera_z,  state.turn,     state.colour,
                                     state.wobble,    state.ticks};
        u32 written = 0;
        require(WriteFile(journal, entry_values, sizeof entry_values, &written, 0), 9);
        require(XenoraSessionPresent(), 10);
    }

    stopping = 1;
    require(SetEvent(tick_event), 11);
    require(WaitForSingleObject(worker, 0xffffffffu) == 0, 12);
    require(CloseHandle(worker), 13);
    require(CloseHandle(journal), 14);
    require(CloseHandle(tick_event), 15);
    if (!keep_event) require(CloseHandle(done_event), 16);
    require(XenoraDestroyResource(buffer) == 0, 17);
    require(XenoraDestroyResource(target) == 0, 18);
    require(XenoraDestroyCommandQueue(queue) == 0, 19);
    require(XenoraDestroyDevice(device) == 0, 22);
    require(XenoraSessionFinish(), 23);
    ExitProcess(0);
}
