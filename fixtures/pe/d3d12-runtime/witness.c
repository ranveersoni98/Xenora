// SPDX-License-Identifier: GPL-3.0-or-later
// Original freestanding Win64 guest exercising the desktop d3d12.dll
// runtime: device, command objects, barriers, compute dispatch through
// DXBC, fence/event synchronization and negative diagnostics. Output
// expectations derive from the fixture arithmetic in generate.py and the
// compute shader semantics, independently of the runtime.
#include "shaders.h"

int _fltused = 0;
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned char u8;
typedef unsigned long long u64;
typedef u64 (*Method)(u64, ...);
typedef struct { Method *vtable; } Obj;
#define CALL(obj, slot, ...) ((obj)->vtable[slot]((u64)(obj), __VA_ARGS__))
#define CHECK(cond) do { if (!(cond)) ExitProcess(__LINE__); } while (0)
#define HR(call) ((u32)(call))
#define OK(call) CHECK(HR(call) == 0)
#define IMPORT __declspec(dllimport)
#define E_INVALIDARG 0x80070057u
#define E_POINTER 0x80004003u
#define E_FAIL 0x80004005u

IMPORT void ExitProcess(u32);
IMPORT u64 CreateEventW(u64, u32, u32, u64);
IMPORT u32 WaitForSingleObject(u64, u32);
IMPORT void CloseHandle(u64);
IMPORT u32 D3D12CreateDevice(u64, u32, const void *, Obj **);
IMPORT u32 D3D12GetDebugInterface(const void *, Obj **);
IMPORT u16 RegisterClassExW(const void *);
IMPORT u64 CreateWindowExW(u32, const u16 *, const u16 *, u32, int, int, int, int, u64, u64, u64, void *);
IMPORT long long DefWindowProcW(u64, u32, u64, long long);
IMPORT u32 CreateDXGIFactory2(u32, const void *, Obj **);

struct Guid { u32 a; u16 b, c; u8 d[8]; };
static const struct Guid iid_debug = {0x34444535, 0x8297, 0x4f47, {0xba, 0x63, 0xc5, 0x8a, 0xa5, 0xb1, 0x32, 0x3a}};
static const struct Guid iid_device = {0x18989830, 0x1b82, 0x4ae9, {0xb5, 0x6e, 0x0e, 0x43, 0x40, 0x38, 0xe2, 0x0c}};
static const struct Guid iid_queue = {0x0ece3e5c, 0x7a3c, 0x4251, {0x8e, 0x22, 0x72, 0xa5, 0xbe, 0x04, 0xf8, 0x12}};
static const struct Guid iid_allocator = {0x61026402, 0x9062, 0x4038, {0xa5, 0x7b, 0x45, 0xee, 0x1a, 0x57, 0x96, 0xa9}};
static const struct Guid iid_list = {0x5b276e6a, 0xbd86, 0x4d19, {0xbf, 0x52, 0xb5, 0xe5, 0x44, 0x98, 0x7f, 0x29}};
static const struct Guid iid_fence = {0xa4685904, 0xfecd, 0x4094, {0x8e, 0xc5, 0x73, 0xf5, 0x60, 0x37, 0xfb, 0x5e}};
static const struct Guid iid_root = {0xc554917a, 0x539a, 0x4ef0, {0x83, 0x38, 0x84, 0xdb, 0xd7, 0x35, 0x44, 0x22}};
static const struct Guid iid_pso = {0x765ac71f, 0xb0e9, 0x4953, {0xa8, 0x80, 0x4b, 0xb4, 0x24, 0x22, 0x36, 0x99}};
static const struct Guid iid_resource = {0x696423cd, 0x7c4c, 0x4ec1, {0x8c, 0x53, 0xbe, 0xeb, 0x01, 0x48, 0x59, 0x20}};
static const struct Guid iid_sig = {0xc36a797c, 0xec80, 0x4f0a, {0x89, 0x85, 0xa7, 0xb2, 0x47, 0x50, 0x82, 0xd1}};

// Public structure layouts of d3d12.h.
struct HeapProps { u32 type, cpupage, mempools, visible; u64 creation_node, node_mask; };
struct ResourceDesc {
    u32 dimension; u32 alignment_lo; u64 width; u32 height;
    u16 depth, mips; u32 format; u32 sample_count, sample_quality;
    u32 layout; u32 flags; u32 pad;
};
struct QueueDesc { u32 type; int priority; u32 flags, node_mask; };
struct ComputePso {
    Obj *root;
    const void *shader;
    u64 shader_len;
    u64 node_mask, cached_ptr, cached_len, flags;
};
struct Barrier {
    u32 kind, flags;
    Obj *resource;
    u32 subresource, before, after, pad;
};
struct InputElement {
    const char *semantic;
    u32 index, format, slot, offset, slot_class, step;
};
struct RtBlend {
    u32 blend_enable, logic_op_enable, src, dest, op, src_a, dest_a, op_a, logic_op;
    u8 write_mask, pad[3];
};
// D3D12_GRAPHICS_PIPELINE_STATE_DESC at the documented x64 layout; the
// static assertions pin every offset the runtime parses.
struct GraphicsPso {
    Obj *root;
    const void *vs; u64 vs_len;
    const void *ps; u64 ps_len;
    const void *ds; u64 ds_len;
    const void *hs; u64 hs_len;
    const void *gs; u64 gs_len;
    u64 so_decl; u32 so_entries, so_pad; u64 so_strides; u32 so_numstrides, so_rast;
    u32 alpha_to_coverage, independent_blend;
    struct RtBlend rt[8];
    u32 sample_mask;
    u32 fill, cull, front_ccw;
    int depth_bias; float bias_clamp, slope_bias;
    u32 depth_clip, msaa, aa_line, forced_samples, conservative;
    u32 depth_enable, depth_write, depth_func, stencil_enable;
    u8 stencil_read, stencil_write; u16 ds_pad;
    u32 front[4], back[4];
    u32 align_pad;
    const void *input_elements;
    u32 input_count, il_pad;
    u32 strip_cut, topology_type, num_rts;
    u32 rtv_formats[8];
    u32 dsv_format, sample_count, sample_quality, node_mask, nm_pad;
    u64 cached_ptr, cached_len;
    u32 flags, end_pad;
};
#define OFF(t, m) __builtin_offsetof(t, m)
_Static_assert(OFF(struct GraphicsPso, vs) == 8, "vs offset");
_Static_assert(OFF(struct GraphicsPso, ps) == 24, "ps offset");
_Static_assert(OFF(struct GraphicsPso, cull) == 456, "cull offset");
_Static_assert(OFF(struct GraphicsPso, front_ccw) == 460, "front ccw offset");
_Static_assert(OFF(struct GraphicsPso, depth_enable) == 496, "depth enable offset");
_Static_assert(OFF(struct GraphicsPso, rt[0].write_mask) == 164, "write mask offset");
_Static_assert(OFF(struct GraphicsPso, input_elements) == 552, "input layout offset");
_Static_assert(OFF(struct GraphicsPso, input_count) == 560, "input count offset");
_Static_assert(OFF(struct GraphicsPso, topology_type) == 572, "topology offset");
_Static_assert(OFF(struct GraphicsPso, num_rts) == 576, "num rts offset");
_Static_assert(OFF(struct GraphicsPso, rtv_formats) == 580, "rtv formats offset");
_Static_assert(sizeof(struct InputElement) == 32, "input element stride");
struct TexCopyLoc {
    Obj *res; u32 type, pad;
    u64 offset; u32 format, width, height, depth, rowpitch;
};
struct VbView { u64 gpuva; u32 size, stride; };

static void *memset(void *d, int c, u64 n) {
    u8 *p = d;
    while (n--) *p++ = (u8)c;
    return d;
}

void *memcpy(void *d, const void *s, u64 n) {
    u8 *p = d;
    const u8 *q = s;
    while (n--) *p++ = *q++;
    return d;
}

// Win64 user32 layouts for the swapchain frame: WNDCLASSEXW is eighty
// bytes; DXGI_SWAP_CHAIN_DESC1 is twelve consecutive DWORDs.
struct WindowClass {
    u32 size, style;
    u64 proc;
    int class_extra, window_extra;
    u64 instance, icon, cursor, background;
    const u16 *menu_name, *class_name;
    u64 small_icon;
};
struct SwapDesc1 { u32 width, height, format, stereo, samples, quality, usage, count, scaling, effect, alpha, flags; };
_Static_assert(sizeof(struct WindowClass) == 80, "Win64 WNDCLASSEXW layout");
_Static_assert(sizeof(struct SwapDesc1) == 48, "Win64 DXGI_SWAP_CHAIN_DESC1 layout");

static long long present_window_proc(u64 hwnd, u32 id, u64 wp, long long lp) {
    return DefWindowProcW(hwnd, id, wp, lp);
}

