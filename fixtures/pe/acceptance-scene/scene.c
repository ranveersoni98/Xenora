// SPDX-License-Identifier: GPL-3.0-or-later
//
// V5: an original guest that renders through the guest graphics services and
// exports every frame for the host to check. It never inspects a pixel; the
// expected pixels are computed by tests/acceptance/src/scene.rs.
//
// Frames: a flat draw, a flat 16-bit indexed draw, a textured draw, a textured
// 32-bit indexed draw, two draws in one command list, and a repeat of the
// first frame after the negative controls. A failed submission is recorded and
// the guest carries on, so one missing contract does not hide the others.

typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)

IMPORT u32 XenoraCreateDevice(u64 *device);
IMPORT u32 XenoraCreateCommandQueue(u64 device, u32 type, u64 *queue);
IMPORT u32 XenoraCreateFence(u64 device, u64 initial, u64 *fence);
IMPORT u32 XenoraQueueSignal(u64 queue, u64 fence, u64 value);
IMPORT u32 XenoraQueueWait(u64 queue, u64 fence, u64 value);
IMPORT u32 XenoraGetFenceCompletedValue(u64 fence, u64 *value);
IMPORT u32 XenoraDestroyFence(u64 fence);
IMPORT u32 XenoraCreateCommandAllocator(u64 device, u32 type, u64 *allocator);
IMPORT u32 XenoraCreateCommandList(u64 device, u64 allocator, u32 type, u64 *list);
IMPORT u32 XenoraCreateBuffer(u64 device, const void *data, u64 bytes, u64 *resource);
IMPORT u32 XenoraCreateRenderTarget(u64 device, u32 width, u32 height, u64 *resource);
IMPORT u32 XenoraCreateTexture2D(u64 device, u32 width, u32 height, u32 format, const void *data,
                                 u64 *resource);
IMPORT u32 XenoraCreateDescriptorHeap(u64 device, u32 type, u32 count, u64 *heap);
IMPORT u32 XenoraCreateShaderResourceView(u64 device, u64 heap, u32 slot, u64 resource,
                                          u32 format);
IMPORT u32 XenoraCreateSampler(u64 device, u64 heap, u32 slot, u32 filter, u32 u, u32 v, u32 w);
IMPORT u32 XenoraCreateRootSignature(u64 device, u32 srv, u32 sampler, u64 *signature);
IMPORT u32 XenoraSetDescriptorHeaps(u64 list, u64 srv_heap, u64 sampler_heap);
IMPORT u32 XenoraSetGraphicsRootSignature(u64 list, u64 signature);
IMPORT u32 XenoraSetGraphicsRootDescriptorTable(u64 list, u32 parameter, u64 heap, u32 slot);
IMPORT u32 XenoraSetVertexBuffer(u64 list, u32 slot, u64 resource, u64 offset, u64 stride);
IMPORT u32 XenoraSetIndexBuffer(u64 list, u64 resource, u64 offset, u32 format);
IMPORT u32 XenoraSetRenderTarget(u64 list, u64 resource, u32 clear);
IMPORT u32 XenoraSetViewport(u64 list, u32 width, u32 height);
IMPORT u32 XenoraDraw(u64 list, u32 vertices, u32 instances, u32 start);
IMPORT u32 XenoraDrawIndexed(u64 list, u32 indices, u32 instances, u64 start_and_base);
IMPORT u32 XenoraCloseCommandList(u64 list);
IMPORT u32 XenoraResetCommandList(u64 list, u64 allocator);
IMPORT u32 XenoraExecuteCommandLists(u64 queue, u64 list);
IMPORT u32 XenoraReadbackResource(u64 resource, void *out, u64 bytes);
IMPORT u32 XenoraGetLastFrameInfo(u32 *info);
IMPORT u32 XenoraDestroyResource(u64 resource);
IMPORT u32 XenoraDestroyDescriptorHeap(u64 heap);
IMPORT u32 XenoraDestroyCommandList(u64 list);
IMPORT u32 XenoraDestroyCommandAllocator(u64 allocator);
IMPORT u32 XenoraDestroyCommandQueue(u64 queue);
IMPORT u32 XenoraDestroyDevice(u64 device);

IMPORT u64 CreateFileW(const u16 *path, u32 access, u32 share, void *security, u32 disposition,
                       u32 flags, u64 template_file);
IMPORT int WriteFile(u64 file, const void *bytes, u32 size, u32 *written, void *overlapped);
IMPORT int CloseHandle(u64 handle);
IMPORT void ExitProcess(u32 status);

#define WIDTH 64
#define HEIGHT 64
#define FRAME_BYTES (WIDTH * HEIGHT * 4)
#define FRAMES 6
#define NEGATIVES 14
#define UNWRITTEN 0xcd

