// SPDX-License-Identifier: GPL-3.0-or-later

// Independently authored freestanding PE32+ D3D12 + DXGI acceptance fixture.
// Exercises window setup, IDXGIFactory4 adapter enumeration, D3D12 device/queue/
// allocator/list/fence + Win32 event synchronization, IDXGISwapChain3 creation,
// COM identity, CBV/SRV/UAV/Sampler descriptor heaps, root descriptor tables and
// 32-bit root constants, texture mipmaps, indexed/instanced draws, ResizeBuffers,
// explicit Present/Present1, and clean COM + window shutdown.

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef int i32;

int _fltused = 0;

#define IMPORT __declspec(dllimport)
#define S_OK 0
#define WS_OVERLAPPEDWINDOW 0x00CF0000u
#define SW_SHOW 5u
#define DXGI_FORMAT_UNKNOWN 0u
#define DXGI_FORMAT_R8G8B8A8_UNORM 28u
#define DXGI_FORMAT_R16_UINT 57u
#define DXGI_USAGE_RENDER_TARGET_OUTPUT 0x20u
#define DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL 3u
#define D3D_FEATURE_LEVEL_12_0 0xC000u
#define D3D12_COMMAND_LIST_TYPE_DIRECT 0u
#define D3D12_HEAP_TYPE_DEFAULT 1u
#define D3D12_HEAP_TYPE_UPLOAD 2u
#define D3D12_RESOURCE_DIMENSION_BUFFER 1u
#define D3D12_RESOURCE_DIMENSION_TEXTURE2D 3u
#define D3D12_TEXTURE_LAYOUT_UNKNOWN 0u
#define D3D12_TEXTURE_LAYOUT_ROW_MAJOR 1u
#define D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS 4u
#define D3D12_RESOURCE_STATE_COMMON 0u
#define D3D12_RESOURCE_STATE_PRESENT 0u
#define D3D12_RESOURCE_STATE_RENDER_TARGET 4u
#define D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE 0x80u
#define D3D12_RESOURCE_STATE_COPY_DEST 0x400u
#define D3D12_RESOURCE_STATE_GENERIC_READ 0xAC3u
#define D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV 0u
#define D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER 1u
#define D3D12_DESCRIPTOR_HEAP_TYPE_RTV 2u
#define D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE 1u
#define D3D12_PRIMITIVE_TOPOLOGY_TRIANGLELIST 4u
#define D3D12_ALL_SUBRESOURCES 0xFFFFFFFFu
#define WAIT_OBJECT_0 0u

IMPORT u64 CreateEventExW(void *security, const u16 *name, u32 flags, u32 access);
IMPORT u32 WaitForSingleObject(u64 handle, u32 timeout_ms);
IMPORT int CloseHandle(u64 handle);
IMPORT __declspec(noreturn) void ExitProcess(u32 status);

IMPORT u16 RegisterClassExA(const void *wc);
IMPORT u64 CreateWindowExA(u32 ex_style, const char *class_name, const char *title,
                           u32 style, i32 x, i32 y, i32 w, i32 h, u64 parent,
                           u64 menu, u64 instance, void *param);
IMPORT int ShowWindow(u64 hwnd, i32 cmd_show);
IMPORT int DestroyWindow(u64 hwnd);
IMPORT int UnregisterClassA(const char *class_name, u64 instance);
IMPORT u64 DefWindowProcA(u64 hwnd, u32 msg, u64 wp, u64 lp);

IMPORT int CreateDXGIFactory2(u32 flags, const u8 *riid, void **factory);
IMPORT int D3D12CreateDevice(void *adapter, u32 min_feature_level, const u8 *riid, void **device);
IMPORT int D3D12SerializeVersionedRootSignature(const void *desc, void **blob, void **error_blob);
#ifdef SYNTHETIC_RUNTIME_LIFECYCLE
IMPORT u64 XGameRuntimeInitialize(void);
IMPORT void XGameRuntimeUninitialize(void);
#endif

