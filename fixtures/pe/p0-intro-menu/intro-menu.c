// SPDX-License-Identifier: GPL-3.0-or-later
// Original PE32+ persistent-session fixture. Every frame is drawn by guest
// commands. The input sequence is provided through the public session seam.
#include <stdint.h>
#include "../authored-session/xenora-session-v1.h"

typedef unsigned int u32;
typedef unsigned long long u64;
#define IMPORT __declspec(dllimport)

IMPORT __declspec(noreturn) void ExitProcess(u32 status);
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

static void require(int condition, u32 status) {
    if (!condition) ExitProcess(status);
}

// Input bits: 1 next menu item; 2 previous item; 4/8 move the scene camera;
// 16 select. The intro runs for four submitted frames before the
// menu accepts selection. This fixture has no host-authored animation frames.
static float vertices[3][4];
static u64 device, queue, target;

static void triangle(int x, int y, int size) {
    const int px[3] = {x - size, x + size, x};
    const int py[3] = {y + size, y + size, y - size};
    for (int i = 0; i < 3; ++i) {
        vertices[i][0] = (float)px[i] / 32.0f - 1.0f;
        vertices[i][1] = 1.0f - (float)py[i] / 32.0f;
        vertices[i][2] = 0.5f;
        vertices[i][3] = 1.0f;
    }
}

static void draw(u32 clear) {
    u64 buffer = 0, allocator = 0, list = 0;
    require(XenoraCreateBuffer(device, vertices, sizeof vertices, &buffer) == 0, 10);
    require(XenoraCreateCommandAllocator(device, 0, &allocator) == 0, 11);
    require(XenoraCreateCommandList(device, allocator, 0, &list) == 0, 12);
    require(XenoraSetViewport(list, 64, 64) == 0, 13);
    require(XenoraSetRenderTarget(list, target, clear) == 0, 14);
    require(XenoraSetVertexBuffer(list, 0, buffer, 0, 16) == 0, 15);
    require(XenoraDraw(list, 3, 1, 0) == 0, 16);
    require(XenoraCloseCommandList(list) == 0, 17);
    require(XenoraExecuteCommandLists(queue, list) == 0, 18);
    require(XenoraDestroyCommandList(list) == 0, 19);
    require(XenoraDestroyCommandAllocator(allocator) == 0, 20);
    require(XenoraDestroyResource(buffer) == 0, 21);
    require(XenoraSessionPresent(), 22);
}

void entry(void) {
    require(XenoraCreateDevice(&device) == 0, 1);
    require(XenoraCreateCommandQueue(device, 0, &queue) == 0, 2);
    require(XenoraCreateRenderTarget(device, 64, 64, &target) == 0, 3);

    u32 input = 0, frames = 0, menu_item = 0;
    int camera = 0;
    int scene = 0; // 0 intro, 1 menu, 2 selected scene
    while (XenoraSessionNextInput(&input)) {
        if (scene == 0) {
            triangle(16 + (int)frames * 5, 32, 7);
            draw(0xff100808u);
            ++frames;
            if (frames == 4) scene = 1;
        } else if (scene == 1) {
            if (input & 1u) menu_item = (menu_item + 1u) & 1u;
            if (input & 2u) menu_item = (menu_item + 1u) & 1u;
            triangle(16, menu_item ? 42 : 22, 5);
            draw(0xff402010u);
            if (input & 16u) scene = 2;
        } else {
            camera += (input & 8u ? 2 : 0) - (input & 4u ? 2 : 0);
            if (camera > 16) camera = 16;
            if (camera < -16) camera = -16;
            triangle(32 - camera, 32, 9);
            draw(0xff104020u);
        }
    }
    require(XenoraDestroyResource(target) == 0, 23);
    require(XenoraDestroyCommandQueue(queue) == 0, 24);
    require(XenoraDestroyDevice(device) == 0, 25);
    require(XenoraSessionFinish(), 26);
    ExitProcess(0);
}