int _fltused = 0;

void *memset(void *destination, int value, u64 count) {
    volatile unsigned char *bytes = (volatile unsigned char *)destination;
    for (u64 i = 0; i < count; ++i) bytes[i] = (unsigned char)value;
    return destination;
}

struct frame_record {
    u32 execute;
    u32 signal;
    u32 completed;
    u32 backend;
    u32 width;
    u32 height;
    u32 draws;
    u32 readback;
    unsigned char pixels[FRAME_BYTES];
};

static struct {
    u32 magic;
    u32 frames;
    u32 negatives;
    u32 setup_failures;
    u32 cleanup_failures;
    u32 negative[NEGATIVES];
    struct frame_record frame[FRAMES];
} report;

// Triangles in pixel coordinates, quarter-pixel aligned so that no pixel
// centre lies on an edge. Clip space is x / 32 - 1 and 1 - y / 32.
#define X(px) ((px) / 32.0f - 1.0f)
#define Y(py) (1.0f - (py) / 32.0f)
#define A0 4.25f, 6.25f
#define A1 58.25f, 10.25f
#define A2 12.25f, 55.25f
#define B0 60.25f, 59.25f
#define B1 8.25f, 52.25f
#define B2 40.25f, 4.25f
#define FLAT2(px, py) {X(px), Y(py), 0.5f, 1.0f}
#define FLAT(p) FLAT2(p)
// The texture coordinate is the pixel position over 64.
#define TEXTURED2(px, py) {X(px), Y(py), 0.5f, 1.0f, (px) / 64.0f, (py) / 64.0f, 0.0f, 0.0f}
#define TEXTURED(p) TEXTURED2(p)

static float flat_vertices[6][4] = {FLAT(A0), FLAT(A1), FLAT(A2), FLAT(B0), FLAT(B1), FLAT(B2)};
static float textured_vertices[6][8] = {TEXTURED(A0), TEXTURED(A1), TEXTURED(A2),
                                        TEXTURED(B0), TEXTURED(B1), TEXTURED(B2)};
// A two-byte offset and start index 1 select indices 3, 4, 5.
static u16 indices16[5] = {0, 0, 3, 4, 5};
static u32 indices32[3] = {3, 4, 5};
static u32 first_three[3] = {0, 1, 2};
static u32 out_of_range[3] = {0, 1, 99};
static unsigned char texels[4 * 4 * 4];

#define CLEAR(r, g, b) ((u32)(r) | ((u32)(g) << 8) | ((u32)(b) << 16) | 0xff000000u)

static u64 device, queue, fence, target, flat_buffer, textured_buffer, index16_buffer,
    index32_buffer, first_buffer, bad_index_buffer, texture, srv_heap, sampler_heap, signature;

static void setup_check(u32 result) { report.setup_failures += result != 0; }
// One bit per destroy site, so a refused destroy names itself: bit 0 is a
// command list, bit 1 an allocator, and bits 2 up are cleanup() in order.
static void cleanup_check(u32 site, u32 result) {
    report.cleanup_failures |= (u32)(result != 0) << site;
}

static void setup(void) {
    for (u32 y = 0; y < 4; ++y) {
        for (u32 x = 0; x < 4; ++x) {
            unsigned char *texel = texels + (y * 4 + x) * 4;
            texel[0] = (unsigned char)(x * 80);
            texel[1] = (unsigned char)(y * 80);
            texel[2] = (unsigned char)(255 - x * 40 - y * 20);
            texel[3] = 255;
        }
    }
    setup_check(XenoraCreateDevice(&device));
    setup_check(XenoraCreateCommandQueue(device, 0, &queue));
    setup_check(XenoraCreateFence(device, 0, &fence));
    setup_check(XenoraCreateRenderTarget(device, WIDTH, HEIGHT, &target));
    setup_check(
        XenoraCreateBuffer(device, flat_vertices, sizeof flat_vertices, &flat_buffer));
    setup_check(XenoraCreateBuffer(device, textured_vertices, sizeof textured_vertices,
                                   &textured_buffer));
    setup_check(XenoraCreateBuffer(device, indices16, sizeof indices16, &index16_buffer));
    setup_check(XenoraCreateBuffer(device, indices32, sizeof indices32, &index32_buffer));
    setup_check(XenoraCreateBuffer(device, first_three, sizeof first_three, &first_buffer));
    setup_check(
        XenoraCreateBuffer(device, out_of_range, sizeof out_of_range, &bad_index_buffer));
    setup_check(XenoraCreateTexture2D(device, 4, 4, 28, texels, &texture));
    setup_check(XenoraCreateDescriptorHeap(device, 0, 1, &srv_heap));
    setup_check(XenoraCreateDescriptorHeap(device, 1, 1, &sampler_heap));
    setup_check(XenoraCreateShaderResourceView(device, srv_heap, 0, texture, 28));
    setup_check(XenoraCreateSampler(device, sampler_heap, 0, 0, 3, 3, 3));
    setup_check(XenoraCreateRootSignature(device, 0, 1, &signature));
}