static const u8 IID_IDXGIFactory4[16] = {
    0x02, 0xea, 0xc6, 0x1b, 0x36, 0xef, 0x4f, 0x46, 0xbf, 0x0c, 0x21, 0xca, 0x39, 0xe5, 0x16, 0x8a,
};
static const u8 IID_IDXGIAdapter1[16] = {
    0x61, 0x8f, 0x03, 0x29, 0x39, 0x38, 0x26, 0x46, 0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05,
};
static const u8 IID_IDXGISwapChain3[16] = {
    0xdb, 0x9b, 0xd9, 0x94, 0xf8, 0xf1, 0xb0, 0x4a, 0xb2, 0x36, 0x7d, 0xa0, 0x17, 0x0e, 0xda, 0xb1,
};
static const u8 IID_ID3D12Device[16] = {
    0xf1, 0x19, 0x98, 0x18, 0xb6, 0x1d, 0x57, 0x4b, 0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7,
};
static const u8 IID_ID3D12CommandQueue[16] = {
    0xa6, 0x70, 0xc8, 0x0e, 0x7e, 0x5d, 0x22, 0x4c, 0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed,
};
static const u8 IID_ID3D12CommandAllocator[16] = {
    0xe4, 0xde, 0x02, 0x61, 0x59, 0xaf, 0x09, 0x4b, 0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24,
};
static const u8 IID_ID3D12GraphicsCommandList[16] = {
    0x0f, 0x0d, 0x16, 0x5b, 0x1b, 0xac, 0x85, 0x41, 0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55,
};
static const u8 IID_ID3D12Fence[16] = {
    0xcf, 0x3d, 0x75, 0x0a, 0xd8, 0xc4, 0x91, 0x4b, 0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76,
};
static const u8 IID_ID3D12DescriptorHeap[16] = {
    0x1d, 0x47, 0xfb, 0x8e, 0x6c, 0x61, 0x49, 0x4f, 0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51,
};
static const u8 IID_ID3D12RootSignature[16] = {
    0x66, 0x6b, 0x4a, 0xc5, 0xdf, 0x72, 0xe8, 0x4e, 0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14,
};
static const u8 IID_ID3D12Resource[16] = {
    0xbe, 0x42, 0x64, 0x69, 0x2e, 0xa7, 0x59, 0x40, 0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad,
};

typedef void **com_obj_t;
#define VT(obj) (*(void ***)(obj))

static void zero_bytes(void *dst, u32 n) {
    volatile u8 *p = (volatile u8 *)dst;
    while (n--) {
        *p++ = 0;
    }
}

static void require(int cond, u32 code) {
    if (!cond) {
        ExitProcess(code);
    }
}

static u32 com_release(void *obj) {
    return ((u32(*)(void *))VT(obj)[2])(obj);
}

static u64 wnd_proc(u64 hwnd, u32 msg, u64 wp, u64 lp) {
    return DefWindowProcA(hwnd, msg, wp, lp);
}

static void set_transition_barrier(u8 *b, void *res, u32 before, u32 after) {
    zero_bytes(b, 32);
    *(u32 *)(b + 0) = 0; // TRANSITION
    *(u64 *)(b + 8) = (u64)res;
    *(u32 *)(b + 16) = D3D12_ALL_SUBRESOURCES;
    *(u32 *)(b + 20) = before;
    *(u32 *)(b + 24) = after;
}

static void set_uav_barrier(u8 *b, void *res) {
    zero_bytes(b, 32);
    *(u32 *)(b + 0) = 2; // UAV
    *(u64 *)(b + 8) = (u64)res;
}

static void set_buffer_desc(u8 *d, u64 width, u32 flags) {
    zero_bytes(d, 56);
    *(u32 *)(d + 0) = D3D12_RESOURCE_DIMENSION_BUFFER;
    *(u64 *)(d + 16) = width;
    *(u32 *)(d + 24) = 1;
    *(u16 *)(d + 28) = 1;
    *(u16 *)(d + 30) = 1;
    *(u32 *)(d + 32) = DXGI_FORMAT_UNKNOWN;
    *(u32 *)(d + 36) = 1;
    *(u32 *)(d + 44) = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    *(u32 *)(d + 48) = flags;
}

static void set_tex2d_desc(u8 *d, u32 w, u32 h, u16 mips) {
    zero_bytes(d, 56);
    *(u32 *)(d + 0) = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    *(u64 *)(d + 16) = w;
    *(u32 *)(d + 24) = h;
    *(u16 *)(d + 28) = 1;
    *(u16 *)(d + 30) = mips;
    *(u32 *)(d + 32) = DXGI_FORMAT_R8G8B8A8_UNORM;
    *(u32 *)(d + 36) = 1;
    *(u32 *)(d + 44) = D3D12_TEXTURE_LAYOUT_UNKNOWN;
}

static void *create_rs_textured(void *device) {
    u8 r_srv[20], r_samp[20], params[96], desc[48];
    zero_bytes(r_srv, sizeof(r_srv));
    *(u32 *)(r_srv + 0) = 0; // SRV
    *(u32 *)(r_srv + 4) = 1;
    *(u32 *)(r_srv + 8) = 0;
    *(u32 *)(r_srv + 16) = 0;

    zero_bytes(r_samp, sizeof(r_samp));
    *(u32 *)(r_samp + 0) = 3; // SAMPLER
    *(u32 *)(r_samp + 4) = 1;
    *(u32 *)(r_samp + 8) = 0;
    *(u32 *)(r_samp + 16) = 0;

    zero_bytes(params, sizeof(params));
    // [0] SRV table
    *(u32 *)(params + 0) = 0;
    *(u32 *)(params + 8) = 1;
    *(u64 *)(params + 16) = (u64)r_srv;
    *(u32 *)(params + 24) = 5; // PIXEL
    // [1] SAMPLER table
    *(u32 *)(params + 32 + 0) = 0;
    *(u32 *)(params + 32 + 8) = 1;
    *(u64 *)(params + 32 + 16) = (u64)r_samp;
    *(u32 *)(params + 32 + 24) = 5;
    // [2] 32-bit constants (4 values)
    *(u32 *)(params + 64 + 0) = 1;
    *(u32 *)(params + 64 + 8) = 0;
    *(u32 *)(params + 64 + 16) = 4;
    *(u32 *)(params + 64 + 24) = 5;

    zero_bytes(desc, sizeof(desc));
    *(u32 *)(desc + 0) = 1;
    *(u32 *)(desc + 8) = 3;
    *(u64 *)(desc + 16) = (u64)params;

    void *blob = 0;
    void *err = 0;
    require(D3D12SerializeVersionedRootSignature(desc, &blob, &err) == S_OK, 30);
    void *ptr = ((void *(*)(void *))VT(blob)[3])(blob);
    u64 size = ((u64(*)(void *))VT(blob)[4])(blob);
    void *rs = 0;
    require(((int(*)(void *, u32, const void *, u64, const u8 *, void **))VT(device)[16])(
                device, 0, ptr, size, IID_ID3D12RootSignature, &rs) == S_OK,
            31);
    com_release(blob);
    return rs;
}