int entry(void) {
    // Debug layer first, then the device at feature level 12_0.
    Obj *debug = 0;
    OK(D3D12GetDebugInterface(&iid_debug, &debug));
    CHECK(debug != 0);
    CALL(debug, 3, 0ULL); // EnableDebugLayer
    Obj *dev = 0;
    OK(D3D12CreateDevice(0, 0xc000u, &iid_device, &dev));
    CHECK(dev != 0);

    // Command infrastructure.
    struct QueueDesc qdesc = {0, 0, 0, 0};
    Obj *queue = 0;
    OK(CALL(dev, 8, &qdesc, &iid_queue, &queue)); // CreateCommandQueue
    CHECK(queue != 0);
    Obj *alloc = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc)); // CreateCommandAllocator
    Obj *fence = 0;
    OK(CALL(dev, 36, 0ULL, &iid_fence, &fence)); // CreateFence
    Obj *root = 0;
    OK(CALL(dev, 16, 0ULL, rts0_blob, (u64)sizeof(rts0_blob), &iid_root, &root)); // CreateRootSignature
    CHECK(root != 0);

    // Compute pipeline; a damaged blob must be rejected first.
    static u8 damaged[sizeof(compute_dxbc)];
    for (u32 i = 0; i < sizeof(compute_dxbc); ++i) damaged[i] = compute_dxbc[i];
    damaged[3] ^= 0xff;
    struct ComputePso bad_desc;
    memset(&bad_desc, 0, sizeof(bad_desc));
    bad_desc.root = root;
    bad_desc.shader = damaged;
    bad_desc.shader_len = sizeof(damaged);
    Obj *reject = 0;
    CHECK(HR(CALL(dev, 11, &bad_desc, &iid_pso, &reject)) != 0 && reject == 0);
    struct ComputePso pso_desc;
    memset(&pso_desc, 0, sizeof(pso_desc));
    pso_desc.root = root;
    pso_desc.shader = compute_dxbc;
    pso_desc.shader_len = sizeof(compute_dxbc);
    Obj *pso = 0;
    OK(CALL(dev, 11, &pso_desc, &iid_pso, &pso));
    CHECK(pso != 0);

    // Resources: upload input, DEFAULT unordered-access target, readback.
    struct HeapProps upload_heap = {2, 0, 0, 0, 0, 0};
    struct HeapProps default_heap = {1, 0, 0, 0, 0, 0};
    struct HeapProps readback_heap = {3, 0, 0, 0, 0, 0};
    struct ResourceDesc buf;
    memset(&buf, 0, sizeof(buf));
    buf.dimension = 0; // buffer
    buf.width = 256;
    buf.height = 1;
    buf.depth = 1;
    buf.mips = 1;
    buf.format = 0;
    buf.sample_count = 1;
    buf.layout = 1; // row major
    Obj *upload = 0, *target = 0, *readback = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &buf, 0x40ULL, 0ULL, &iid_resource, &upload));
    OK(CALL(dev, 27, &default_heap, 0ULL, &buf, 0ULL, 0ULL, &iid_resource, &target));
    OK(CALL(dev, 27, &readback_heap, 0ULL, &buf, 0x400ULL, 0ULL, &iid_resource, &readback));
    CHECK(upload && target && readback);

    // Shader-visible CBV_SRV_UAV descriptor heap with one slot, and a UAV
    // view of the target written into it. The GPU handle of slot zero is
    // the heap start itself.
    static const struct Guid iid_heap = {0x8e2f811b, 0x4527, 0x4247, {0x9e, 0x76, 0x3d, 0x4c, 0x8b, 0xbd, 0x1e, 0x8b}};
    struct HeapDesc { u32 type, count, flags, node_mask; } hdesc = {0, 1, 1, 0};
    Obj *heap = 0;
    OK(CALL(dev, 14, &hdesc, &iid_heap, &heap)); // CreateDescriptorHeap
    CHECK(heap != 0);
    u64 gpu_start = CALL(heap, 10, 0ULL); // GetGPUDescriptorHandleForHeapStart
    u64 cpu_start = CALL(heap, 9, 0ULL); // GetCPUDescriptorHandleForHeapStart
    CHECK(gpu_start != 0 && cpu_start == gpu_start);
    CALL(dev, 19, (u64)target, 0ULL, 0ULL, cpu_start); // CreateUnorderedAccessView

    // Negative: mapping a DEFAULT heap resource fails.
    void *badmap = 0;
    CHECK(HR(CALL(target, 8, 0ULL, 0ULL, &badmap)) != 0);

    // Upload input words 10, 20, 30, 40 through the upload heap map.
    u32 *host = 0;
    OK(CALL(upload, 8, 0ULL, 0ULL, &host));
    CHECK(host != 0);
    host[0] = 10; host[1] = 20; host[2] = 30; host[3] = 40;
    CALL(upload, 9, 0ULL, 0ULL); // Unmap

    // Command list: barrier target COMMON->UNORDERED_ACCESS, dispatch,
    // barrier ->COPY_SOURCE, copy into the readback heap.
    Obj *list = 0;
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc, 0ULL, &iid_list, &list));
    CHECK(list != 0);
    // Negative: allocator reset while the list records must fail.
    CHECK(HR(CALL(alloc, 8, 0ULL)) == E_FAIL);
    CALL(list, 25, (u64)pso); // SetPipelineState
    CALL(list, 29, (u64)root); // SetComputeRootSignature
    struct Barrier barrier = {0, 0, target, 0, 0, 8, 0}; // transition to UAV
    CALL(list, 26, 1ULL, &barrier); // ResourceBarrier
    u32 constants[4] = {5, 0, 0, 0};
    CALL(list, 35, 0ULL, 4ULL, constants, 0ULL); // SetComputeRoot32BitConstants
    u64 srv_va = CALL(upload, 11, 0ULL); // GetGPUVirtualAddress
    u64 uav_va = CALL(target, 11, 0ULL);
    CHECK(srv_va != 0 && uav_va != 0 && srv_va != uav_va);
    (void)uav_va;
    CALL(list, 39, 1ULL, srv_va); // SetComputeRootShaderResourceView
    Obj *heaps[1] = {heap};
    CALL(list, 28, 1ULL, heaps); // SetDescriptorHeaps
    CALL(list, 31, 2ULL, gpu_start); // SetComputeRootDescriptorTable
    CALL(list, 14, 1ULL, 1ULL, 1ULL); // Dispatch(1,1,1)
    struct Barrier drain = {0, 0, target, 0, 8, 0x200, 0}; // UAV -> COPY_SOURCE
    CALL(list, 26, 1ULL, &drain);
    CALL(list, 15, (u64)readback, 0ULL, (u64)target, 0ULL, 16ULL); // CopyBufferRegion
    // Negative: executing an open list must fail.
    Obj *lists_open[1] = {list};
    CHECK(HR(CALL(queue, 10, 1ULL, lists_open)) == E_FAIL);
    OK(CALL(list, 9, 0ULL)); // Close

    // Execute, signal the fence, and wait through a real guest event.
    Obj *lists[1] = {list};
    OK(CALL(queue, 10, 1ULL, lists)); // ExecuteCommandLists
    OK(CALL(queue, 14, (u64)fence, 1ULL)); // queue Signal
    u64 event = CreateEventW(0, 0, 0, 0);
    CHECK(event != 0);
    OK(CALL(fence, 9, 1ULL, event)); // SetEventOnCompletion
    CHECK(WaitForSingleObject(event, 5000) == 0);
    CHECK(CALL(fence, 8, 0ULL) >= 1); // GetCompletedValue
    CloseHandle(event);

    // Verify: base_i = in_i + 5 + 2 + (odd?2:0), total = sum(base),
    // out_i = base_i + total. Inputs 10,20,30,40, constant 5.
    // base = {17,29,37,49}, total = 132, out = {149,161,169,181}.
    u32 expect[4] = {149, 161, 169, 181};
    u32 *result = 0;
    OK(CALL(readback, 8, 0ULL, 0ULL, &result));
    CHECK(result != 0);
    for (u32 i = 0; i < 4; ++i) CHECK(result[i] == expect[i]);
    CALL(readback, 9, 0ULL, 0ULL);

    // ---- Graphics pipeline: one triangle through the input assembler,
    // vertex constant transform, rasterization and readback. ----
    Obj *groot = 0;
    OK(CALL(dev, 16, 0ULL, graphics_rts0_blob, (u64)sizeof(graphics_rts0_blob), &iid_root, &groot));
    CHECK(groot != 0);
    static const char sem_pos[] = "POSITION";
    static const char sem_col[] = "COLOR";
    static struct InputElement elements[2] = {
        {sem_pos, 0, 2, 0, 0, 0, 0},
        {sem_col, 0, 2, 0, 16, 0, 0},
    };
    struct GraphicsPso gpso;
    memset(&gpso, 0, sizeof(gpso));
    gpso.root = groot;
    gpso.vs = vertex_dxbc;
    gpso.vs_len = sizeof(vertex_dxbc);
    gpso.ps = pixel_dxbc;
    gpso.ps_len = sizeof(pixel_dxbc);
    gpso.input_elements = elements;
    gpso.input_count = 2;
    gpso.topology_type = 3;
    gpso.num_rts = 1;
    gpso.rtv_formats[0] = 28;
    gpso.cull = 1; // no culling
    gpso.rt[0].write_mask = 15;
    gpso.sample_mask = 0xffffffffu;
    gpso.sample_count = 1;
    Obj *gpso_obj = 0;
    OK(CALL(dev, 10, &gpso, &iid_pso, &gpso_obj)); // CreateGraphicsPipelineState
    CHECK(gpso_obj != 0);
    // Negative: a layout element missing from the shader signature fails.
    static const char sem_bogus[] = "TEXCOORD";
    static struct InputElement bad_elements[1] = {{sem_bogus, 0, 2, 0, 0, 0, 0}};
    struct GraphicsPso bad_gpso = gpso;
    bad_gpso.input_elements = bad_elements;
    bad_gpso.input_count = 1;
    Obj *greject = 0;
    CHECK(HR(CALL(dev, 10, &bad_gpso, &iid_pso, &greject)) != 0 && greject == 0);

    // 64x64 RGBA8 render target on the DEFAULT heap, initially COMMON.
    struct ResourceDesc tex;
    memset(&tex, 0, sizeof(tex));
    tex.dimension = 2;
    tex.width = 64;
    tex.height = 64;
    tex.depth = 1;
    tex.mips = 1;
    tex.format = 28;
    tex.sample_count = 1;
    Obj *rt = 0;
    OK(CALL(dev, 27, &default_heap, 0ULL, &tex, 0ULL, 0ULL, &iid_resource, &rt));
    CHECK(rt != 0);
    struct HeapDesc rtvh = {2, 1, 0, 0};
    Obj *rtv_heap = 0;
    OK(CALL(dev, 14, &rtvh, &iid_heap, &rtv_heap));
    CHECK(rtv_heap != 0);
    u64 rtv_cpu = CALL(rtv_heap, 9, 0ULL);
    CHECK(rtv_cpu != 0);
    CALL(dev, 20, (u64)rt, 0ULL, rtv_cpu); // CreateRenderTargetView

    // Readback buffer for the copied texture rows: pitch 256 times 64 rows.
    struct ResourceDesc bigbuf = buf;
    bigbuf.width = 16384;
    Obj *texreadback = 0;
    OK(CALL(dev, 27, &readback_heap, 0ULL, &bigbuf, 0x400ULL, 0ULL, &iid_resource, &texreadback));
    CHECK(texreadback != 0);
    Obj *depthreadback = 0;
    OK(CALL(dev, 27, &readback_heap, 0ULL, &bigbuf, 0x400ULL, 0ULL, &iid_resource, &depthreadback));
    CHECK(depthreadback != 0);

    // Interleaved vertex buffer on the upload heap: position float4 plus
    // constant magenta color float4 per vertex, stride 32.
    struct ResourceDesc vb_desc = buf;
    vb_desc.width = 96;
    Obj *vb = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &vb_desc, 0x40ULL, 0ULL, &iid_resource, &vb));
    CHECK(vb != 0);
    float *vdata = 0;
    OK(CALL(vb, 8, 0ULL, 0ULL, &vdata));
    CHECK(vdata != 0);
    float positions[3][4] = {
        {-0.5f, -0.5f, 0.5f, 1.0f},
        {0.5f, -0.5f, 0.5f, 1.0f},
        {0.0f, 0.5f, 0.5f, 1.0f},
    };
    for (u32 v = 0; v < 3; ++v) {
        for (u32 c = 0; c < 4; ++c) vdata[v * 8 + c] = positions[v][c];
        vdata[v * 8 + 4] = 1.0f;
        vdata[v * 8 + 5] = 0.0f;
        vdata[v * 8 + 6] = 1.0f;
        vdata[v * 8 + 7] = 1.0f;
    }
    CALL(vb, 9, 0ULL, 0ULL); // Unmap

    // Indirect argument buffer carrying one D3D12_DRAW_ARGUMENTS record
    // {3 vertices, 1 instance, 0, 0} — byte-identical to the direct draw
    // below, so every downstream pixel check proves the indirect replay.
    struct ResourceDesc args_desc = buf;
    args_desc.width = 64;
    Obj *argsbuf = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &args_desc, 0x40ULL, 0ULL, &iid_resource, &argsbuf));
    CHECK(argsbuf != 0);
    u32 *argdata = 0;
    OK(CALL(argsbuf, 8, 0ULL, 0ULL, &argdata));
    CHECK(argdata != 0);
    argdata[0] = 3;
    argdata[1] = 1;
    argdata[2] = 0;
    argdata[3] = 0;
    CALL(argsbuf, 9, 0ULL, 0ULL); // Unmap
    u64 argsva = CALL(argsbuf, 11, 0ULL); // GetGPUVirtualAddress
    CHECK(argsva != 0);
    // Command signature for a bare DRAW: one descriptor, stride 16.
    u32 argdesc[4] = {0, 0, 0, 0};
    u64 csd[3] = {16ULL | (1ULL << 32), (u64)&argdesc[0], 0ULL};
    Obj *sig = 0;
    OK(CALL(dev, 41, &csd, 0ULL, &iid_sig, &sig));
    CHECK(sig != 0);

    // Fresh allocator and list: barrier to RENDER_TARGET, clear, draw.
    Obj *alloc2 = 0, *list2 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc2));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc2, 0ULL, &iid_list, &list2));
    CHECK(alloc2 != 0 && list2 != 0);
    struct Barrier to_rt = {0, 0, rt, 0, 0, 0x4, 0}; // COMMON -> RENDER_TARGET
    CALL(list2, 26, 1ULL, &to_rt);
    u64 rts_arr[1] = {rtv_cpu};
    CALL(list2, 46, 1ULL, rts_arr, 0ULL, 0ULL); // OMSetRenderTargets
    float vp[6] = {0.0f, 0.0f, 64.0f, 64.0f, 0.0f, 1.0f};
    CALL(list2, 21, 1ULL, vp); // RSSetViewports
    float clear[4] = {0.0f, 0.0f, 0.0f, 1.0f};
    CALL(list2, 48, rtv_cpu, clear, 0ULL, 0ULL); // ClearRenderTargetView
    float transform[8] = {0.0f, 0.0f, 0.0f, 0.0f, 0.5f, 0.5f, 1.0f, 1.0f};
    u64 vbva = CALL(vb, 11, 0ULL);
    CHECK(vbva != 0);
    struct VbView vbview = {vbva, 96, 32};
    struct Barrier indirect_bar = {0, 0, argsbuf, 0, 0x2c3, 0x100, 0}; // GENERIC_READ -> INDIRECT_ARGUMENT
    CALL(list2, 26, 1ULL, &indirect_bar);
    // The pipeline binding, input assembly and the indirect draw itself
    // record into a BUNDLE-type list (type 1): legal bundle content per
    // Microsoft Learn, inheriting render targets and viewport from the
    // calling direct list at execution.
    Obj *balloc = 0, *bundle = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &balloc));
    OK(CALL(dev, 12, 0ULL, 1ULL, balloc, 0ULL, &iid_list, &bundle));
    CHECK(balloc != 0 && bundle != 0);
    CALL(bundle, 25, (u64)gpso_obj); // SetPipelineState
    CALL(bundle, 30, (u64)groot); // SetGraphicsRootSignature
    CALL(bundle, 36, 0ULL, 8ULL, transform, 0ULL); // SetGraphicsRoot32BitConstants
    CALL(bundle, 44, 0ULL, 1ULL, &vbview); // IASetVertexBuffers
    CALL(bundle, 20, 4ULL); // IASetPrimitiveTopology triangle list
    CALL(bundle, 59, (u64)sig, 1ULL, argsva, 0ULL, 0ULL, 0ULL); // ExecuteIndirect
    OK(CALL(bundle, 9, 0ULL)); // Close the bundle
    CALL(list2, 27, (u64)bundle); // ExecuteBundle in the direct list
    struct Barrier to_copy = {0, 0, rt, 0, 0x4, 0x200, 0}; // RENDER_TARGET -> COPY_SOURCE
    CALL(list2, 26, 1ULL, &to_copy);
    struct TexCopyLoc dstloc = {texreadback, 2, 0, 0, 28, 64, 64, 1, 256};
    struct TexCopyLoc srcloc;
    memset(&srcloc, 0, sizeof(srcloc));
    srcloc.res = rt;
    srcloc.type = 1;
    CALL(list2, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL); // CopyTextureRegion
    OK(CALL(list2, 9, 0ULL)); // Close

    Obj *lists2[1] = {list2};
    OK(CALL(queue, 10, 1ULL, lists2)); // ExecuteCommandLists
    OK(CALL(queue, 14, (u64)fence, 2ULL));
    u64 event2 = CreateEventW(0, 0, 0, 0);
    CHECK(event2 != 0);
    OK(CALL(fence, 9, 2ULL, event2));
    CHECK(WaitForSingleObject(event2, 5000) == 0);
    CloseHandle(event2);

    // GetDesc roundtrips the texture desc through the hidden-pointer
    // (sret) ABI: the 64-byte struct cannot return in RAX, so clang emits
    // the hidden RDX pointer convention automatically.
    typedef struct ResourceDesc (*GetDescFn)(u64);
    GetDescFn getdesc;
    memcpy(&getdesc, &rt->vtable[10], sizeof(getdesc));
    struct ResourceDesc got = getdesc((u64)rt);
    CHECK(got.dimension == 2 && got.width == 64 && got.height == 64 && got.format == 28);

    // The triangle covers the center; the clear color is black-opaque.
    u8 *pixels = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &pixels));
    CHECK(pixels != 0);
    u8 *center = pixels + 32 * 256 + 32 * 4;
    CHECK(center[0] == 0xff && center[1] == 0x00 && center[2] == 0xff && center[3] == 0xff);
    u8 *corner = pixels + 2 * 256 + 2 * 4;
    CHECK(corner[0] == 0x00 && corner[1] == 0x00 && corner[2] == 0x00 && corner[3] == 0xff);
    // The scale-0.5 vertex transform is load-bearing: pixel (19,46) lies
    // inside the untransformed triangle but outside the shrunk one, so it
    // must keep the clear color — a pass-through vertex shader would cover
    // it with magenta instead.
    u8 *shrunk_out = pixels + 46 * 256 + 19 * 4;
    CHECK(shrunk_out[0] == 0x00 && shrunk_out[1] == 0x00 && shrunk_out[2] == 0x00 && shrunk_out[3] == 0xff);
    CALL(texreadback, 9, 0ULL, 0ULL);

    // ---- Frame two: the same render target with different root constants
    // (scale 1.0), verifying per-frame animation of the vertex transform.
    // The barrier state continues from COPY_SOURCE. ----
    Obj *alloc3 = 0, *list3 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc3));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc3, 0ULL, &iid_list, &list3));
    CHECK(alloc3 != 0 && list3 != 0);
    struct Barrier back_rt = {0, 0, rt, 0, 0x200, 0x4, 0}; // COPY_SOURCE -> RENDER_TARGET
    CALL(list3, 26, 1ULL, &back_rt);
    CALL(list3, 25, (u64)gpso_obj);
    CALL(list3, 30, (u64)groot);
    CALL(list3, 46, 1ULL, rts_arr, 0ULL, 0ULL);
    CALL(list3, 21, 1ULL, vp);
    CALL(list3, 48, rtv_cpu, clear, 0ULL, 0ULL);
    float transform2[8] = {0.0f, 0.0f, 0.0f, 0.0f, 1.0f, 1.0f, 1.0f, 1.0f};
    CALL(list3, 36, 0ULL, 8ULL, transform2, 0ULL);
    CALL(list3, 44, 0ULL, 1ULL, &vbview);
    CALL(list3, 20, 4ULL);
    CALL(list3, 12, 3ULL, 1ULL, 0ULL, 0ULL);
    struct Barrier to_copy2 = {0, 0, rt, 0, 0x4, 0x200, 0};
    CALL(list3, 26, 1ULL, &to_copy2);
    CALL(list3, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL);
    OK(CALL(list3, 9, 0ULL));
    Obj *lists3[1] = {list3};
    OK(CALL(queue, 10, 1ULL, lists3));
    OK(CALL(queue, 14, (u64)fence, 3ULL));
    u64 event3 = CreateEventW(0, 0, 0, 0);
    CHECK(event3 != 0);
    OK(CALL(fence, 9, 3ULL, event3));
    CHECK(WaitForSingleObject(event3, 5000) == 0);
    CloseHandle(event3);
    // At full scale the triangle covers pixel (19,46): the per-frame
    // constant change must flip it from clear black to magenta.
    u8 *pixels2 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &pixels2));
    CHECK(pixels2 != 0);
    u8 *covered2 = pixels2 + 46 * 256 + 19 * 4;
    CHECK(covered2[0] == 0xff && covered2[1] == 0x00 && covered2[2] == 0xff && covered2[3] == 0xff);
    u8 *center2 = pixels2 + 32 * 256 + 32 * 4;
    CHECK(center2[0] == 0xff && center2[1] == 0x00 && center2[2] == 0xff && center2[3] == 0xff);
    CALL(texreadback, 9, 0ULL, 0ULL);

    // ---- Frame three: depth occlusion. A near green triangle at z=0.3 is
    // drawn first, then a far red triangle at z=0.7 covering the same
    // center. Painter order alone would leave red; correct LESS depth
    // testing keeps green. ----
    struct ResourceDesc ddesc;
    memset(&ddesc, 0, sizeof(ddesc));
    ddesc.dimension = 2;
    ddesc.width = 64;
    ddesc.height = 64;
    ddesc.depth = 1;
    ddesc.mips = 1;
    ddesc.format = 40; // D32_FLOAT
    ddesc.sample_count = 1;
    Obj *depthtex = 0;
    OK(CALL(dev, 27, &default_heap, 0ULL, &ddesc, 0ULL, 0ULL, &iid_resource, &depthtex));
    CHECK(depthtex != 0);
    struct HeapDesc dsvh = {3, 1, 0, 0}; // DSV heap
    Obj *dsv_heap = 0;
    OK(CALL(dev, 14, &dsvh, &iid_heap, &dsv_heap));
    CHECK(dsv_heap != 0);
    u64 dsv_cpu = CALL(dsv_heap, 9, 0ULL);
    CHECK(dsv_cpu != 0);
    CALL(dev, 21, (u64)depthtex, 0ULL, dsv_cpu); // CreateDepthStencilView

    // Depth-enabled pipeline state, same shaders.
    struct GraphicsPso gpso_d = gpso;
    gpso_d.depth_enable = 1;
    gpso_d.depth_write = 1;
    gpso_d.depth_func = 2; // LESS
    gpso_d.dsv_format = 40;
    Obj *gpso_depth = 0;
    OK(CALL(dev, 10, &gpso_d, &iid_pso, &gpso_depth));
    CHECK(gpso_depth != 0);

    // Six vertices: near green z=0.3 then far red z=0.7, same coverage.
    struct ResourceDesc vb2_desc = buf;
    vb2_desc.width = 192;
    Obj *vb2 = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &vb2_desc, 0x40ULL, 0ULL, &iid_resource, &vb2));
    CHECK(vb2 != 0);
    float *vd2 = 0;
    OK(CALL(vb2, 8, 0ULL, 0ULL, &vd2));
    CHECK(vd2 != 0);
    float xy[3][2] = {{-0.5f, -0.5f}, {0.5f, -0.5f}, {0.0f, 0.5f}};
    for (u32 v = 0; v < 3; ++v) {
        // near triangle: z=0.3, color green
        vd2[v * 8 + 0] = xy[v][0];
        vd2[v * 8 + 1] = xy[v][1];
        vd2[v * 8 + 2] = 0.3f;
        vd2[v * 8 + 3] = 1.0f;
        vd2[v * 8 + 4] = 0.0f;
        vd2[v * 8 + 5] = 1.0f;
        vd2[v * 8 + 6] = 0.0f;
        vd2[v * 8 + 7] = 1.0f;
        // far triangle: z=0.7, color red
        vd2[24 + v * 8 + 0] = xy[v][0];
        vd2[24 + v * 8 + 1] = xy[v][1];
        vd2[24 + v * 8 + 2] = 0.7f;
        vd2[24 + v * 8 + 3] = 1.0f;
        vd2[24 + v * 8 + 4] = 1.0f;
        vd2[24 + v * 8 + 5] = 0.0f;
        vd2[24 + v * 8 + 6] = 0.0f;
        vd2[24 + v * 8 + 7] = 1.0f;
    }
    CALL(vb2, 9, 0ULL, 0ULL); // Unmap

    Obj *alloc4 = 0, *list4 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc4));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc4, 0ULL, &iid_list, &list4));
    CHECK(alloc4 != 0 && list4 != 0);
    struct Barrier rt3 = {0, 0, rt, 0, 0x200, 0x4, 0}; // COPY_SOURCE -> RENDER_TARGET
    struct Barrier db = {0, 0, depthtex, 0, 0, 0x10, 0}; // COMMON -> DEPTH_WRITE
    CALL(list4, 26, 1ULL, &rt3);
    CALL(list4, 26, 1ULL, &db);
    CALL(list4, 25, (u64)gpso_depth);
    CALL(list4, 30, (u64)groot);
    CALL(list4, 46, 1ULL, rts_arr, 0ULL, &dsv_cpu); // OMSetRenderTargets with DSV
    CALL(list4, 21, 1ULL, vp);
    CALL(list4, 48, rtv_cpu, clear, 0ULL, 0ULL);
    // ClearDepthStencilView passes depth by value in XMM3 — the call needs
    // the real prototype, not the variadic u64 shim.
    typedef void (*ClearDsvFn)(u64, u64, u32, float, u32, u32, u64);
    ClearDsvFn cleardsv;
    memcpy(&cleardsv, &list4->vtable[47], sizeof(cleardsv));
    cleardsv((u64)list4, dsv_cpu, 1, 1.0f, 0, 0, 0);
    float transform3[8] = {0.0f, 0.0f, 0.0f, 0.0f, 1.0f, 1.0f, 1.0f, 1.0f};
    CALL(list4, 36, 0ULL, 8ULL, transform3, 0ULL);
    struct VbView vbview2 = {CALL(vb2, 11, 0ULL), 192, 32};
    CALL(list4, 44, 0ULL, 1ULL, &vbview2);
    CALL(list4, 20, 4ULL);
    CALL(list4, 12, 3ULL, 1ULL, 0ULL, 0ULL); // near green first
    CALL(list4, 12, 3ULL, 1ULL, 3ULL, 0ULL); // far red second
    struct Barrier rtcopy3 = {0, 0, rt, 0, 0x4, 0x200, 0};
    struct Barrier depthcopy = rtcopy3;
    depthcopy.resource = depthtex;
    depthcopy.before = 0x10;
    CALL(list4, 26, 1ULL, &rtcopy3);
    CALL(list4, 26, 1ULL, &depthcopy);
    CALL(list4, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL); // color copy
    // depth copy into a second readback buffer through a matching footprint
    struct TexCopyLoc ddst = {depthreadback, 2, 0, 0, 40, 64, 64, 1, 256};
    struct TexCopyLoc dsrc;
    memset(&dsrc, 0, sizeof(dsrc));
    dsrc.res = depthtex;
    dsrc.type = 1;
    CALL(list4, 16, &ddst, 0ULL, 0ULL, 0ULL, &dsrc, 0ULL);
    OK(CALL(list4, 9, 0ULL));
    Obj *lists4[1] = {list4};
    OK(CALL(queue, 10, 1ULL, lists4));
    OK(CALL(queue, 14, (u64)fence, 4ULL));
    u64 event4 = CreateEventW(0, 0, 0, 0);
    CHECK(event4 != 0);
    OK(CALL(fence, 9, 4ULL, event4));
    CHECK(WaitForSingleObject(event4, 5000) == 0);
    CloseHandle(event4);

    u8 *pixels3 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &pixels3));
    CHECK(pixels3 != 0);
    // Depth-correct result: the center is GREEN even though red drew later.
    u8 *center3 = pixels3 + 32 * 256 + 32 * 4;
    CHECK(center3[0] == 0x00 && center3[1] == 0xff && center3[2] == 0x00 && center3[3] == 0xff);
    CALL(texreadback, 9, 0ULL, 0ULL);

    // The depth readback proves the write path: the center holds the near
    // triangle's 0.3f and the uncovered corner keeps the 1.0f clear.
    u8 *depths = 0;
    OK(CALL(depthreadback, 8, 0ULL, 0ULL, &depths));
    CHECK(depths != 0);
    u32 dc = *(u32 *)(depths + 32 * 256 + 32 * 4);
    u32 dk = *(u32 *)(depths + 4 * 256 + 4 * 4);
    CHECK(dc == 0x3e99999aU); // 0.3f
    CHECK(dk == 0x3f800000U); // 1.0f
    CALL(depthreadback, 9, 0ULL, 0ULL);

    // ---- Frame four: indexed draw. Four corner vertices cover the full
    // quad through six indices; a linear readout of the same vertex buffer
    // could not even form one triangle, so coverage itself proves the
    // index path. ----
    struct ResourceDesc vb3_desc = buf;
    vb3_desc.width = 128;
    Obj *vb3 = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &vb3_desc, 0x40ULL, 0ULL, &iid_resource, &vb3));
    CHECK(vb3 != 0);
    struct ResourceDesc ib_desc = buf;
    ib_desc.width = 24;
    Obj *ib = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &ib_desc, 0x40ULL, 0ULL, &iid_resource, &ib));
    CHECK(ib != 0);
    float *vd3 = 0;
    OK(CALL(vb3, 8, 0ULL, 0ULL, &vd3));
    CHECK(vd3 != 0);
    float quad[4][2] = {{-0.6f, -0.6f}, {0.6f, -0.6f}, {-0.6f, 0.6f}, {0.6f, 0.6f}};
    for (u32 v = 0; v < 4; ++v) {
        vd3[v * 8 + 0] = quad[v][0];
        vd3[v * 8 + 1] = quad[v][1];
        vd3[v * 8 + 2] = 0.5f;
        vd3[v * 8 + 3] = 1.0f;
        vd3[v * 8 + 4] = 0.0f; // solid cyan-ish blue: b=1
        vd3[v * 8 + 5] = 0.0f;
        vd3[v * 8 + 6] = 1.0f;
        vd3[v * 8 + 7] = 1.0f;
    }
    CALL(vb3, 9, 0ULL, 0ULL);
    u32 *id = 0;
    OK(CALL(ib, 8, 0ULL, 0ULL, &id));
    CHECK(id != 0);
    id[0] = 0; id[1] = 1; id[2] = 2; id[3] = 2; id[4] = 1; id[5] = 3;
    CALL(ib, 9, 0ULL, 0ULL);

    Obj *alloc5 = 0, *list5 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc5));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc5, 0ULL, &iid_list, &list5));
    CHECK(alloc5 != 0 && list5 != 0);
    struct Barrier rt4 = {0, 0, rt, 0, 0x200, 0x4, 0};
    CALL(list5, 26, 1ULL, &rt4);
    CALL(list5, 25, (u64)gpso_obj);
    CALL(list5, 30, (u64)groot);
    CALL(list5, 46, 1ULL, rts_arr, 0ULL, 0ULL);
    CALL(list5, 21, 1ULL, vp);
    CALL(list5, 48, rtv_cpu, clear, 0ULL, 0ULL);
    float transform4[8] = {0.0f, 0.0f, 0.0f, 0.0f, 1.0f, 1.0f, 1.0f, 1.0f};
    CALL(list5, 36, 0ULL, 8ULL, transform4, 0ULL);
    struct VbView vbview3 = {CALL(vb3, 11, 0ULL), 128, 32};
    CALL(list5, 44, 0ULL, 1ULL, &vbview3);
    struct IbView { u64 gpuva; u32 size; u32 format; } ibview = {CALL(ib, 11, 0ULL), 24, 42};
    CALL(list5, 43, &ibview); // IASetIndexBuffer
    CALL(list5, 20, 4ULL);
    CALL(list5, 13, 6ULL, 1ULL, 0ULL, 0ULL, 0ULL); // DrawIndexedInstanced
    struct Barrier rtcopy4 = {0, 0, rt, 0, 0x4, 0x200, 0};
    CALL(list5, 26, 1ULL, &rtcopy4);
    CALL(list5, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL);
    OK(CALL(list5, 9, 0ULL));
    Obj *lists5[1] = {list5};
    OK(CALL(queue, 10, 1ULL, lists5));
    OK(CALL(queue, 14, (u64)fence, 5ULL));
    u64 event5 = CreateEventW(0, 0, 0, 0);
    CHECK(event5 != 0);
    OK(CALL(fence, 9, 5ULL, event5));
    CHECK(WaitForSingleObject(event5, 5000) == 0);
    CloseHandle(event5);

    u8 *pixels4 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &pixels4));
    CHECK(pixels4 != 0);
    u8 *center4 = pixels4 + 32 * 256 + 32 * 4;
    CHECK(center4[0] == 0x00 && center4[1] == 0x00 && center4[2] == 0xff && center4[3] == 0xff);
    u8 *edge4 = pixels4 + 32 * 256 + 48 * 4; // inside the quad at ndc x=0.5
    CHECK(edge4[2] == 0xff);
    u8 *outer4 = pixels4 + 2 * 256 + 2 * 4; // outside the quad
    CHECK(outer4[0] == 0x00 && outer4[1] == 0x00 && outer4[2] == 0x00);
    CALL(texreadback, 9, 0ULL, 0ULL);

    // ---- Frame five: classic alpha blending. A half-alpha white
    // triangle over the black clear blends to exact 128 grey, which only
    // the SRC_ALPHA/INV_SRC_ALPHA mix produces. ----
    struct GraphicsPso gpso_b = gpso;
    gpso_b.rt[0].blend_enable = 1;
    gpso_b.rt[0].src = 5;  // SRC_ALPHA
    gpso_b.rt[0].dest = 6;  // INV_SRC_ALPHA
    gpso_b.rt[0].op = 1;   // ADD
    gpso_b.rt[0].src_a = 5;
    gpso_b.rt[0].dest_a = 6;
    gpso_b.rt[0].op_a = 1;
    Obj *gpso_blend = 0;
    OK(CALL(dev, 10, &gpso_b, &iid_pso, &gpso_blend));
    CHECK(gpso_blend != 0);
    // A non-classic combination must be rejected at creation time.
    struct GraphicsPso gpso_bad = gpso_b;
    gpso_bad.rt[0].src = 3; // SRC_COLOR is outside this slice
    Obj *gpso_rej = (Obj *)1;
    CHECK(CALL(dev, 10, &gpso_bad, &iid_pso, &gpso_rej) != 0);

    float *vd4 = 0;
    OK(CALL(vb2, 8, 0ULL, 0ULL, &vd4));
    CHECK(vd4 != 0);
    for (u32 v = 0; v < 3; ++v) {
        vd4[v * 8 + 0] = xy[v][0];
        vd4[v * 8 + 1] = xy[v][1];
        vd4[v * 8 + 2] = 0.5f;
        vd4[v * 8 + 3] = 1.0f;
        vd4[v * 8 + 4] = 1.0f; // white at half alpha
        vd4[v * 8 + 5] = 1.0f;
        vd4[v * 8 + 6] = 1.0f;
        vd4[v * 8 + 7] = 0.5f;
    }
    CALL(vb2, 9, 0ULL, 0ULL);

    Obj *alloc6 = 0, *list6 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc6));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc6, 0ULL, &iid_list, &list6));
    CHECK(alloc6 != 0 && list6 != 0);
    struct Barrier rt5 = {0, 0, rt, 0, 0x200, 0x4, 0};
    CALL(list6, 26, 1ULL, &rt5);
    CALL(list6, 25, (u64)gpso_blend);
    CALL(list6, 30, (u64)groot);
    CALL(list6, 46, 1ULL, rts_arr, 0ULL, 0ULL);
    CALL(list6, 21, 1ULL, vp);
    CALL(list6, 48, rtv_cpu, clear, 0ULL, 0ULL);
    CALL(list6, 36, 0ULL, 8ULL, transform4, 0ULL);
    struct VbView vbview4 = {CALL(vb2, 11, 0ULL), 192, 32};
    CALL(list6, 44, 0ULL, 1ULL, &vbview4);
    CALL(list6, 20, 4ULL);
    CALL(list6, 12, 3ULL, 1ULL, 0ULL, 0ULL);
    struct Barrier rtcopy5 = {0, 0, rt, 0, 0x4, 0x200, 0};
    CALL(list6, 26, 1ULL, &rtcopy5);
    CALL(list6, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL);
    OK(CALL(list6, 9, 0ULL));
    Obj *lists6[1] = {list6};
    OK(CALL(queue, 10, 1ULL, lists6));
    OK(CALL(queue, 14, (u64)fence, 6ULL));
    u64 event6 = CreateEventW(0, 0, 0, 0);
    CHECK(event6 != 0);
    OK(CALL(fence, 9, 6ULL, event6));
    CHECK(WaitForSingleObject(event6, 5000) == 0);
    CloseHandle(event6);

    u8 *pixels5 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &pixels5));
    CHECK(pixels5 != 0);
    u8 *center5 = pixels5 + 32 * 256 + 32 * 4;
    CHECK(center5[0] == 128 && center5[1] == 128 && center5[2] == 128);
    CALL(texreadback, 9, 0ULL, 0ULL);

    // ---- Frame six: scissor clipping. The scale-1.0 magenta triangle is
    // drawn with the scissor limited to columns below 33: the center pixel
    // (32.5 inside) is drawn while pixel column 40, inside the triangle
    // but outside the scissor, stays clear. ----
    Obj *alloc7 = 0, *list7 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc7));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc7, 0ULL, &iid_list, &list7));
    CHECK(alloc7 != 0 && list7 != 0);
    struct Barrier rt6 = {0, 0, rt, 0, 0x200, 0x4, 0};
    CALL(list7, 26, 1ULL, &rt6);
    CALL(list7, 25, (u64)gpso_obj);
    CALL(list7, 30, (u64)groot);
    CALL(list7, 46, 1ULL, rts_arr, 0ULL, 0ULL);
    CALL(list7, 21, 1ULL, vp);
    int scis[4] = {0, 0, 33, 64};
    CALL(list7, 22, 1ULL, scis); // RSSetScissorRects
    CALL(list7, 48, rtv_cpu, clear, 0ULL, 0ULL);
    CALL(list7, 36, 0ULL, 8ULL, transform4, 0ULL);
    CALL(list7, 44, 0ULL, 1ULL, &vbview);
    CALL(list7, 20, 4ULL);
    CALL(list7, 12, 3ULL, 1ULL, 0ULL, 0ULL);
    struct Barrier rtcopy6 = {0, 0, rt, 0, 0x4, 0x200, 0};
    CALL(list7, 26, 1ULL, &rtcopy6);
    CALL(list7, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL);
    OK(CALL(list7, 9, 0ULL));
    Obj *lists7[1] = {list7};
    OK(CALL(queue, 10, 1ULL, lists7));
    OK(CALL(queue, 14, (u64)fence, 7ULL));
    u64 event7 = CreateEventW(0, 0, 0, 0);
    CHECK(event7 != 0);
    OK(CALL(fence, 9, 7ULL, event7));
    CHECK(WaitForSingleObject(event7, 5000) == 0);
    CloseHandle(event7);

    u8 *pixels6 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &pixels6));
    CHECK(pixels6 != 0);
    u8 *center6 = pixels6 + 32 * 256 + 32 * 4;
    CHECK(center6[0] == 0xff && center6[2] == 0xff); // inside scissor: magenta
    u8 *clip6 = pixels6 + 32 * 256 + 40 * 4;
    CHECK(clip6[0] == 0x00 && clip6[1] == 0x00 && clip6[2] == 0x00); // clipped
    CALL(texreadback, 9, 0ULL, 0ULL);


    // ---- Frame seven: pixel-shader texture sampling. A 2x2 RGBA8 texture
    // (red/green top row, blue/white bottom) uploads through a buffer copy,
    // binds through SRV and sampler descriptor tables, and a full-screen
    // triangle carrying uv in the COLOR varying samples it point-filtered.
    // Quadrant pixels must match the exact texels. ----
    struct ResourceDesc tin;
    memset(&tin, 0, sizeof(tin));
    tin.dimension = 2;
    tin.width = 2;
    tin.height = 2;
    tin.depth = 1;
    tin.mips = 1;
    tin.format = 28;
    tin.sample_count = 1;
    Obj *tex2x2 = 0;
    OK(CALL(dev, 27, &default_heap, 0ULL, &tin, 0ULL, 0ULL, &iid_resource, &tex2x2));
    CHECK(tex2x2 != 0);
    struct ResourceDesc texup_desc = buf;
    texup_desc.width = 512;
    Obj *texup = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &texup_desc, 0x40ULL, 0ULL, &iid_resource, &texup));
    CHECK(texup != 0);
    u8 *texels = 0;
    OK(CALL(texup, 8, 0ULL, 0ULL, &texels));
    CHECK(texels != 0);
    u8 texquad[4][4] = {{255, 0, 0, 255}, {0, 255, 0, 255}, {0, 0, 255, 255}, {255, 255, 255, 255}};
    for (u32 i = 0; i < 4; ++i) texels[i] = texquad[0][i];       // row 0 left: red
    for (u32 i = 0; i < 4; ++i) texels[4 + i] = texquad[1][i];   // row 0 right: green
    for (u32 i = 0; i < 4; ++i) texels[256 + i] = texquad[2][i]; // row 1 left: blue
    for (u32 i = 0; i < 4; ++i) texels[260 + i] = texquad[3][i]; // row 1 right: white
    CALL(texup, 9, 0ULL, 0ULL);

    // SRV and sampler heaps, one descriptor each.
    struct HeapDesc srvh = {0, 1, 0, 0};
    Obj *srv_heap = 0;
    OK(CALL(dev, 14, &srvh, &iid_heap, &srv_heap));
    CHECK(srv_heap != 0);
    u64 srv_cpu = CALL(srv_heap, 9, 0ULL);
    CHECK(srv_cpu != 0);
    struct HeapDesc smph = {1, 1, 0, 0};
    Obj *smp_heap = 0;
    OK(CALL(dev, 14, &smph, &iid_heap, &smp_heap));
    CHECK(smp_heap != 0);
    u64 smp_cpu = CALL(smp_heap, 9, 0ULL);
    CHECK(smp_cpu != 0);
    CALL(dev, 18, (u64)tex2x2, 0ULL, srv_cpu); // CreateShaderResourceView
    u32 sampler_desc[13];
    memset(sampler_desc, 0, sizeof(sampler_desc));
    sampler_desc[0] = 0; // filter: point
    sampler_desc[1] = 1; // addressU: wrap
    sampler_desc[2] = 1; // addressV: wrap
    CALL(dev, 22, sampler_desc, smp_cpu); // CreateSampler

    // Textured root signature and pipeline state.
    Obj *troot = 0;
    OK(CALL(dev, 16, 0ULL, textured_rts0_blob, (u64)sizeof(textured_rts0_blob), &iid_root, &troot));
    CHECK(troot != 0);
    struct GraphicsPso tpso;
    memset(&tpso, 0, sizeof(tpso));
    tpso.root = troot;
    tpso.vs = vertex_dxbc;
    tpso.vs_len = sizeof(vertex_dxbc);
    tpso.ps = pixel_textured_dxbc;
    tpso.ps_len = sizeof(pixel_textured_dxbc);
    tpso.input_elements = elements;
    tpso.input_count = 2;
    tpso.topology_type = 3;
    tpso.num_rts = 1;
    tpso.rtv_formats[0] = 28;
    tpso.cull = 1;
    tpso.rt[0].write_mask = 15;
    tpso.sample_mask = 0xffffffffu;
    tpso.sample_count = 1;
    Obj *tpso_obj = 0;
    OK(CALL(dev, 10, &tpso, &iid_pso, &tpso_obj));
    CHECK(tpso_obj != 0);

    // Full-screen triangle: NDC positions carry uv in the color xy such that
    // u=(ndc_x+1)/2 and v=(ndc_y+1)/2 across the viewport.
    struct ResourceDesc fsvb_desc = buf;
    fsvb_desc.width = 96;
    Obj *fsvb = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &fsvb_desc, 0x40ULL, 0ULL, &iid_resource, &fsvb));
    CHECK(fsvb != 0);
    float *vdata2 = 0;
    OK(CALL(fsvb, 8, 0ULL, 0ULL, &vdata2));
    CHECK(vdata2 != 0);
    float fs_pos[3][4] = {
        {-1.0f, -1.0f, 0.5f, 1.0f},
        {3.0f, -1.0f, 0.5f, 1.0f},
        {-1.0f, 3.0f, 0.5f, 1.0f},
    };
    float fs_uv[3][2] = {{0.0f, 0.0f}, {2.0f, 0.0f}, {0.0f, 2.0f}};
    for (u32 v = 0; v < 3; ++v) {
        for (u32 c = 0; c < 4; ++c) vdata2[v * 8 + c] = fs_pos[v][c];
        vdata2[v * 8 + 4] = fs_uv[v][0];
        vdata2[v * 8 + 5] = fs_uv[v][1];
        vdata2[v * 8 + 6] = 0.0f;
        vdata2[v * 8 + 7] = 0.0f;
    }
    CALL(fsvb, 9, 0ULL, 0ULL);

    Obj *alloc8 = 0, *list8 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc8));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc8, 0ULL, &iid_list, &list8));
    CHECK(alloc8 != 0 && list8 != 0);
    struct Barrier rt7 = {0, 0, rt, 0, 0x200, 0x4, 0};
    struct Barrier tex_dest = {0, 0, tex2x2, 0, 0, 0x400, 0}; // COMMON -> COPY_DEST
    struct Barrier tex_srv = {0, 0, tex2x2, 0, 0x400, 0x80, 0}; // COPY_DEST -> PIXEL_SRV
    struct Barrier both[2] = {rt7, tex_dest};
    CALL(list8, 26, 2ULL, both);
    CALL(list8, 25, (u64)tpso_obj);
    CALL(list8, 30, (u64)troot);
    CALL(list8, 46, 1ULL, rts_arr, 0ULL, 0ULL);
    CALL(list8, 21, 1ULL, vp);
    CALL(list8, 48, rtv_cpu, clear, 0ULL, 0ULL);
    // Upload copy: buffer footprint -> texture subresource.
    struct TexCopyLoc updst;
    memset(&updst, 0, sizeof(updst));
    updst.res = tex2x2;
    updst.type = 1;
    struct TexCopyLoc upsrc = {texup, 2, 0, 0, 28, 2, 2, 1, 256};
    CALL(list8, 16, &updst, 0ULL, 0ULL, 0ULL, &upsrc, 0ULL);
    CALL(list8, 26, 1ULL, &tex_srv);
    float identity[8] = {0.0f, 0.0f, 0.0f, 0.0f, 1.0f, 1.0f, 1.0f, 1.0f};
    CALL(list8, 36, 0ULL, 8ULL, identity, 0ULL);
    CALL(list8, 32, 1ULL, srv_cpu); // SetGraphicsRootDescriptorTable: SRV
    CALL(list8, 32, 2ULL, smp_cpu); // SetGraphicsRootDescriptorTable: sampler
    u64 fsvbva = CALL(fsvb, 11, 0ULL);
    CHECK(fsvbva != 0);
    struct VbView fsvbview = {fsvbva, 96, 32};
    CALL(list8, 44, 0ULL, 1ULL, &fsvbview);
    CALL(list8, 20, 4ULL);
    CALL(list8, 12, 3ULL, 1ULL, 0ULL, 0ULL);
    struct Barrier rtcopy7 = {0, 0, rt, 0, 0x4, 0x200, 0};
    CALL(list8, 26, 1ULL, &rtcopy7);
    CALL(list8, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL);
    OK(CALL(list8, 9, 0ULL));
    Obj *lists8[1] = {list8};
    OK(CALL(queue, 10, 1ULL, lists8));
    OK(CALL(queue, 14, (u64)fence, 8ULL));
    u64 event8 = CreateEventW(0, 0, 0, 0);
    CHECK(event8 != 0);
    OK(CALL(fence, 9, 8ULL, event8));
    CHECK(WaitForSingleObject(event8, 5000) == 0);
    CloseHandle(event8);

    u8 *pixels7 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &pixels7));
    CHECK(pixels7 != 0);
    // v=0 sits at the bottom (ndc y=-1): screen-top rows sample high v.
    // (16,16): u<0.5, v high -> texel (0,1) blue. (48,16): white.
    // (16,48): u<0.5, v low -> texel (0,0) red.  (48,48): green.
    u8 *q00 = pixels7 + 16 * 256 + 16 * 4;
    CHECK(q00[0] == 0 && q00[1] == 0 && q00[2] == 255); // blue
    u8 *q10 = pixels7 + 16 * 256 + 48 * 4;
    CHECK(q10[0] == 255 && q10[1] == 255 && q10[2] == 255); // white
    u8 *q01 = pixels7 + 48 * 256 + 16 * 4;
    CHECK(q01[0] == 255 && q01[1] == 0 && q01[2] == 0); // red
    u8 *q11 = pixels7 + 48 * 256 + 48 * 4;
    CHECK(q11[0] == 0 && q11[1] == 255 && q11[2] == 0); // green
    CALL(texreadback, 9, 0ULL, 0ULL);


    // ---- Frame eight: linear filtering. A second 2x2 texture carries
    // (254,0,0) and (0,254,0) in row zero; the uv is the constant (0.5,
    // 0.25) at every vertex, so the sample sits exactly halfway between
    // the two row-zero texel centers horizontally and exactly on the row
    // center vertically. Linear filtering must yield exactly (127,127,0)
    // — point filtering would yield one pure texel instead. ----
    Obj *texlin = 0;
    OK(CALL(dev, 27, &default_heap, 0ULL, &tin, 0ULL, 0ULL, &iid_resource, &texlin));
    CHECK(texlin != 0);
    Obj *texup2 = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &texup_desc, 0x40ULL, 0ULL, &iid_resource, &texup2));
    CHECK(texup2 != 0);
    u8 *texels2 = 0;
    OK(CALL(texup2, 8, 0ULL, 0ULL, &texels2));
    CHECK(texels2 != 0);
    u8 rowlin[8] = {254, 0, 0, 255, 0, 254, 0, 255};
    for (u32 i = 0; i < 8; ++i) texels2[i] = rowlin[i];
    CALL(texup2, 9, 0ULL, 0ULL);
    Obj *srv_heap3 = 0;
    OK(CALL(dev, 14, &srvh, &iid_heap, &srv_heap3));
    CHECK(srv_heap3 != 0);
    u64 srv_cpu3 = CALL(srv_heap3, 9, 0ULL);
    CALL(dev, 18, (u64)texlin, 0ULL, srv_cpu3);
    Obj *smp_heap2 = 0;
    OK(CALL(dev, 14, &smph, &iid_heap, &smp_heap2));
    CHECK(smp_heap2 != 0);
    u64 smp_cpu2 = CALL(smp_heap2, 9, 0ULL);
    u32 sampler_lin[13];
    memset(sampler_lin, 0, sizeof(sampler_lin));
    sampler_lin[0] = 0x15; // filter: min/mag/mip linear
    sampler_lin[1] = 1;
    sampler_lin[2] = 1;
    CALL(dev, 22, sampler_lin, smp_cpu2);
    // Constant-uv vertex buffer: every corner carries uv (0.5, 0.25).
    Obj *lvb = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &fsvb_desc, 0x40ULL, 0ULL, &iid_resource, &lvb));
    CHECK(lvb != 0);
    float *lvdata = 0;
    OK(CALL(lvb, 8, 0ULL, 0ULL, &lvdata));
    CHECK(lvdata != 0);
    for (u32 v = 0; v < 3; ++v) {
        for (u32 c = 0; c < 4; ++c) lvdata[v * 8 + c] = fs_pos[v][c];
        lvdata[v * 8 + 4] = 0.5f;
        lvdata[v * 8 + 5] = 0.25f;
        lvdata[v * 8 + 6] = 0.0f;
        lvdata[v * 8 + 7] = 0.0f;
    }
    CALL(lvb, 9, 0ULL, 0ULL);
    u64 lvbva = CALL(lvb, 11, 0ULL);
    struct VbView lvbview = {lvbva, 96, 32};
    Obj *alloc10 = 0, *list10 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc10));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc10, 0ULL, &iid_list, &list10));
    struct Barrier rt9 = {0, 0, rt, 0, 0x200, 0x4, 0};
    struct Barrier texl_dest = {0, 0, texlin, 0, 0, 0x400, 0};
    struct Barrier pair10[2] = {rt9, texl_dest};
    CALL(list10, 26, 2ULL, pair10);
    CALL(list10, 25, (u64)tpso_obj);
    CALL(list10, 30, (u64)troot);
    CALL(list10, 46, 1ULL, rts_arr, 0ULL, 0ULL);
    CALL(list10, 21, 1ULL, vp);
    CALL(list10, 48, rtv_cpu, clear, 0ULL, 0ULL);
    struct TexCopyLoc updst2;
    memset(&updst2, 0, sizeof(updst2));
    updst2.res = texlin;
    updst2.type = 1;
    struct TexCopyLoc upsrc2 = {texup2, 2, 0, 0, 28, 2, 2, 1, 256};
    CALL(list10, 16, &updst2, 0ULL, 0ULL, 0ULL, &upsrc2, 0ULL);
    struct Barrier texl_srv = {0, 0, texlin, 0, 0x400, 0x80, 0};
    CALL(list10, 26, 1ULL, &texl_srv);
    CALL(list10, 36, 0ULL, 8ULL, identity, 0ULL);
    CALL(list10, 32, 1ULL, srv_cpu3);
    CALL(list10, 32, 2ULL, smp_cpu2);
    CALL(list10, 44, 0ULL, 1ULL, &lvbview);
    CALL(list10, 20, 4ULL);
    CALL(list10, 12, 3ULL, 1ULL, 0ULL, 0ULL);
    struct Barrier rtcopy8 = {0, 0, rt, 0, 0x4, 0x200, 0};
    CALL(list10, 26, 1ULL, &rtcopy8);
    CALL(list10, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL);
    OK(CALL(list10, 9, 0ULL));
    Obj *lists10[1] = {list10};
    OK(CALL(queue, 10, 1ULL, lists10));
    OK(CALL(queue, 14, (u64)fence, 9ULL));
    u64 event9 = CreateEventW(0, 0, 0, 0);
    CHECK(event9 != 0);
    OK(CALL(fence, 9, 9ULL, event9));
    CHECK(WaitForSingleObject(event9, 5000) == 0);
    CloseHandle(event9);
    u8 *pixels8 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &pixels8));
    CHECK(pixels8 != 0);
    u8 *lin0 = pixels8 + 32 * 256 + 32 * 4;
    CHECK(lin0[0] == 127 && lin0[1] == 127 && lin0[2] == 0 && lin0[3] == 255);
    u8 *lin1 = pixels8 + 20 * 256 + 40 * 4;
    CHECK(lin1[0] == 127 && lin1[1] == 127 && lin1[2] == 0 && lin1[3] == 255);
    CALL(texreadback, 9, 0ULL, 0ULL);

    // ---- Frame nine: instanced draws. The instanced vertex shader reads
    // SV_InstanceID from v2.x, converts it with utof and shifts the triangle
    // right by half the instance number. One DrawInstanced(3,2,0,0) must
    // produce both the base-position and the shifted triangle. ----
    struct GraphicsPso ipso;
    memset(&ipso, 0, sizeof(ipso));
    ipso.root = groot;
    ipso.vs = vertex_instanced_dxbc;
    ipso.vs_len = sizeof(vertex_instanced_dxbc);
    ipso.ps = pixel_dxbc;
    ipso.ps_len = sizeof(pixel_dxbc);
    ipso.input_elements = elements;
    ipso.input_count = 2;
    ipso.topology_type = 3;
    ipso.num_rts = 1;
    ipso.rtv_formats[0] = 28;
    ipso.cull = 1;
    ipso.rt[0].write_mask = 15;
    ipso.sample_mask = 0xffffffffu;
    ipso.sample_count = 1;
    Obj *ipso_obj = 0;
    OK(CALL(dev, 10, &ipso, &iid_pso, &ipso_obj));
    CHECK(ipso_obj != 0);
    Obj *alloc11 = 0, *list11 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc11));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc11, 0ULL, &iid_list, &list11));
    CHECK(alloc11 != 0 && list11 != 0);
    struct Barrier rt10 = {0, 0, rt, 0, 0x200, 0x4, 0};
    CALL(list11, 26, 1ULL, &rt10);
    CALL(list11, 25, (u64)ipso_obj);
    CALL(list11, 30, (u64)groot);
    CALL(list11, 46, 1ULL, rts_arr, 0ULL, 0ULL);
    CALL(list11, 21, 1ULL, vp);
    CALL(list11, 48, rtv_cpu, clear, 0ULL, 0ULL);
    CALL(list11, 36, 0ULL, 8ULL, identity, 0ULL);
    CALL(list11, 44, 0ULL, 1ULL, &vbview);
    CALL(list11, 20, 4ULL);
    CALL(list11, 12, 3ULL, 2ULL, 0ULL, 0ULL); // DrawInstanced(3,2,0,0)
    struct Barrier rtcopy9 = {0, 0, rt, 0, 0x4, 0x200, 0};
    CALL(list11, 26, 1ULL, &rtcopy9);
    CALL(list11, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL);
    OK(CALL(list11, 9, 0ULL));
    Obj *lists11[1] = {list11};
    OK(CALL(queue, 10, 1ULL, lists11));
    OK(CALL(queue, 14, (u64)fence, 10ULL));
    u64 event10 = CreateEventW(0, 0, 0, 0);
    CHECK(event10 != 0);
    OK(CALL(fence, 9, 10ULL, event10));
    CHECK(WaitForSingleObject(event10, 5000) == 0);
    CloseHandle(event10);
    u8 *pixels9 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &pixels9));
    CHECK(pixels9 != 0);
    // Row 40: base triangle covers column 24 (instance 0), the shifted copy
    // covers column 46 (instance 1), column 12 stays clear.
    u8 *inst_a = pixels9 + 40 * 256 + 24 * 4;
    CHECK(inst_a[0] == 0xff && inst_a[1] == 0x00 && inst_a[2] == 0xff);
    u8 *inst_b = pixels9 + 40 * 256 + 46 * 4;
    CHECK(inst_b[0] == 0xff && inst_b[1] == 0x00 && inst_b[2] == 0xff);
    u8 *inst_c = pixels9 + 40 * 256 + 12 * 4;
    CHECK(inst_c[0] == 0x00 && inst_c[1] == 0x00 && inst_c[2] == 0x00);
    CALL(texreadback, 9, 0ULL, 0ULL);

    // ---- Frame ten: stencil test and operations on depth24/stencil8. A
    // first pipeline writes reference 1 into the stencil byte wherever its
    // bottom-left triangle covers (ndc x+y<0); a second pipeline testing
    // EQUAL then passes only inside that region. The inside probe must show
    // the second color and stencil byte 1 over quantized depth 0.5; the
    // outside probe keeps the clear color and stencil byte 0. ----
    struct ResourceDesc sdesc;
    memset(&sdesc, 0, sizeof(sdesc));
    sdesc.dimension = 2;
    sdesc.width = 64;
    sdesc.height = 64;
    sdesc.depth = 1;
    sdesc.mips = 1;
    sdesc.format = 45; // D24_UNORM_S8_UINT
    sdesc.sample_count = 1;
    Obj *stex = 0;
    OK(CALL(dev, 27, &default_heap, 0ULL, &sdesc, 0ULL, 0ULL, &iid_resource, &stex));
    CHECK(stex != 0);
    struct HeapDesc dsvh2 = {3, 1, 0, 0};
    Obj *dsv_heap2 = 0;
    OK(CALL(dev, 14, &dsvh2, &iid_heap, &dsv_heap2));
    CHECK(dsv_heap2 != 0);
    u64 dsv2_cpu = CALL(dsv_heap2, 9, 0ULL);
    CHECK(dsv2_cpu != 0);
    CALL(dev, 21, (u64)stex, 0ULL, dsv2_cpu);

    struct GraphicsPso spso_a = gpso;
    spso_a.depth_enable = 1;
    spso_a.depth_write = 1;
    spso_a.depth_func = 8; // ALWAYS
    spso_a.dsv_format = 45;
    spso_a.stencil_enable = 1;
    spso_a.stencil_read = 0xff;
    spso_a.stencil_write = 0xff;
    for (u32 f = 0; f < 4; ++f) {
        spso_a.front[f] = (u32[]){1, 1, 3, 8}[f]; // KEEP, KEEP, REPLACE, ALWAYS
        spso_a.back[f] = spso_a.front[f];
    }
    Obj *pso_st_a = 0;
    OK(CALL(dev, 10, &spso_a, &iid_pso, &pso_st_a));
    CHECK(pso_st_a != 0);
    struct GraphicsPso spso_b = spso_a;
    spso_b.front[2] = 1; // pass KEEP: the write already happened
    spso_b.front[3] = 3; // func EQUAL
    spso_b.back[2] = 1;
    spso_b.back[3] = 3;
    Obj *pso_st_b = 0;
    OK(CALL(dev, 10, &spso_b, &iid_pso, &pso_st_b));
    CHECK(pso_st_b != 0);

    struct ResourceDesc st_vb_desc = buf;
    st_vb_desc.width = 192;
    Obj *st_vb3 = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &st_vb_desc, 0x40ULL, 0ULL, &iid_resource, &st_vb3));
    CHECK(st_vb3 != 0);
    float *st_vd = 0;
    OK(CALL(st_vb3, 8, 0ULL, 0ULL, &st_vd));
    CHECK(st_vd != 0);
    float tri_a[3][2] = {{-1.0f, -1.0f}, {1.0f, -1.0f}, {-1.0f, 1.0f}};
    float tri_b[3][2] = {{-1.0f, -1.0f}, {3.0f, -1.0f}, {-1.0f, 3.0f}};
    for (u32 v = 0; v < 3; ++v) {
        st_vd[v * 8 + 0] = tri_a[v][0];
        st_vd[v * 8 + 1] = tri_a[v][1];
        st_vd[v * 8 + 2] = 0.5f;
        st_vd[v * 8 + 3] = 1.0f;
        st_vd[v * 8 + 4] = 1.0f; // magenta
        st_vd[v * 8 + 5] = 0.0f;
        st_vd[v * 8 + 6] = 1.0f;
        st_vd[v * 8 + 7] = 1.0f;
        st_vd[24 + v * 8 + 0] = tri_b[v][0];
        st_vd[24 + v * 8 + 1] = tri_b[v][1];
        st_vd[24 + v * 8 + 2] = 0.5f;
        st_vd[24 + v * 8 + 3] = 1.0f;
        st_vd[24 + v * 8 + 4] = 0.0f; // cyan
        st_vd[24 + v * 8 + 5] = 1.0f;
        st_vd[24 + v * 8 + 6] = 1.0f;
        st_vd[24 + v * 8 + 7] = 1.0f;
    }
    CALL(st_vb3, 9, 0ULL, 0ULL);

    // List ten-a: clear depth/stencil and write stencil 1 through REPLACE.
    Obj *stalloc10 = 0, *stlist10 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &stalloc10));
    OK(CALL(dev, 12, 0ULL, 0ULL, stalloc10, 0ULL, &iid_list, &stlist10));
    struct Barrier strt10 = {0, 0, rt, 0, 0x200, 0x4, 0};
    struct Barrier sb = {0, 0, stex, 0, 0, 0x10, 0};
    CALL(stlist10, 26, 1ULL, &strt10);
    CALL(stlist10, 26, 1ULL, &sb);
    CALL(stlist10, 25, (u64)pso_st_a);
    CALL(stlist10, 30, (u64)groot);
    CALL(stlist10, 46, 1ULL, rts_arr, 0ULL, &dsv2_cpu);
    CALL(stlist10, 21, 1ULL, vp);
    CALL(stlist10, 48, rtv_cpu, clear, 0ULL, 0ULL);
    typedef void (*ClearDsvFn10)(u64, u64, u32, float, u32, u32, u64);
    ClearDsvFn10 cleardsv10;
    memcpy(&cleardsv10, &stlist10->vtable[47], sizeof(cleardsv10));
    cleardsv10((u64)stlist10, dsv2_cpu, 1, 1.0f, 0, 0, 0);
    CALL(stlist10, 24, 1ULL); // OMSetStencilRef(1)
    CALL(stlist10, 36, 0ULL, 8ULL, identity, 0ULL);
    struct VbView st_vbview3 = {CALL(st_vb3, 11, 0ULL), 192, 32};
    CALL(stlist10, 44, 0ULL, 1ULL, &st_vbview3);
    CALL(stlist10, 20, 4ULL);
    CALL(stlist10, 12, 3ULL, 1ULL, 0ULL, 0ULL);
    OK(CALL(stlist10, 9, 0ULL));
    Obj *stlists10[1] = {stlist10};
    OK(CALL(queue, 10, 1ULL, stlists10));
    OK(CALL(queue, 14, (u64)fence, 10ULL));
    u64 stevent10 = CreateEventW(0, 0, 0, 0);
    CHECK(stevent10 != 0);
    OK(CALL(fence, 9, 10ULL, stevent10));
    CHECK(WaitForSingleObject(stevent10, 5000) == 0);
    CloseHandle(stevent10);

    // List ten-b: the EQUAL-test pipeline repaints only stencil-1 pixels,
    // then both surfaces are copied out.
    Obj *stalloc11 = 0, *stlist11 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &stalloc11));
    OK(CALL(dev, 12, 0ULL, 0ULL, stalloc11, 0ULL, &iid_list, &stlist11));
    CALL(stlist11, 25, (u64)pso_st_b);
    CALL(stlist11, 30, (u64)groot);
    CALL(stlist11, 46, 1ULL, rts_arr, 0ULL, &dsv2_cpu);
    CALL(stlist11, 21, 1ULL, vp);
    CALL(stlist11, 24, 1ULL);
    CALL(stlist11, 36, 0ULL, 8ULL, identity, 0ULL);
    CALL(stlist11, 44, 0ULL, 1ULL, &st_vbview3);
    CALL(stlist11, 20, 4ULL);
    CALL(stlist11, 12, 3ULL, 1ULL, 3ULL, 0ULL);
    struct Barrier rt11 = {0, 0, rt, 0, 0x4, 0x200, 0};
    struct Barrier scopy = {0, 0, stex, 0, 0x10, 0x200, 0};
    CALL(stlist11, 26, 1ULL, &rt11);
    CALL(stlist11, 26, 1ULL, &scopy);
    CALL(stlist11, 16, &dstloc, 0ULL, 0ULL, 0ULL, &srcloc, 0ULL);
    struct TexCopyLoc sdst = {depthreadback, 2, 0, 0, 45, 64, 64, 1, 256};
    struct TexCopyLoc ssrc;
    memset(&ssrc, 0, sizeof(ssrc));
    ssrc.res = stex;
    ssrc.type = 1;
    CALL(stlist11, 16, &sdst, 0ULL, 0ULL, 0ULL, &ssrc, 0ULL);
    OK(CALL(stlist11, 9, 0ULL));
    Obj *stlists11[1] = {stlist11};
    OK(CALL(queue, 10, 1ULL, stlists11));
    OK(CALL(queue, 14, (u64)fence, 11ULL));
    u64 stevent11 = CreateEventW(0, 0, 0, 0);
    CHECK(stevent11 != 0);
    OK(CALL(fence, 9, 11ULL, stevent11));
    CHECK(WaitForSingleObject(stevent11, 5000) == 0);
    CloseHandle(stevent11);

    // Inside the written region (ndc x+y<0): cyan repaint, stencil byte 1,
    // quantized depth 0.5 = 0x800000. Outside: clear black and the clear
    // word 0x00ffffff.
    u8 *stpixels10 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &stpixels10));
    CHECK(stpixels10 != 0);
    u8 *inside10 = stpixels10 + 48 * 256 + 16 * 4;
    CHECK(inside10[0] == 0x00 && inside10[1] == 0xff && inside10[2] == 0xff && inside10[3] == 0xff);
    u8 *outside10 = stpixels10 + 16 * 256 + 48 * 4;
    CHECK(outside10[0] == 0x00 && outside10[1] == 0x00 && outside10[2] == 0x00 && outside10[3] == 0xff);
    CALL(texreadback, 9, 0ULL, 0ULL);
    u8 *swords = 0;
    OK(CALL(depthreadback, 8, 0ULL, 0ULL, &swords));
    CHECK(swords != 0);
    u32 sw_in = *(u32 *)(swords + 48 * 256 + 16 * 4);
    u32 sw_out = *(u32 *)(swords + 16 * 256 + 48 * 4);
    CHECK(sw_in == 0x01800000U);
    CHECK(sw_out == 0x00ffffffU);
    CALL(depthreadback, 9, 0ULL, 0ULL);

    // ---- frame eleven: a DXGI flip swapchain created against the d3d12
    // command queue. Both back buffers are cleared through the render
    // target view bridge and presented in order; the host verifies the
    // exact published pixels of both frames. ----
    static const struct Guid iid_factory = {0x1bc6ea02, 0xef36, 0x464f, {0xbf, 0x0c, 0x21, 0xca, 0x39, 0xe5, 0x16, 0x8a}};
    static const u16 pcls[] = {'X', 'n', 'r', '1', '1', 0};
    static const u16 ptitle[] = {'p', 'r', 'e', 's', 'e', 'n', 't', 0};
    struct WindowClass wc;
    memset(&wc, 0, sizeof(wc));
    wc.size = 80;
    wc.proc = (u64)&present_window_proc;
    wc.class_name = pcls;
    CHECK(RegisterClassExW(&wc) != 0);
    u64 hwnd = CreateWindowExW(0, pcls, ptitle, 0, 0, 0, 64, 64, 0, 0, 0, 0);
    CHECK(hwnd != 0);
    Obj *factory = 0;
    OK(CreateDXGIFactory2(0, &iid_factory, &factory));
    CHECK(factory != 0);
    // Two flip-model buffers in RGBA8; usage render-target output.
    struct SwapDesc1 swd = {64, 64, 28, 0, 1, 0, 32, 2, 0, 4, 0, 0};
    Obj *chain = 0;
    OK(CALL(factory, 15, queue, hwnd, &swd, 0ULL, 0ULL, &chain)); // CreateSwapChainForHwnd
    CHECK(chain != 0);
    // RTV heap reused across both buffers.
    struct HeapDesc rtvh11 = {2, 2, 0, 0};
    Obj *rtv_heap11 = 0;
    OK(CALL(dev, 14, &rtvh11, &iid_heap, &rtv_heap11));
    CHECK(rtv_heap11 != 0);
    // A second RTV heap receives copies through CopyDescriptorsSimple;
    // the clears below run through the copied handles, so a broken copy
    // path breaks the pixel-exact verification.
    Obj *rtv_heap_copy = 0;
    OK(CALL(dev, 14, &rtvh11, &iid_heap, &rtv_heap_copy));
    CHECK(rtv_heap_copy != 0);
    u64 copy_base = CALL(rtv_heap_copy, 9, 0ULL);
    u64 rtv_base = CALL(rtv_heap11, 9, 0ULL);
    u64 rtv_stride = CALL(dev, 15, 2ULL); // GetDescriptorHandleIncrementSize RTV
    CHECK(rtv_stride != 0);
    static const float frame_colors[2][4] = {{1.0f, 0.0f, 0.0f, 1.0f}, {0.0f, 1.0f, 0.0f, 1.0f}};
    for (u32 frame = 0; frame < 2; ++frame) {
        // IDXGISwapChain3::GetCurrentBackBufferIndex must report the
        // rotating flip index before each frame's buffer is fetched.
        CHECK(CALL(chain, 36, 0ULL) == (u64)frame);
        Obj *bb = 0;
        OK(CALL(chain, 9, (u64)frame, &iid_resource, &bb)); // GetBuffer
        CHECK(bb != 0);
        CALL(dev, 20, (u64)bb, 0ULL, rtv_base + frame * rtv_stride); // CreateRenderTargetView
        // Copy the descriptor into the second heap; the copy, not the
        // original, drives the render-target binding below.
        OK(CALL(dev, 24, 1ULL, copy_base + frame * rtv_stride, rtv_base + frame * rtv_stride, 2ULL)); // CopyDescriptorsSimple
        Obj *palloc = 0, *plist = 0;
        OK(CALL(dev, 9, 0ULL, &iid_allocator, &palloc));
        OK(CALL(dev, 12, 0ULL, 0ULL, palloc, 0ULL, &iid_list, &plist));
        struct Barrier to_rt = {0, 0, bb, 0, 0, 0x4, 0}; // COMMON -> RENDER_TARGET
        CALL(plist, 26, 1ULL, &to_rt);
        u64 rtvs[1] = {copy_base + frame * rtv_stride};
        CALL(plist, 46, 1ULL, rtvs, 0ULL, 0ULL); // OMSetRenderTargets
        float rgba[4] = {frame_colors[frame][0], frame_colors[frame][1], frame_colors[frame][2], frame_colors[frame][3]};
        CALL(plist, 48, rtvs[0], rgba, 0ULL, 0ULL); // ClearRenderTargetView
        struct Barrier to_present = {0, 0, bb, 0, 0x4, 0, 0}; // RENDER_TARGET -> PRESENT(COMMON)
        CALL(plist, 26, 1ULL, &to_present);
        OK(CALL(plist, 9, 0ULL)); // Close
        Obj *plists[1] = {plist};
        OK(CALL(queue, 10, 1ULL, plists)); // ExecuteCommandLists
        OK(CALL(chain, 8, 0ULL, 0ULL)); // Present
    }

    // ---- Negative: ResizeBuffers while GetBuffer references are still
    // live must fail with DXGI_ERROR_INVALID_CALL, exactly as Microsoft
    // Learn requires; the references above were never released. ----
    CHECK(CALL(chain, 13, 0ULL, 0ULL, 0ULL, 0ULL, 0ULL) != 0);

    // ---- Negative: presenting a back buffer that never transitioned
    // back to PRESENT must fail. Buffer zero is moved to RENDER_TARGET
    // and presented without the return transition. ----
    Obj *bbn = 0;
    OK(CALL(chain, 9, 0ULL, &iid_resource, &bbn));
    CHECK(bbn != 0);
    Obj *nalloc = 0, *nlist = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &nalloc));
    OK(CALL(dev, 12, 0ULL, 0ULL, nalloc, 0ULL, &iid_list, &nlist));
    struct Barrier to_rt_neg = {0, 0, bbn, 0, 0, 0x4, 0}; // COMMON -> RENDER_TARGET
    CALL(nlist, 26, 1ULL, &to_rt_neg);
    OK(CALL(nlist, 9, 0ULL)); // Close
    Obj *nlists[1] = {nlist};
    OK(CALL(queue, 10, 1ULL, nlists)); // ExecuteCommandLists
    CHECK(CALL(chain, 8, 0ULL, 0ULL) != 0); // Present must fail in RENDER_TARGET

    // ---- MRT frame: one triangle writing two render targets through
    // the dual-output pixel shader. Target zero must observe magenta
    // (the varying) and target one cyan (the permuted varying), so the
    // MRT routing is pixel-exact per slot. ----
    struct HeapDesc mrth = {2, 2, 0, 0};
    Obj *mrt_heap = 0;
    OK(CALL(dev, 14, &mrth, &iid_heap, &mrt_heap));
    CHECK(mrt_heap != 0);
    u64 mrt_base = CALL(mrt_heap, 9, 0ULL);
    struct ResourceDesc mrtd = tex;
    Obj *mrt0 = 0, *mrt1 = 0;
    OK(CALL(dev, 27, &default_heap, 0ULL, &mrtd, 0ULL, 0ULL, &iid_resource, &mrt0));
    OK(CALL(dev, 27, &default_heap, 0ULL, &mrtd, 0ULL, 0ULL, &iid_resource, &mrt1));
    CHECK(mrt0 != 0 && mrt1 != 0);
    CALL(dev, 20, (u64)mrt0, 0ULL, mrt_base); // RTV slot 0
    CALL(dev, 20, (u64)mrt1, 0ULL, mrt_base + rtv_stride); // RTV slot 1
    // MRT pipeline state: same everything, two targets, dual-output ps.
    struct GraphicsPso mrt_pso = gpso;
    mrt_pso.ps = pixel_mrt_dxbc;
    mrt_pso.ps_len = sizeof(pixel_mrt_dxbc);
    mrt_pso.num_rts = 2;
    mrt_pso.rtv_formats[0] = 28;
    mrt_pso.rtv_formats[1] = 28;
    mrt_pso.rt[1].write_mask = 15;
    Obj *mrtpso_obj = 0;
    OK(CALL(dev, 10, &mrt_pso, &iid_pso, &mrtpso_obj));
    CHECK(mrtpso_obj != 0);
    Obj *malloc_ = 0, *mlist = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &malloc_));
    OK(CALL(dev, 12, 0ULL, 0ULL, malloc_, 0ULL, &iid_list, &mlist));
    CHECK(malloc_ != 0 && mlist != 0);
    struct Barrier mrt_bars[2] = {
        {0, 0, mrt0, 0, 0, 0x4, 0},
        {0, 0, mrt1, 0, 0, 0x4, 0},
    };
    CALL(mlist, 26, 2ULL, mrt_bars); // both COMMON -> RENDER_TARGET
    CALL(mlist, 25, (u64)mrtpso_obj);
    CALL(mlist, 30, (u64)groot);
    u64 mrt_handles[2] = {mrt_base, mrt_base + rtv_stride};
    CALL(mlist, 46, 2ULL, mrt_handles, 0ULL, 0ULL); // OMSetRenderTargets x2
    CALL(mlist, 21, 1ULL, vp);
    CALL(mlist, 48, mrt_base, clear, 0ULL, 0ULL); // clear target zero
    CALL(mlist, 48, mrt_base + rtv_stride, clear, 0ULL, 0ULL); // clear target one
    CALL(mlist, 36, 0ULL, 8ULL, transform, 0ULL);
    CALL(mlist, 44, 0ULL, 1ULL, &vbview);
    CALL(mlist, 20, 4ULL);
    CALL(mlist, 12, 3ULL, 1ULL, 0ULL, 0ULL); // DrawInstanced(3,1,0,0)
    struct Barrier mrt_copy[2] = {
        {0, 0, mrt0, 0, 0x4, 0x200, 0},
        {0, 0, mrt1, 0, 0x4, 0x200, 0},
    };
    CALL(mlist, 26, 2ULL, mrt_copy); // both RENDER_TARGET -> COPY_SOURCE
    struct TexCopyLoc mdst0 = {texreadback, 2, 0, 0, 28, 64, 64, 1, 256};
    struct TexCopyLoc msrc0;
    memset(&msrc0, 0, sizeof(msrc0));
    msrc0.res = mrt0;
    msrc0.type = 1;
    CALL(mlist, 16, &mdst0, 0ULL, 0ULL, 0ULL, &msrc0, 0ULL);
    struct TexCopyLoc mdst1 = {depthreadback, 2, 0, 0, 28, 64, 64, 1, 256};
    struct TexCopyLoc msrc1;
    memset(&msrc1, 0, sizeof(msrc1));
    msrc1.res = mrt1;
    msrc1.type = 1;
    CALL(mlist, 16, &mdst1, 0ULL, 0ULL, 0ULL, &msrc1, 0ULL);
    OK(CALL(mlist, 9, 0ULL)); // Close
    Obj *mlists[1] = {mlist};
    OK(CALL(queue, 10, 1ULL, mlists)); // ExecuteCommandLists
    OK(CALL(queue, 14, (u64)fence, 90ULL));
    u64 mevent = CreateEventW(0, 0, 0, 0);
    CHECK(mevent != 0);
    OK(CALL(fence, 9, 90ULL, mevent));
    CHECK(WaitForSingleObject(mevent, 5000) == 0);
    CloseHandle(mevent);
    // Verify per-slot routing: magenta in target zero, cyan in target one.
    u8 *mpix0 = 0;
    OK(CALL(texreadback, 8, 0ULL, 0ULL, &mpix0));
    CHECK(mpix0 != 0);
    u8 *mc0 = mpix0 + 32 * 256 + 32 * 4;
    CHECK(mc0[0] == 0xff && mc0[1] == 0x00 && mc0[2] == 0xff && mc0[3] == 0xff);
    if (mc0[2] != 0xff) ExitProcess((u64)(2600 + mc0[2]));
    if (mc0[3] != 0xff) ExitProcess((u64)(2900 + mc0[3]));
    CALL(texreadback, 9, 0ULL, 0ULL);
    u8 *mpix1 = 0;
    OK(CALL(depthreadback, 8, 0ULL, 0ULL, &mpix1));
    CHECK(mpix1 != 0);
    u8 *mc1 = mpix1 + 32 * 256 + 32 * 4;
    CHECK(mc1[0] == 0x00 && mc1[1] == 0xff && mc1[2] == 0xff && mc1[3] == 0xff);
    CALL(depthreadback, 9, 0ULL, 0ULL);

    // ---- Negatives: bundle legality. A resource barrier and a nested
    // ExecuteBundle are illegal inside a bundle and must fail at record
    // time, exactly as Microsoft Learn documents. ----
    Obj *nballoc = 0, *nbundle = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &nballoc));
    OK(CALL(dev, 12, 0ULL, 1ULL, nballoc, 0ULL, &iid_list, &nbundle));
    CHECK(nballoc != 0 && nbundle != 0);
    struct Barrier illegal_bar = {0, 0, rt, 0, 0, 0x4, 0};
    CHECK(CALL(nbundle, 26, 1ULL, &illegal_bar) != 0); // ResourceBarrier in bundle
    CHECK(CALL(nbundle, 27, (u64)bundle) != 0); // nested ExecuteBundle

    // ---- Negative: ExecuteIndirect over an argument buffer that never
    // entered INDIRECT_ARGUMENT state must fail execution. The pipeline
    // setup is complete, so only the missing state can fail it. ----
    // A dedicated render target whose state is fully controlled here:
    // created in COMMON and transitioned inside the negative list, so a
    // neutered indirect validation would let the whole list succeed.
    struct ResourceDesc negrt_desc = tex;
    Obj *negrt = 0;
    OK(CALL(dev, 27, &default_heap, 0ULL, &negrt_desc, 0ULL, 0ULL, &iid_resource, &negrt));
    CHECK(negrt != 0);
    CALL(dev, 20, (u64)negrt, 0ULL, rtv_base + rtv_stride); // CreateRenderTargetView slot 1
    u64 negrts[1] = {rtv_base + rtv_stride};
    Obj *negargs = 0;
    OK(CALL(dev, 27, &upload_heap, 0ULL, &args_desc, 0x40ULL, 0ULL, &iid_resource, &negargs));
    CHECK(negargs != 0);
    u32 *negdata = 0;
    OK(CALL(negargs, 8, 0ULL, 0ULL, &negdata));
    CHECK(negdata != 0);
    negdata[0] = 3;
    negdata[1] = 1;
    negdata[2] = 0;
    negdata[3] = 0;
    CALL(negargs, 9, 0ULL, 0ULL);
    u64 negva = CALL(negargs, 11, 0ULL);
    CHECK(negva != 0);
    Obj *ialloc = 0, *ilist = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &ialloc));
    OK(CALL(dev, 12, 0ULL, 0ULL, ialloc, 0ULL, &iid_list, &ilist));
    struct Barrier neg_rt_bar = {0, 0, negrt, 0, 0, 0x4, 0}; // COMMON -> RENDER_TARGET
    CALL(ilist, 26, 1ULL, &neg_rt_bar);
    CALL(ilist, 25, (u64)gpso_obj); // SetPipelineState
    CALL(ilist, 30, (u64)groot); // SetGraphicsRootSignature
    CALL(ilist, 46, 1ULL, negrts, 0ULL, 0ULL); // OMSetRenderTargets
    CALL(ilist, 21, 1ULL, vp); // RSSetViewports
    CALL(ilist, 36, 0ULL, 8ULL, transform, 0ULL); // SetGraphicsRoot32BitConstants
    CALL(ilist, 44, 0ULL, 1ULL, &vbview); // IASetVertexBuffers
    CALL(ilist, 20, 4ULL); // IASetPrimitiveTopology
    CALL(ilist, 59, (u64)sig, 1ULL, negva, 0ULL, 0ULL, 0ULL); // ExecuteIndirect — no barrier
    OK(CALL(ilist, 9, 0ULL)); // Close
    Obj *ilists[1] = {ilist};
    CHECK(CALL(queue, 10, 1ULL, ilists) != 0); // ExecuteCommandLists must fail

    // ---- Negative: a sampling draw whose texture never left COPY_DEST
    // must fail ExecuteCommandLists — the PIXEL_SHADER_RESOURCE barrier
    // validation is load-bearing, not advisory. ----
    Obj *texbad = 0;
    OK(CALL(dev, 27, &default_heap, 0ULL, &tin, 0ULL, 0ULL, &iid_resource, &texbad));
    CHECK(texbad != 0);
    struct HeapDesc srvh2 = {0, 1, 0, 0};
    Obj *srv_heap2 = 0;
    OK(CALL(dev, 14, &srvh2, &iid_heap, &srv_heap2));
    CHECK(srv_heap2 != 0);
    u64 srv_cpu2 = CALL(srv_heap2, 9, 0ULL);
    CALL(dev, 18, (u64)texbad, 0ULL, srv_cpu2);
    Obj *alloc9 = 0, *list9 = 0;
    OK(CALL(dev, 9, 0ULL, &iid_allocator, &alloc9));
    OK(CALL(dev, 12, 0ULL, 0ULL, alloc9, 0ULL, &iid_list, &list9));
    struct Barrier rt8 = {0, 0, rt, 0, 0x200, 0x4, 0};
    struct Barrier texbad_dest = {0, 0, texbad, 0, 0, 0x400, 0}; // COPY_DEST, never to SRV
    struct Barrier pair9[2] = {rt8, texbad_dest};
    CALL(list9, 26, 2ULL, pair9);
    CALL(list9, 25, (u64)tpso_obj);
    CALL(list9, 30, (u64)troot);
    CALL(list9, 46, 1ULL, rts_arr, 0ULL, 0ULL);
    CALL(list9, 21, 1ULL, vp);
    CALL(list9, 36, 0ULL, 8ULL, identity, 0ULL);
    CALL(list9, 32, 1ULL, srv_cpu2);
    CALL(list9, 32, 2ULL, smp_cpu);
    CALL(list9, 44, 0ULL, 1ULL, &fsvbview);
    CALL(list9, 20, 4ULL);
    CALL(list9, 12, 3ULL, 1ULL, 0ULL, 0ULL);
    OK(CALL(list9, 9, 0ULL));
    Obj *lists9[1] = {list9};
    CHECK(HR(CALL(queue, 10, 1ULL, lists9)) != 0); // must fail: no PIXEL_SRV state



    // ---- Negative: stencil state is only admitted on depth24/stencil8,
    // and out-of-range operations must fail pipeline creation. ----
    struct GraphicsPso spso_badfmt = spso_a;
    spso_badfmt.dsv_format = 40; // D32 carries no stencil byte
    Obj *pso_bad_st = 0;
    CHECK(HR(CALL(dev, 10, &spso_badfmt, &iid_pso, &pso_bad_st)) != 0);
    struct GraphicsPso spso_badop = spso_a;
    spso_badop.front[2] = 9; // no such stencil operation
    CHECK(HR(CALL(dev, 10, &spso_badop, &iid_pso, &pso_bad_st)) != 0);

    ExitProcess(66);
    return 66;
}

void entrypoint(void) { entry(); }