struct recording {
    u64 allocator;
    u64 list;
};

static struct recording begin(u32 clear) {
    struct recording r = {0, 0};
    setup_check(XenoraCreateCommandAllocator(device, 0, &r.allocator));
    setup_check(XenoraCreateCommandList(device, r.allocator, 0, &r.list));
    setup_check(XenoraSetViewport(r.list, WIDTH, HEIGHT));
    setup_check(XenoraSetRenderTarget(r.list, target, clear));
    return r;
}

static void bind_texture(u64 list) {
    setup_check(XenoraSetDescriptorHeaps(list, srv_heap, sampler_heap));
    setup_check(XenoraSetGraphicsRootSignature(list, signature));
    setup_check(XenoraSetGraphicsRootDescriptorTable(list, 0, srv_heap, 0));
    setup_check(XenoraSetGraphicsRootDescriptorTable(list, 1, sampler_heap, 0));
}

static void end(struct recording r) {
    // A refused execution retains the list's in-flight attribution until
    // reset. Reset also drops recorded resource and descriptor references.
    setup_check(XenoraResetCommandList(r.list, r.allocator));
    setup_check(XenoraCloseCommandList(r.list));
    cleanup_check(0, XenoraDestroyCommandList(r.list));
    cleanup_check(1, XenoraDestroyCommandAllocator(r.allocator));
}

static void submit(struct recording r, u32 n) {
    struct frame_record *frame = &report.frame[n];
    memset(frame->pixels, UNWRITTEN, FRAME_BYTES);
    setup_check(XenoraCloseCommandList(r.list));
    frame->execute = XenoraExecuteCommandLists(queue, r.list);
    // The signal follows the submission; a wait for a reached value passes.
    frame->signal = XenoraQueueSignal(queue, fence, n + 1);
    setup_check(XenoraQueueWait(queue, fence, n + 1));
    setup_check(XenoraQueueSignal(queue, fence, n + 1));
    u64 completed = 0;
    setup_check(XenoraGetFenceCompletedValue(fence, &completed));
    frame->completed = (u32)completed;
    if (frame->execute == 0) {
        u32 info[4] = {0, 0, 0, 0};
        setup_check(XenoraGetLastFrameInfo(info));
        frame->backend = info[0];
        frame->width = info[1];
        frame->height = info[2];
        frame->draws = info[3];
        frame->readback = XenoraReadbackResource(target, frame->pixels, FRAME_BYTES);
    }
    end(r);
}

static void flat_frame(u32 n) {
    struct recording r = begin(CLEAR(10, 20, 30));
    setup_check(XenoraSetVertexBuffer(r.list, 0, flat_buffer, 0, 16));
    setup_check(XenoraDraw(r.list, 3, 1, 0));
    submit(r, n);
}

static void frames(void) {
    flat_frame(0);

    struct recording r = begin(CLEAR(0, 64, 0));
    setup_check(XenoraSetVertexBuffer(r.list, 0, flat_buffer, 0, 16));
    setup_check(XenoraSetIndexBuffer(r.list, index16_buffer, 2, 57));
    setup_check(XenoraDrawIndexed(r.list, 3, 1, 1));
    submit(r, 1);

    r = begin(CLEAR(32, 32, 32));
    bind_texture(r.list);
    setup_check(XenoraSetVertexBuffer(r.list, 0, textured_buffer, 0, 32));
    setup_check(XenoraDraw(r.list, 3, 1, 0));
    submit(r, 2);

    r = begin(CLEAR(64, 0, 64));
    bind_texture(r.list);
    setup_check(XenoraSetVertexBuffer(r.list, 0, textured_buffer, 0, 32));
    setup_check(XenoraSetIndexBuffer(r.list, index32_buffer, 0, 42));
    setup_check(XenoraDrawIndexed(r.list, 3, 1, 0));
    submit(r, 3);

    // Two draws in one list: triangle A then triangle B.
    r = begin(CLEAR(0, 0, 0));
    setup_check(XenoraSetVertexBuffer(r.list, 0, flat_buffer, 0, 16));
    setup_check(XenoraSetIndexBuffer(r.list, first_buffer, 0, 42));
    setup_check(XenoraDrawIndexed(r.list, 3, 1, 0));
    setup_check(XenoraSetIndexBuffer(r.list, index32_buffer, 0, 42));
    setup_check(XenoraDrawIndexed(r.list, 3, 1, 0));
    submit(r, 4);
}