static void *create_rs_constants_only(void *device) {
    u8 param[32], desc[48];
    zero_bytes(param, sizeof(param));
    *(u32 *)(param + 0) = 1; // 32BitConstants
    *(u32 *)(param + 8) = 0;
    *(u32 *)(param + 16) = 4;
    *(u32 *)(param + 24) = 5;

    zero_bytes(desc, sizeof(desc));
    *(u32 *)(desc + 0) = 1;
    *(u32 *)(desc + 8) = 1;
    *(u64 *)(desc + 16) = (u64)param;

    void *blob = 0;
    void *err = 0;
    require(D3D12SerializeVersionedRootSignature(desc, &blob, &err) == S_OK, 32);
    void *ptr = ((void *(*)(void *))VT(blob)[3])(blob);
    u64 size = ((u64(*)(void *))VT(blob)[4])(blob);
    void *rs = 0;
    require(((int(*)(void *, u32, const void *, u64, const u8 *, void **))VT(device)[16])(
                device, 0, ptr, size, IID_ID3D12RootSignature, &rs) == S_OK,
            33);
    com_release(blob);
    return rs;
}

static void wait_gpu(void *queue, void *fence, u64 event, u64 value, u32 err_base) {
    require(((int(*)(void *, void *, u64))VT(queue)[14])(queue, fence, value) == S_OK,
            err_base);
    require(((int(*)(void *, u64, u64))VT(fence)[9])(fence, value, event) == S_OK,
            err_base + 1);
    require(WaitForSingleObject(event, 5000) == WAIT_OBJECT_0, err_base + 2);
    u64 completed = ((u64(*)(void *))VT(fence)[8])(fence);
    require(completed >= value, err_base + 3);
}

void entry(void) {
#ifdef SYNTHETIC_RUNTIME_LIFECYCLE
    require(XGameRuntimeInitialize() == 0, 74);
#endif
    const char class_name[] = "PhoenixDxgiClass";
    const char title[] = "Phoenix";

    u8 wc[80];
    zero_bytes(wc, sizeof(wc));
    *(u32 *)(wc + 0) = 80;
    *(u64 *)(wc + 8) = (u64)(void *)wnd_proc;
    *(const char **)(wc + 64) = class_name;
    require(RegisterClassExA(wc) != 0, 1);

    u64 hwnd = CreateWindowExA(0, class_name, title, WS_OVERLAPPEDWINDOW, 0, 0, 16, 16, 0, 0, 0, 0);
    require(hwnd != 0, 2);
    ShowWindow(hwnd, (i32)SW_SHOW);

    void *factory = 0;
    require(CreateDXGIFactory2(0, IID_IDXGIFactory4, &factory) == S_OK, 3);
    void *adapter = 0;
    require(((int(*)(void *, u32, void **))VT(factory)[12])(factory, 0, &adapter) == S_OK, 4);
    void *adapter1 = 0;
    require(((int(*)(void *, const u8 *, void **))VT(adapter)[0])(adapter, IID_IDXGIAdapter1,
                                                                 &adapter1) == S_OK &&
                adapter1 == adapter,
            4);
    com_release(adapter1);

    // Check adapter capability reporting + LUID parity with D3D12CreateDevice
    u8 ad_desc[304];
    zero_bytes(ad_desc, sizeof(ad_desc));
    require(((int(*)(void *, void *))VT(adapter)[10])(adapter, ad_desc) == S_OK, 5);
    u32 vendor_id = *(u32 *)(ad_desc + 256);
    u64 vram = *(u64 *)(ad_desc + 272);
    u64 ad_luid = *(u64 *)(ad_desc + 296);
    require(vendor_id != 0 && vram > 0 && ad_luid != 0, 6);

    void *device = 0;
    require(D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_12_0, IID_ID3D12Device, &device) == S_OK,
            7);
    require(((u32(*)(void *))VT(device)[7])(device) == 1, 8);
    u64 dev_luid = 0;
    ((void(*)(void *, u64 *))VT(device)[43])(device, &dev_luid);
    require(dev_luid == ad_luid, 9);

    void *queue = 0;
    u8 q_desc[16];
    zero_bytes(q_desc, sizeof(q_desc));
    *(u32 *)(q_desc + 0) = D3D12_COMMAND_LIST_TYPE_DIRECT;
    require(((int(*)(void *, const void *, const u8 *, void **))VT(device)[8])(
                device, q_desc, IID_ID3D12CommandQueue, &queue) == S_OK,
            10);

    void *alloc = 0;
    require(((int(*)(void *, u32, const u8 *, void **))VT(device)[9])(
                device, D3D12_COMMAND_LIST_TYPE_DIRECT, IID_ID3D12CommandAllocator, &alloc) ==
                S_OK,
            11);

    void *list0 = 0;
    void *list1 = 0;
    require(((int(*)(void *, u32, u32, void *, void *, const u8 *, void **))VT(device)[12])(
                device, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, 0,
                IID_ID3D12GraphicsCommandList, &list0) == S_OK,
            12);
    require(((int(*)(void *, u32, u32, void *, void *, const u8 *, void **))VT(device)[12])(
                device, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, 0,
                IID_ID3D12GraphicsCommandList, &list1) == S_OK,
            13);
    require(((int(*)(void *))VT(list1)[9])(list1) == S_OK, 14);

    void *fence = 0;
    require(((int(*)(void *, u64, u32, const u8 *, void **))VT(device)[36])(
                device, 0, 0, IID_ID3D12Fence, &fence) == S_OK,
            15);
    u64 event = CreateEventExW(0, 0, 0, 0x1F0003u);
    require(event != 0, 16);

    // Create swapchain on direct queue & verify COM identity of buffers
    u8 sc_desc[48];
    zero_bytes(sc_desc, sizeof(sc_desc));
    *(u32 *)(sc_desc + 0) = 4;
    *(u32 *)(sc_desc + 4) = 4;
    *(u32 *)(sc_desc + 8) = DXGI_FORMAT_R8G8B8A8_UNORM;
    *(u32 *)(sc_desc + 16) = 1;
    *(u32 *)(sc_desc + 24) = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    *(u32 *)(sc_desc + 28) = 2;
    *(u32 *)(sc_desc + 36) = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;

    void *swapchain = 0;
    require(((int(*)(void *, void *, u64, const void *, const void *, void *, void **))
                 VT(factory)[15])(factory, queue, hwnd, sc_desc, 0, 0, &swapchain) == S_OK,
            17);
    void *sc3 = 0;
    require(((int(*)(void *, const u8 *, void **))VT(swapchain)[0])(
                swapchain, IID_IDXGISwapChain3, &sc3) == S_OK &&
                sc3 == swapchain,
            17);
    com_release(sc3);
    require(((u32(*)(void *))VT(swapchain)[36])(swapchain) == 0, 18);

    void *bb0 = 0, *bb0_dup = 0, *bb1 = 0;
    require(((int(*)(void *, u32, const u8 *, void **))VT(swapchain)[9])(
                swapchain, 0, IID_ID3D12Resource, &bb0) == S_OK,
            19);
    require(((int(*)(void *, u32, const u8 *, void **))VT(swapchain)[9])(
                swapchain, 0, IID_ID3D12Resource, &bb0_dup) == S_OK,
            20);
    require(bb0 == bb0_dup, 21);
    com_release(bb0_dup);
    require(((int(*)(void *, u32, const u8 *, void **))VT(swapchain)[9])(
                swapchain, 1, IID_ID3D12Resource, &bb1) == S_OK,
            22);

    // Descriptor heaps
    u32 rtv_inc = ((u32(*)(void *, u32))VT(device)[15])(device, D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    u32 view_inc =
        ((u32(*)(void *, u32))VT(device)[15])(device, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    require(rtv_inc == 32 && view_inc == 32, 23);

    void *rtv_heap = 0, *srv_heap = 0, *samp_heap = 0;
    u8 h_desc[16];
    zero_bytes(h_desc, sizeof(h_desc));
    *(u32 *)(h_desc + 0) = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
    *(u32 *)(h_desc + 4) = 4;
    require(((int(*)(void *, const void *, const u8 *, void **))VT(device)[14])(
                device, h_desc, IID_ID3D12DescriptorHeap, &rtv_heap) == S_OK,
            24);

    *(u32 *)(h_desc + 0) = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    *(u32 *)(h_desc + 4) = 8;
    *(u32 *)(h_desc + 8) = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    require(((int(*)(void *, const void *, const u8 *, void **))VT(device)[14])(
                device, h_desc, IID_ID3D12DescriptorHeap, &srv_heap) == S_OK,
            25);

    *(u32 *)(h_desc + 0) = D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER;
    *(u32 *)(h_desc + 4) = 4;
    *(u32 *)(h_desc + 8) = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    require(((int(*)(void *, const void *, const u8 *, void **))VT(device)[14])(
                device, h_desc, IID_ID3D12DescriptorHeap, &samp_heap) == S_OK,
            26);

    u64 rtv_cpu = 0, srv_cpu = 0, srv_gpu = 0, samp_cpu = 0, samp_gpu = 0;
    ((void(*)(void *, u64 *))VT(rtv_heap)[9])(rtv_heap, &rtv_cpu);
    ((void(*)(void *, u64 *))VT(srv_heap)[9])(srv_heap, &srv_cpu);
    ((void(*)(void *, u64 *))VT(srv_heap)[10])(srv_heap, &srv_gpu);
    ((void(*)(void *, u64 *))VT(samp_heap)[9])(samp_heap, &samp_cpu);
    ((void(*)(void *, u64 *))VT(samp_heap)[10])(samp_heap, &samp_gpu);

    ((void(*)(void *, void *, const void *, u64))VT(device)[20])(device, bb0, 0, rtv_cpu);
    ((void(*)(void *, void *, const void *, u64))VT(device)[20])(
        device, bb1, 0, rtv_cpu + rtv_inc);

    // Upload buffer + mipmapped Texture2D + UAV buffer
    u8 heap_up[20], heap_def[20], res_desc[56];
    zero_bytes(heap_up, sizeof(heap_up));
    *(u32 *)(heap_up + 0) = D3D12_HEAP_TYPE_UPLOAD;
    zero_bytes(heap_def, sizeof(heap_def));
    *(u32 *)(heap_def + 0) = D3D12_HEAP_TYPE_DEFAULT;

    void *upload = 0, *tex = 0, *uav_buf = 0;
    set_buffer_desc(res_desc, 4096, 0);
    require(((int(*)(void *, const void *, u32, const void *, u32, const void *, const u8 *,
                     void **))VT(device)[27])(device, heap_up, 0, res_desc,
                                              D3D12_RESOURCE_STATE_GENERIC_READ, 0,
                                              IID_ID3D12Resource, &upload) == S_OK,
            27);
    set_tex2d_desc(res_desc, 4, 4, 2);
    require(((int(*)(void *, const void *, u32, const void *, u32, const void *, const u8 *,
                     void **))VT(device)[27])(device, heap_def, 0, res_desc,
                                              D3D12_RESOURCE_STATE_COPY_DEST, 0,
                                              IID_ID3D12Resource, &tex) == S_OK,
            28);
    set_buffer_desc(res_desc, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    require(((int(*)(void *, const void *, u32, const void *, u32, const void *, const u8 *,
                     void **))VT(device)[27])(device, heap_def, 0, res_desc,
                                              D3D12_RESOURCE_STATE_COMMON, 0,
                                              IID_ID3D12Resource, &uav_buf) == S_OK,
            29);

    void *up_ptr = 0;
    require(((int(*)(void *, u32, const void *, void **))VT(upload)[8])(upload, 0, 0, &up_ptr) ==
                S_OK,
            34);
    u64 up_gpu = ((u64(*)(void *))VT(upload)[11])(upload);
    u8 *up = (u8 *)up_ptr;
    zero_bytes(up, 4096);

    // Vertices at offset 0 (32 bytes each: float4 pos + float4 uv):
    // vertex 0 (unused slot for BaseVertexLocation=1), vertices 1..3 = fullscreen triangle
    float *v = (float *)(up + 0);
    // vertex 0: same triangle so BaseVertexLocation=0 works cleanly on Frame 2 too
    v[0] = -1.0f;  v[1] = 1.0f;  v[2] = 0.5f; v[3] = 1.0f;  v[4] = 0.25f; v[5] = 0.25f;
    v[8] = 3.0f;   v[9] = 1.0f;  v[10] = 0.5f; v[11] = 1.0f; v[12] = 0.25f; v[13] = 0.25f;
    v[16] = -1.0f; v[17] = -3.0f; v[18] = 0.5f; v[19] = 1.0f; v[20] = 0.25f; v[21] = 0.25f;
    // vertex 3 (for BaseVertexLocation=1 -> vertices 1, 2, 3!)
    v[24] = -1.0f; v[25] = 1.0f; v[26] = 0.5f; v[27] = 1.0f; v[28] = 0.25f; v[29] = 0.25f;

    // Index buffer at offset 256: [0, 1, 2]
    u16 *ib = (u16 *)(up + 256);
    ib[0] = 0;
    ib[1] = 1;
    ib[2] = 2;

    // CBV data at offset 512
    *(u32 *)(up + 512) = 0x12345678u;

    // Mip 0 (4x4) at offset 1024 with RowPitch=256 -> RGBA [240, 20, 40, 255]
    for (u32 y = 0; y < 4; y++) {
        for (u32 x = 0; x < 4; x++) {
            u8 *p = up + 1024 + y * 256 + x * 4;
            p[0] = 240;
            p[1] = 20;
            p[2] = 40;
            p[3] = 255;
        }
    }
    // Mip 1 (2x2) at offset 2048 with RowPitch=256 -> RGBA [20, 230, 60, 255]
    for (u32 y = 0; y < 2; y++) {
        for (u32 x = 0; x < 2; x++) {
            u8 *p = up + 2048 + y * 256 + x * 4;
            p[0] = 20;
            p[1] = 230;
            p[2] = 60;
            p[3] = 255;
        }
    }
    ((void(*)(void *, u32, const void *))VT(upload)[9])(upload, 0, 0);

    // Descriptors: [0]=CBV, [1]=SRV mip0, [2]=SRV mip1, [3]=UAV, sampler[0]=point clamp
    u8 cbv_desc[16];
    *(u64 *)(cbv_desc + 0) = up_gpu + 512;
    *(u32 *)(cbv_desc + 8) = 256;
    *(u32 *)(cbv_desc + 12) = 0;
    ((void(*)(void *, const void *, u64))VT(device)[17])(device, cbv_desc, srv_cpu);

    u8 srv_desc[40];
    zero_bytes(srv_desc, sizeof(srv_desc));
    *(u32 *)(srv_desc + 0) = DXGI_FORMAT_R8G8B8A8_UNORM;
    *(u32 *)(srv_desc + 4) = 4; // TEXTURE2D
    *(u32 *)(srv_desc + 16) = 0; // MostDetailedMip = 0
    *(u32 *)(srv_desc + 20) = 1; // MipLevels = 1
    ((void(*)(void *, void *, const void *, u64))VT(device)[18])(
        device, tex, srv_desc, srv_cpu + view_inc);
    *(u32 *)(srv_desc + 16) = 1; // MostDetailedMip = 1
    ((void(*)(void *, void *, const void *, u64))VT(device)[18])(
        device, tex, srv_desc, srv_cpu + view_inc * 2);

    u8 uav_desc[40];
    zero_bytes(uav_desc, sizeof(uav_desc));
    *(u32 *)(uav_desc + 4) = 1;  // BUFFER
    *(u32 *)(uav_desc + 16) = 16;
    *(u32 *)(uav_desc + 20) = 16;
    ((void(*)(void *, void *, void *, const void *, u64))VT(device)[19])(
        device, uav_buf, 0, uav_desc, srv_cpu + view_inc * 3);

    u8 samp_desc[52];
    zero_bytes(samp_desc, sizeof(samp_desc));
    *(u32 *)(samp_desc + 0) = 0; // POINT
    *(u32 *)(samp_desc + 4) = 3; // CLAMP
    *(u32 *)(samp_desc + 8) = 3;
    *(u32 *)(samp_desc + 12) = 3;
    ((void(*)(void *, const void *, u64))VT(device)[22])(device, samp_desc, samp_cpu);

    void *rs = create_rs_textured(device);
    void *rs_flat = create_rs_constants_only(device);

    // Frame 1: multi-list submission -> copy both mips -> indexed draw Mip0 -> Present (bb0, 4x4)
    u8 dst_loc[48], src_loc[48], bar[32];
    zero_bytes(dst_loc, sizeof(dst_loc));
    zero_bytes(src_loc, sizeof(src_loc));
    *(u64 *)(dst_loc + 0) = (u64)tex;
    *(u32 *)(dst_loc + 16) = 0;
    *(u64 *)(src_loc + 0) = (u64)upload;
    *(u32 *)(src_loc + 8) = 1;
    *(u64 *)(src_loc + 16) = 1024;
    *(u32 *)(src_loc + 24) = DXGI_FORMAT_R8G8B8A8_UNORM;
    *(u32 *)(src_loc + 28) = 4;
    *(u32 *)(src_loc + 32) = 4;
    *(u32 *)(src_loc + 36) = 1;
    *(u32 *)(src_loc + 40) = 256;
    ((void(*)(void *, const void *, u32, u32, u32, const void *, const void *))VT(list0)[16])(
        list0, dst_loc, 0, 0, 0, src_loc, 0);

    *(u32 *)(dst_loc + 16) = 1;
    *(u64 *)(src_loc + 16) = 2048;
    *(u32 *)(src_loc + 28) = 2;
    *(u32 *)(src_loc + 32) = 2;
    ((void(*)(void *, const void *, u32, u32, u32, const void *, const void *))VT(list0)[16])(
        list0, dst_loc, 0, 0, 0, src_loc, 0);

    set_transition_barrier(bar, tex, D3D12_RESOURCE_STATE_COPY_DEST,
                           D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
    ((void(*)(void *, u32, const void *))VT(list0)[26])(list0, 1, bar);
    set_transition_barrier(bar, bb0, D3D12_RESOURCE_STATE_PRESENT,
                           D3D12_RESOURCE_STATE_RENDER_TARGET);
    ((void(*)(void *, u32, const void *))VT(list0)[26])(list0, 1, bar);
    require(((int(*)(void *))VT(list0)[9])(list0) == S_OK, 35);

    require(((int(*)(void *, void *, void *))VT(list1)[10])(list1, alloc, 0) == S_OK, 36);
    void *heaps[2] = {srv_heap, samp_heap};
    ((void(*)(void *, u32, void **))VT(list1)[28])(list1, 2, heaps);
    ((void(*)(void *, void *))VT(list1)[30])(list1, rs);
    ((void(*)(void *, u32, u64))VT(list1)[32])(list1, 0, srv_gpu + view_inc);
    ((void(*)(void *, u32, u64))VT(list1)[32])(list1, 1, samp_gpu);
    u32 rc1[4] = {240, 20, 40, 255};
    ((void(*)(void *, u32, u32, const void *, u32))VT(list1)[36])(list1, 2, 4, rc1, 0);

    float vp[6] = {0.0f, 0.0f, 4.0f, 4.0f, 0.0f, 1.0f};
    ((void(*)(void *, u32, const void *))VT(list1)[21])(list1, 1, vp);
    u32 scissor[4] = {0, 0, 4, 4};
    ((void(*)(void *, u32, const void *))VT(list1)[22])(list1, 1, scissor);
    ((void(*)(void *, u32, const u64 *, int, u64))VT(list1)[46])(list1, 1, &rtv_cpu, 0, 0);
    ((void(*)(void *, u32))VT(list1)[20])(list1, D3D12_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

    u8 vbv[16], ibv[16];
    *(u64 *)(vbv + 0) = up_gpu;
    *(u32 *)(vbv + 8) = 128;
    *(u32 *)(vbv + 12) = 32;
    ((void(*)(void *, u32, u32, const void *))VT(list1)[44])(list1, 0, 1, vbv);

    *(u64 *)(ibv + 0) = up_gpu + 256;
    *(u32 *)(ibv + 8) = 6;
    *(u32 *)(ibv + 12) = DXGI_FORMAT_R16_UINT;
    ((void(*)(void *, const void *))VT(list1)[43])(list1, ibv);

    ((void(*)(void *, u32, u32, u32, i32, u32))VT(list1)[13])(list1, 3, 1, 0, 1, 0);
    set_uav_barrier(bar, uav_buf);
    ((void(*)(void *, u32, const void *))VT(list1)[26])(list1, 1, bar);
    set_transition_barrier(bar, bb0, D3D12_RESOURCE_STATE_RENDER_TARGET,
                           D3D12_RESOURCE_STATE_PRESENT);
    ((void(*)(void *, u32, const void *))VT(list1)[26])(list1, 1, bar);
    require(((int(*)(void *))VT(list1)[9])(list1) == S_OK, 37);

    void *lists[2] = {list0, list1};
    ((void(*)(void *, u32, void **))VT(queue)[10])(queue, 2, lists);
    wait_gpu(queue, fence, event, 1, 40);
    require(((int(*)(void *, u32, u32))VT(swapchain)[8])(swapchain, 1, 0) == S_OK, 44);
    require(((u32(*)(void *))VT(swapchain)[36])(swapchain) == 1, 45);

    // Frame 2: Mip 1 SRV -> indexed draw -> Present1 (bb1, 4x4)
    require(((int(*)(void *))VT(alloc)[8])(alloc) == S_OK, 46);
    require(((int(*)(void *, void *, void *))VT(list1)[10])(list1, alloc, 0) == S_OK, 47);
    set_transition_barrier(bar, bb1, D3D12_RESOURCE_STATE_PRESENT,
                           D3D12_RESOURCE_STATE_RENDER_TARGET);
    ((void(*)(void *, u32, const void *))VT(list1)[26])(list1, 1, bar);
    ((void(*)(void *, u32, void **))VT(list1)[28])(list1, 2, heaps);
    ((void(*)(void *, void *))VT(list1)[30])(list1, rs);
    ((void(*)(void *, u32, u64))VT(list1)[32])(list1, 0, srv_gpu + view_inc * 2);
    ((void(*)(void *, u32, u64))VT(list1)[32])(list1, 1, samp_gpu);
    ((void(*)(void *, u32, const void *))VT(list1)[21])(list1, 1, vp);
    u64 rtv1 = rtv_cpu + rtv_inc;
    ((void(*)(void *, u32, const u64 *, int, u64))VT(list1)[46])(list1, 1, &rtv1, 0, 0);
    ((void(*)(void *, u32, u32, const void *))VT(list1)[44])(list1, 0, 1, vbv);
    ((void(*)(void *, const void *))VT(list1)[43])(list1, ibv);
    ((void(*)(void *, u32, u32, u32, i32, u32))VT(list1)[13])(list1, 3, 1, 0, 0, 0);
    set_transition_barrier(bar, bb1, D3D12_RESOURCE_STATE_RENDER_TARGET,
                           D3D12_RESOURCE_STATE_PRESENT);
    ((void(*)(void *, u32, const void *))VT(list1)[26])(list1, 1, bar);
    require(((int(*)(void *))VT(list1)[9])(list1) == S_OK, 48);

    ((void(*)(void *, u32, void **))VT(queue)[10])(queue, 1, &list1);
    wait_gpu(queue, fence, event, 2, 50);
    u64 present_params[4] = {0, 0, 0, 0};
    require(((int(*)(void *, u32, u32, const void *))VT(swapchain)[22])(
                swapchain, 1, 0, present_params) == S_OK,
            54);
    require(((u32(*)(void *))VT(swapchain)[36])(swapchain) == 0, 55);

    // ResizeBuffers to 8x8 -> reset command lists + allocator & release back-buffer refs first!
    require(((int(*)(void *))VT(alloc)[8])(alloc) == S_OK, 56);
    require(((int(*)(void *, void *, void *))VT(list0)[10])(list0, alloc, 0) == S_OK, 56);
    require(((int(*)(void *))VT(list0)[9])(list0) == S_OK, 56);
    require(((int(*)(void *, void *, void *))VT(list1)[10])(list1, alloc, 0) == S_OK, 56);
    com_release(bb0);
    com_release(bb1);
    bb0 = 0;
    bb1 = 0;
    require(((int(*)(void *, u32, u32, u32, u32, u32))VT(swapchain)[13])(
                swapchain, 2, 8, 8, DXGI_FORMAT_R8G8B8A8_UNORM, 0) == S_OK,
            56);
    require(((u32(*)(void *))VT(swapchain)[36])(swapchain) == 0, 57);
    require(((int(*)(void *, u32, const u8 *, void **))VT(swapchain)[9])(
                swapchain, 0, IID_ID3D12Resource, &bb0) == S_OK,
            58);
    require(((int(*)(void *, u32, const u8 *, void **))VT(swapchain)[9])(
                swapchain, 1, IID_ID3D12Resource, &bb1) == S_OK,
            59);
    ((void(*)(void *, void *, const void *, u64))VT(device)[20])(device, bb0, 0, rtv_cpu);
    ((void(*)(void *, void *, const void *, u64))VT(device)[20])(
        device, bb1, 0, rtv_cpu + rtv_inc);

    // Frame 3: Queue::Wait(fence, 2) + root constants + instanced draw (8x8) -> Present
    require(((int(*)(void *, void *, u64))VT(queue)[15])(queue, fence, 2) == S_OK, 60);
    set_transition_barrier(bar, bb0, D3D12_RESOURCE_STATE_PRESENT,
                           D3D12_RESOURCE_STATE_RENDER_TARGET);
    ((void(*)(void *, u32, const void *))VT(list1)[26])(list1, 1, bar);
    ((void(*)(void *, void *))VT(list1)[30])(list1, rs_flat);
    float rc3[4] = {0.25f, 0.5f, 1.0f, 1.0f};
    ((void(*)(void *, u32, u32, const void *, u32))VT(list1)[36])(list1, 0, 4, rc3, 0);
    float vp8[6] = {0.0f, 0.0f, 8.0f, 8.0f, 0.0f, 1.0f};
    ((void(*)(void *, u32, const void *))VT(list1)[21])(list1, 1, vp8);
    ((void(*)(void *, u32, const u64 *, int, u64))VT(list1)[46])(list1, 1, &rtv_cpu, 0, 0);
    ((void(*)(void *, u32, u32, const void *))VT(list1)[44])(list1, 0, 1, vbv);
    ((void(*)(void *, u32, u32, u32, u32))VT(list1)[12])(list1, 3, 2, 0, 0);
    set_transition_barrier(bar, bb0, D3D12_RESOURCE_STATE_RENDER_TARGET,
                           D3D12_RESOURCE_STATE_PRESENT);
    ((void(*)(void *, u32, const void *))VT(list1)[26])(list1, 1, bar);
    require(((int(*)(void *))VT(list1)[9])(list1) == S_OK, 63);

    ((void(*)(void *, u32, void **))VT(queue)[10])(queue, 1, &list1);
    wait_gpu(queue, fence, event, 3, 64);
    require(((int(*)(void *, u32, u32))VT(swapchain)[8])(swapchain, 1, 0) == S_OK, 68);
    u32 presents = 0;
    require(((int(*)(void *, u32 *))VT(swapchain)[17])(swapchain, &presents) == S_OK, 69);
    require(presents == 3, 70);

    // Clean COM and window shutdown
    com_release(list1);
    com_release(list0);
    com_release(alloc);
    com_release(bb1);
    com_release(bb0);
    com_release(swapchain);
    com_release(rs_flat);
    com_release(rs);
    com_release(samp_heap);
    com_release(srv_heap);
    com_release(rtv_heap);
    com_release(uav_buf);
    com_release(tex);
    com_release(upload);
    com_release(fence);
    com_release(queue);
    com_release(device);
    com_release(adapter);
    com_release(factory);
    require(CloseHandle(event) != 0, 71);
    require(DestroyWindow(hwnd) != 0, 72);
    require(UnregisterClassA(class_name, 0) != 0, 73);
#ifdef SYNTHETIC_RUNTIME_LIFECYCLE
    XGameRuntimeUninitialize();
#endif
    ExitProcess(0);
}