// Each control records the HRESULT of the one call that must be refused.
static void negatives(void) {
    u32 *n = report.negative;
    u64 scratch = 0;
    unsigned char byte[4];

    struct recording r = begin(CLEAR(0, 0, 0));
    n[0] = XenoraSetVertexBuffer(r.list, 0, 0x1234567, 0, 16);
    n[1] = XenoraCreateRenderTarget(device, 65, 64, &scratch);
    n[2] = XenoraCreateTexture2D(device, 4, 4, 87, texels, &scratch);
    n[3] = XenoraCreateSampler(device, sampler_heap, 0, 0x15, 3, 3, 3);
    n[4] = XenoraSetIndexBuffer(r.list, index32_buffer, 0, 10);
    // An index past the vertex buffer is refused when the list executes.
    setup_check(XenoraSetVertexBuffer(r.list, 0, flat_buffer, 0, 16));
    setup_check(XenoraSetIndexBuffer(r.list, bad_index_buffer, 0, 42));
    setup_check(XenoraDrawIndexed(r.list, 3, 1, 0));
    setup_check(XenoraCloseCommandList(r.list));
    n[5] = XenoraExecuteCommandLists(queue, r.list);
    end(r);

    // A textured draw needs a 32-byte vertex stride.
    r = begin(CLEAR(0, 0, 0));
    bind_texture(r.list);
    setup_check(XenoraSetVertexBuffer(r.list, 0, textured_buffer, 0, 16));
    setup_check(XenoraDraw(r.list, 3, 1, 0));
    setup_check(XenoraCloseCommandList(r.list));
    n[6] = XenoraExecuteCommandLists(queue, r.list);
    end(r);

    n[7] = XenoraReadbackResource(target, byte, 0);
    n[8] = XenoraReadbackResource(index32_buffer, report.frame[0].pixels, 13);
    n[9] = XenoraDestroyDevice(device);

    u64 temporary = 0;
    setup_check(XenoraCreateBuffer(device, flat_vertices, 16, &temporary));
    setup_check(XenoraDestroyResource(temporary));
    r = begin(CLEAR(0, 0, 0));
    n[10] = XenoraSetVertexBuffer(r.list, 0, temporary, 0, 16);
    // Neither execution nor destruction is allowed while recording.
    n[11] = XenoraExecuteCommandLists(queue, r.list);
    n[12] = XenoraDestroyCommandList(r.list);
    setup_check(XenoraCloseCommandList(r.list));
    end(r);
    n[13] = XenoraGetFenceCompletedValue(fence, 0);
}

static void cleanup(void) {
    setup_check(XenoraDestroyDescriptorHeap(srv_heap));
    setup_check(XenoraDestroyDescriptorHeap(sampler_heap));
    cleanup_check(2, XenoraDestroyResource(flat_buffer));
    cleanup_check(3, XenoraDestroyResource(textured_buffer));
    cleanup_check(4, XenoraDestroyResource(index16_buffer));
    cleanup_check(5, XenoraDestroyResource(index32_buffer));
    cleanup_check(6, XenoraDestroyResource(first_buffer));
    cleanup_check(7, XenoraDestroyResource(bad_index_buffer));
    cleanup_check(8, XenoraDestroyResource(texture));
    cleanup_check(9, XenoraDestroyResource(target));
    cleanup_check(10, XenoraDestroyFence(fence));
    cleanup_check(11, XenoraDestroyCommandQueue(queue));
    // Succeeds only when no queue, allocator, list or resource is left.
    cleanup_check(12, XenoraDestroyDevice(device));
}

// Control: a device that never created a heap or root signature destroys.
static void plain_device(void) {
    u64 second = 0, resource = 0;
    setup_check(XenoraCreateDevice(&second));
    setup_check(XenoraCreateRenderTarget(second, 4, 4, &resource));
    cleanup_check(13, XenoraDestroyResource(resource));
    cleanup_check(14, XenoraDestroyDevice(second));
}

void entry(void) {
    report.magic = 0x31435358; // "XSC1"
    report.frames = FRAMES;
    report.negatives = NEGATIVES;
    setup();
    frames();
    negatives();
    // A refused call must leave the device usable.
    flat_frame(5);
    cleanup();
    plain_device();

    static const u16 path[] = {'C', ':', '\\', 's', 'c', 'e', 'n', 'e', '.', 'b', 'i', 'n', 0};
    u64 file = CreateFileW(path, 0x40000000u, 0, 0, 2, 0, 0);
    if (file == ~0ull) ExitProcess(2);
    u32 written = 0;
    if (!WriteFile(file, &report, sizeof report, &written, 0) || written != sizeof report) {
        ExitProcess(3);
    }
    if (!CloseHandle(file)) ExitProcess(4);
    ExitProcess(0);
}
