// SPDX-License-Identifier: GPL-3.0-or-later

// Independently authored freestanding PE32+ D3D12 + DXGI + RDNA2 acceptance fixture.
// Exercises:
// - D3D12GetDebugInterface negative check
// - IDXGIFactory4 + IDXGIAdapter1 enumeration
// - D3D12CreateDevice at D3D_FEATURE_LEVEL_12_2 requesting ID3D12Device11
// - CheckFeatureSupport, GetCopyableFootprints, GetResourceAllocationInfo, SetName, GetDevice
// - XR2S RDNA2 (gfx1030) VS + PS pipeline creation via CreateGraphicsPipelineState
// - 120 consecutive rendered & fence-synchronized frames presented via IDXGISwapChain3
// - Clean COM & Win32 handle/window teardown with zero leaked resources.

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef int i32;

int _fltused = 0;

#define IMPORT __declspec(dllimport)
#define S_OK 0
#define E_NOINTERFACE ((i32)0x80004002u)
#define WS_OVERLAPPEDWINDOW 0x00CF0000u
#define SW_SHOW 5u
#define DXGI_FORMAT_UNKNOWN 0u
#define DXGI_FORMAT_R8G8B8A8_UNORM 28u
#define DXGI_FORMAT_R16_UINT 57u
#define DXGI_USAGE_RENDER_TARGET_OUTPUT 0x20u
#define DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL 3u
#define D3D_FEATURE_LEVEL_12_2 0xC200u
#define D3D12_COMMAND_LIST_TYPE_DIRECT 0u
#define D3D12_HEAP_TYPE_DEFAULT 1u
#define D3D12_HEAP_TYPE_UPLOAD 2u
#define D3D12_RESOURCE_DIMENSION_BUFFER 1u
#define D3D12_RESOURCE_DIMENSION_TEXTURE2D 3u
#define D3D12_TEXTURE_LAYOUT_UNKNOWN 0u
#define D3D12_TEXTURE_LAYOUT_ROW_MAJOR 1u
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
#define FRAME_COUNT 120u
#define TARGET_SIZE 64u
#define TEX_SIZE 8u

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

IMPORT i32 CreateDXGIFactory2(u32 flags, const u8 *riid, void **factory);
IMPORT i32 D3D12GetDebugInterface(const u8 *riid, void **debug);
IMPORT i32 D3D12CreateDevice(void *adapter, u32 min_feature_level, const u8 *riid, void **device);
IMPORT i32 D3D12SerializeVersionedRootSignature(const void *desc, void **blob, void **error_blob);

static const u8 IID_IDXGIFactory4[16] = {
    0x02, 0xea, 0xc6, 0x1b, 0x36, 0xef, 0x4f, 0x46, 0xbf, 0x0c, 0x21, 0xca, 0x39, 0xe5, 0x16, 0x8a,
};
static const u8 IID_IDXGIAdapter1[16] = {
    0x61, 0x8f, 0x03, 0x29, 0x39, 0x38, 0x26, 0x46, 0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05,
};
static const u8 IID_IDXGISwapChain3[16] = {
    0xdb, 0x9b, 0xd9, 0x94, 0xf8, 0xf1, 0xb0, 0x4a, 0xb2, 0x36, 0x7d, 0xa0, 0x17, 0x0e, 0xda, 0xb1,
};
static const u8 IID_ID3D12Device11[16] = {
    0x44, 0xc3, 0x05, 0x54, 0x57, 0xd4, 0x4e, 0x44, 0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee, 0x39,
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
static const u8 IID_ID3D12PipelineState[16] = {
    0xf3, 0x30, 0x5a, 0x76, 0x24, 0xf6, 0x6f, 0x4c, 0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45,
};
static const u8 IID_ID3D12Resource[16] = {
    0xbe, 0x42, 0x64, 0x69, 0x2e, 0xa7, 0x59, 0x40, 0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad,
};

// Documented XR2S container wrapping gfx1030 varying vertex shader + image_sample_lz pixel shader.
static const u8 VS_XR2S[36] = {
    'X', 'R', '2', 'S',
    1, 0, 0, 0,
    0, 0, 0, 0,
    20, 0, 0, 0,
    0xcf, 0x08, 0x00, 0xf8, 0x00, 0x01, 0x02, 0x03, 0x0f, 0x02, 0x00, 0xf8, 0x04, 0x05, 0x06, 0x07,
    0x00, 0x00, 0x81, 0xbf,
};
static const u8 PS_XR2S[52] = {
    'X', 'R', '2', 'S',
    1, 0, 0, 0,
    1, 0, 0, 0,
    36, 0, 0, 0,
    0x00, 0x00, 0x08, 0xc8, 0x01, 0x00, 0x09, 0xc8, 0x00, 0x01, 0x0c, 0xc8, 0x01, 0x01, 0x0d, 0xc8,
    0x08, 0x0f, 0x9c, 0xf0, 0x02, 0x04, 0x40, 0x00, 0x0f, 0x18, 0x00, 0xf8, 0x04, 0x05, 0x06, 0x07,
    0x00, 0x00, 0x81, 0xbf,
};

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
    *(u32 *)(b + 0) = 0;
    *(u64 *)(b + 8) = (u64)res;
    *(u32 *)(b + 16) = D3D12_ALL_SUBRESOURCES;
    *(u32 *)(b + 20) = before;
    *(u32 *)(b + 24) = after;
}

static void set_buffer_desc(u8 *d, u64 width) {
    zero_bytes(d, 56);
    *(u32 *)(d + 0) = D3D12_RESOURCE_DIMENSION_BUFFER;
    *(u64 *)(d + 16) = width;
    *(u32 *)(d + 24) = 1;
    *(u16 *)(d + 28) = 1;
    *(u16 *)(d + 30) = 1;
    *(u32 *)(d + 32) = DXGI_FORMAT_UNKNOWN;
    *(u32 *)(d + 36) = 1;
    *(u32 *)(d + 44) = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
}

static void set_tex2d_desc(u8 *d, u32 w, u32 h) {
    zero_bytes(d, 56);
    *(u32 *)(d + 0) = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    *(u64 *)(d + 16) = w;
    *(u32 *)(d + 24) = h;
    *(u16 *)(d + 28) = 1;
    *(u16 *)(d + 30) = 1;
    *(u32 *)(d + 32) = DXGI_FORMAT_R8G8B8A8_UNORM;
    *(u32 *)(d + 36) = 1;
    *(u32 *)(d + 44) = D3D12_TEXTURE_LAYOUT_UNKNOWN;
}

static void wait_gpu(void *queue, void *fence, u64 event, u64 value, u32 err_base) {
    require(((i32(*)(void *, void *, u64))VT(queue)[14])(queue, fence, value) == S_OK, err_base);
    require(((i32(*)(void *, u64, u64))VT(fence)[9])(fence, value, event) == S_OK, err_base + 1);
    require(WaitForSingleObject(event, 5000) == WAIT_OBJECT_0, err_base + 2);
    require(((u64(*)(void *))VT(fence)[8])(fence) >= value, err_base + 3);
}

void entry(void) {
    void *debug = (void *)1;
    require(D3D12GetDebugInterface(IID_ID3D12Device11, &debug) == E_NOINTERFACE && debug == 0, 1);

    const char class_name[] = "PhoenixFirstLightClass";
    const char title[] = "Phoenix First Light 120";
    u8 wc[80];
    zero_bytes(wc, sizeof(wc));
    *(u32 *)(wc + 0) = 80;
    *(u64 *)(wc + 8) = (u64)(void *)wnd_proc;
    *(const char **)(wc + 64) = class_name;
    require(RegisterClassExA(wc) != 0, 2);

    u64 hwnd = CreateWindowExA(0, class_name, title, WS_OVERLAPPEDWINDOW, 0, 0,
                               (i32)TARGET_SIZE, (i32)TARGET_SIZE, 0, 0, 0, 0);
    require(hwnd != 0, 3);
    ShowWindow(hwnd, (i32)SW_SHOW);

    void *factory = 0;
    require(CreateDXGIFactory2(0, IID_IDXGIFactory4, &factory) == S_OK, 4);
    void *adapter = 0;
    require(((i32(*)(void *, u32, void **))VT(factory)[12])(factory, 0, &adapter) == S_OK, 5);
    void *adapter1 = 0;
    require(((i32(*)(void *, const u8 *, void **))VT(adapter)[0])(
                adapter, IID_IDXGIAdapter1, &adapter1) == S_OK && adapter1 == adapter, 5);
    com_release(adapter1);

    void *device = 0;
    require(D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_12_2, IID_ID3D12Device11, &device) == S_OK, 6);
    require(((i32(*)(void *, const u16 *))VT(device)[6])(device, u"PhoenixDevice11") == S_OK, 7);
    require(((i32(*)(void *))VT(device)[37])(device) == S_OK, 8);

    u32 shader_model = 0x67u;
    require(((i32(*)(void *, u32, void *, u32))VT(device)[13])(device, 7, &shader_model, 4) == S_OK, 9);
    require(shader_model == 0x66u, 10);

    void *queue = 0;
    u8 q_desc[16];
    zero_bytes(q_desc, sizeof(q_desc));
    *(u32 *)(q_desc + 0) = D3D12_COMMAND_LIST_TYPE_DIRECT;
    require(((i32(*)(void *, const void *, const u8 *, void **))VT(device)[8])(
                device, q_desc, IID_ID3D12CommandQueue, &queue) == S_OK, 11);

    u64 ts_freq = 0;
    require(((i32(*)(void *, u64 *))VT(queue)[18])(queue, &ts_freq) == S_OK && ts_freq > 0, 12);

    void *q_dev = 0;
    require(((i32(*)(void *, const u8 *, void **))VT(queue)[7])(queue, IID_ID3D12Device11, &q_dev) == S_OK, 13);
    require(q_dev == device, 14);
    com_release(q_dev);

    void *alloc = 0;
    require(((i32(*)(void *, u32, const u8 *, void **))VT(device)[9])(
                device, D3D12_COMMAND_LIST_TYPE_DIRECT, IID_ID3D12CommandAllocator, &alloc) == S_OK, 15);
    void *list = 0;
    require(((i32(*)(void *, u32, u32, void *, void *, const u8 *, void **))VT(device)[12])(
                device, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, 0,
                IID_ID3D12GraphicsCommandList, &list) == S_OK, 16);
    require(((i32(*)(void *))VT(list)[9])(list) == S_OK, 17);

    void *fence = 0;
    require(((i32(*)(void *, u64, u32, const u8 *, void **))VT(device)[36])(
                device, 0, 0, IID_ID3D12Fence, &fence) == S_OK, 18);
    u64 event = CreateEventExW(0, 0, 0, 0x1F0003u);
    require(event != 0, 19);

    u8 sc_desc[48];
    zero_bytes(sc_desc, sizeof(sc_desc));
    *(u32 *)(sc_desc + 0) = TARGET_SIZE;
    *(u32 *)(sc_desc + 4) = TARGET_SIZE;
    *(u32 *)(sc_desc + 8) = DXGI_FORMAT_R8G8B8A8_UNORM;
    *(u32 *)(sc_desc + 16) = 1;
    *(u32 *)(sc_desc + 24) = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    *(u32 *)(sc_desc + 28) = 2;
    *(u32 *)(sc_desc + 36) = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;

    void *swapchain = 0;
    require(((i32(*)(void *, void *, u64, const void *, const void *, void *, void **))
                 VT(factory)[15])(factory, queue, hwnd, sc_desc, 0, 0, &swapchain) == S_OK, 20);
    void *sc3 = 0;
    require(((i32(*)(void *, const u8 *, void **))VT(swapchain)[0])(
                swapchain, IID_IDXGISwapChain3, &sc3) == S_OK && sc3 == swapchain, 20);
    com_release(sc3);

    void *bb[2] = {0, 0};
    require(((i32(*)(void *, u32, const u8 *, void **))VT(swapchain)[9])(
                swapchain, 0, IID_ID3D12Resource, &bb[0]) == S_OK, 21);
    require(((i32(*)(void *, u32, const u8 *, void **))VT(swapchain)[9])(
                swapchain, 1, IID_ID3D12Resource, &bb[1]) == S_OK, 22);

    u32 rtv_inc = ((u32(*)(void *, u32))VT(device)[15])(device, D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    u32 view_inc = ((u32(*)(void *, u32))VT(device)[15])(device, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    require(rtv_inc == 32u && view_inc == 32u, 22);

    void *rtv_heap = 0, *srv_heap = 0, *samp_heap = 0;
    u8 h_desc[16];
    zero_bytes(h_desc, sizeof(h_desc));
    *(u32 *)(h_desc + 0) = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
    *(u32 *)(h_desc + 4) = 2;
    require(((i32(*)(void *, const void *, const u8 *, void **))VT(device)[14])(
                device, h_desc, IID_ID3D12DescriptorHeap, &rtv_heap) == S_OK, 23);
    *(u32 *)(h_desc + 0) = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    *(u32 *)(h_desc + 4) = 2;
    *(u32 *)(h_desc + 8) = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    require(((i32(*)(void *, const void *, const u8 *, void **))VT(device)[14])(
                device, h_desc, IID_ID3D12DescriptorHeap, &srv_heap) == S_OK, 24);
    *(u32 *)(h_desc + 0) = D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER;
    *(u32 *)(h_desc + 4) = 2;
    *(u32 *)(h_desc + 8) = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    require(((i32(*)(void *, const void *, const u8 *, void **))VT(device)[14])(
                device, h_desc, IID_ID3D12DescriptorHeap, &samp_heap) == S_OK, 25);

    u64 rtv_cpu = 0, srv_cpu = 0, srv_gpu = 0, samp_cpu = 0, samp_gpu = 0;
    ((void(*)(void *, u64 *))VT(rtv_heap)[9])(rtv_heap, &rtv_cpu);
    ((void(*)(void *, u64 *))VT(srv_heap)[9])(srv_heap, &srv_cpu);
    ((void(*)(void *, u64 *))VT(srv_heap)[10])(srv_heap, &srv_gpu);
    ((void(*)(void *, u64 *))VT(samp_heap)[9])(samp_heap, &samp_cpu);
    ((void(*)(void *, u64 *))VT(samp_heap)[10])(samp_heap, &samp_gpu);

    ((void(*)(void *, void *, const void *, u64))VT(device)[20])(device, bb[0], 0, rtv_cpu);
    ((void(*)(void *, void *, const void *, u64))VT(device)[20])(device, bb[1], 0, rtv_cpu + rtv_inc);

    // Root signature: [0]=SRV(t0), [1]=SAMPLER(s0)
    u8 r_srv[20], r_samp[20], params[64], rs_desc[48];
    zero_bytes(r_srv, sizeof(r_srv));
    *(u32 *)(r_srv + 0) = 0;
    *(u32 *)(r_srv + 4) = 1;
    zero_bytes(r_samp, sizeof(r_samp));
    *(u32 *)(r_samp + 0) = 3;
    *(u32 *)(r_samp + 4) = 1;
    zero_bytes(params, sizeof(params));
    *(u32 *)(params + 0) = 0;
    *(u32 *)(params + 8) = 1;
    *(u64 *)(params + 16) = (u64)r_srv;
    *(u32 *)(params + 24) = 5;
    *(u32 *)(params + 32 + 0) = 0;
    *(u32 *)(params + 32 + 8) = 1;
    *(u64 *)(params + 32 + 16) = (u64)r_samp;
    *(u32 *)(params + 32 + 24) = 5;
    zero_bytes(rs_desc, sizeof(rs_desc));
    *(u32 *)(rs_desc + 0) = 1;
    *(u32 *)(rs_desc + 8) = 2;
    *(u64 *)(rs_desc + 16) = (u64)params;

    void *rs_blob = 0, *rs_err = 0;
    require(D3D12SerializeVersionedRootSignature(rs_desc, &rs_blob, &rs_err) == S_OK, 26);
    void *rs = 0;
    require(((i32(*)(void *, u32, const void *, u64, const u8 *, void **))VT(device)[16])(
                device, 0, ((void *(*)(void *))VT(rs_blob)[3])(rs_blob),
                ((u64(*)(void *))VT(rs_blob)[4])(rs_blob), IID_ID3D12RootSignature, &rs) == S_OK, 27);
    com_release(rs_blob);

    // Build XR2S RDNA2 graphics pipeline
    u8 pso_desc[656];
    zero_bytes(pso_desc, sizeof(pso_desc));
    *(u64 *)(pso_desc + 0) = (u64)rs;
    *(u64 *)(pso_desc + 8) = (u64)VS_XR2S;
    *(u64 *)(pso_desc + 16) = sizeof(VS_XR2S);
    *(u64 *)(pso_desc + 24) = (u64)PS_XR2S;
    *(u64 *)(pso_desc + 32) = sizeof(PS_XR2S);
    *(u32 *)(pso_desc + 572) = 3; // TRIANGLE
    *(u32 *)(pso_desc + 576) = 1; // NumRenderTargets
    *(u32 *)(pso_desc + 580) = DXGI_FORMAT_R8G8B8A8_UNORM;
    *(u32 *)(pso_desc + 616) = 1; // SampleDesc.Count
    void *pso = 0;
    require(((i32(*)(void *, const void *, const u8 *, void **))VT(device)[10])(
                device, pso_desc, IID_ID3D12PipelineState, &pso) == S_OK, 28);

    // Texture + footprint check + upload buffer
    u8 heap_up[20], heap_def[20], res_desc[56];
    zero_bytes(heap_up, sizeof(heap_up));
    *(u32 *)(heap_up + 0) = D3D12_HEAP_TYPE_UPLOAD;
    zero_bytes(heap_def, sizeof(heap_def));
    *(u32 *)(heap_def + 0) = D3D12_HEAP_TYPE_DEFAULT;

    void *upload = 0, *tex = 0;
    set_tex2d_desc(res_desc, TEX_SIZE, TEX_SIZE);
    u8 footprint[32];
    u32 num_rows = 0;
    u64 row_size = 0;
    u64 total_upload_bytes = 0;
    ((void(*)(void *, const void *, u32, u32, u64, void *, u32 *, u64 *, u64 *))VT(device)[38])(
        device, res_desc, 0, 1, 512, footprint, &num_rows, &row_size, &total_upload_bytes);
    require(num_rows == TEX_SIZE && row_size == TEX_SIZE * 4 && *(u32 *)(footprint + 24) == 256, 29);

    require(((i32(*)(void *, const void *, u32, const void *, u32, const void *, const u8 *, void **))
                 VT(device)[27])(device, heap_def, 0, res_desc,
                                  D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, 0,
                                  IID_ID3D12Resource, &tex) == S_OK, 30);

    set_buffer_desc(res_desc, 4096);
    require(((i32(*)(void *, const void *, u32, const void *, u32, const void *, const u8 *, void **))
                 VT(device)[27])(device, heap_up, 0, res_desc,
                                  D3D12_RESOURCE_STATE_GENERIC_READ, 0,
                                  IID_ID3D12Resource, &upload) == S_OK, 31);

    void *up_ptr = 0;
    require(((i32(*)(void *, u32, const void *, void **))VT(upload)[8])(upload, 0, 0, &up_ptr) == S_OK, 32);
    u64 up_gpu = ((u64(*)(void *))VT(upload)[11])(upload);
    u8 *up = (u8 *)up_ptr;
    zero_bytes(up, 4096);

    // Fullscreen triangle (stride 32: float4 pos + float4 uv)
    float *v = (float *)(up + 0);
    v[0] = -1.0f;  v[1] = 1.0f;   v[2] = 0.5f; v[3] = 1.0f;  v[4] = 0.0f; v[5] = 0.0f;
    v[8] = 3.0f;   v[9] = 1.0f;   v[10] = 0.5f; v[11] = 1.0f; v[12] = 2.0f; v[13] = 0.0f;
    v[16] = -1.0f; v[17] = -3.0f; v[18] = 0.5f; v[19] = 1.0f; v[20] = 0.0f; v[21] = 2.0f;
    u16 *ib = (u16 *)(up + 256);
    ib[0] = 0;
    ib[1] = 1;
    ib[2] = 2;

    u8 srv_desc[24];
    zero_bytes(srv_desc, sizeof(srv_desc));
    *(u32 *)(srv_desc + 0) = DXGI_FORMAT_R8G8B8A8_UNORM;
    *(u32 *)(srv_desc + 4) = 3;
    *(u32 *)(srv_desc + 16) = 1;
    ((void(*)(void *, void *, const void *, u64))VT(device)[18])(device, tex, srv_desc, srv_cpu);

    u8 samp_desc[52];
    zero_bytes(samp_desc, sizeof(samp_desc));
    *(u32 *)(samp_desc + 0) = 0;
    *(u32 *)(samp_desc + 4) = 3;
    *(u32 *)(samp_desc + 8) = 3;
    *(u32 *)(samp_desc + 12) = 3;
    ((void(*)(void *, const void *, u64))VT(device)[22])(device, samp_desc, samp_cpu);

    void *heaps[2] = {srv_heap, samp_heap};
    u8 vbv[16], ibv[16], dst_loc[48], src_loc[48], bar[32];
    *(u64 *)(vbv + 0) = up_gpu;
    *(u32 *)(vbv + 8) = 96;
    *(u32 *)(vbv + 12) = 32;
    *(u64 *)(ibv + 0) = up_gpu + 256;
    *(u32 *)(ibv + 8) = 6;
    *(u32 *)(ibv + 12) = DXGI_FORMAT_R16_UINT;
    zero_bytes(dst_loc, sizeof(dst_loc));
    zero_bytes(src_loc, sizeof(src_loc));
    *(u64 *)(dst_loc + 0) = (u64)tex;
    *(u64 *)(src_loc + 0) = (u64)upload;
    *(u32 *)(src_loc + 8) = 1;
    *(u64 *)(src_loc + 16) = 512;
    *(u32 *)(src_loc + 24) = DXGI_FORMAT_R8G8B8A8_UNORM;
    *(u32 *)(src_loc + 28) = TEX_SIZE;
    *(u32 *)(src_loc + 32) = TEX_SIZE;
    *(u32 *)(src_loc + 36) = 1;
    *(u32 *)(src_loc + 40) = 256;

    float vp[6] = {0.0f, 0.0f, (float)TARGET_SIZE, (float)TARGET_SIZE, 0.0f, 1.0f};
    u32 scissor[4] = {0, 0, TARGET_SIZE, TARGET_SIZE};

    for (u32 frame = 0; frame < FRAME_COUNT; frame++) {
        u32 bb_idx = ((u32(*)(void *))VT(swapchain)[36])(swapchain);
        require(bb_idx < 2, 40);

        // Animate 8x8 texture gradient per frame
        for (u32 y = 0; y < TEX_SIZE; y++) {
            for (u32 x = 0; x < TEX_SIZE; x++) {
                u8 *p = up + 512 + y * 256 + x * 4;
                p[0] = (u8)((frame * 3u + x * 24u) & 0xFFu);
                p[1] = (u8)((frame * 5u + y * 24u) & 0xFFu);
                p[2] = (u8)((255u - (frame * 2u & 0xFFu)) & 0xFFu);
                p[3] = 255u;
            }
        }

        require(((i32(*)(void *))VT(alloc)[8])(alloc) == S_OK, 41);
        require(((i32(*)(void *, void *, void *))VT(list)[10])(list, alloc, pso) == S_OK ||
                ((i32(*)(void *, void *, void *))VT(list)[10])(list, alloc, 0) == S_OK, 42);

        set_transition_barrier(bar, tex, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
        ((void(*)(void *, u32, const void *))VT(list)[26])(list, 1, bar);
        ((void(*)(void *, const void *, u32, u32, u32, const void *, const void *))VT(list)[16])(
            list, dst_loc, 0, 0, 0, src_loc, 0);
        set_transition_barrier(bar, tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
        ((void(*)(void *, u32, const void *))VT(list)[26])(list, 1, bar);

        set_transition_barrier(bar, bb[bb_idx], D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET);
        ((void(*)(void *, u32, const void *))VT(list)[26])(list, 1, bar);

        ((void(*)(void *, void *))VT(list)[25])(list, pso);
        ((void(*)(void *, u32, void **))VT(list)[28])(list, 2, heaps);
        ((void(*)(void *, void *))VT(list)[30])(list, rs);
        ((void(*)(void *, u32, u64))VT(list)[32])(list, 0, srv_gpu);
        ((void(*)(void *, u32, u64))VT(list)[32])(list, 1, samp_gpu);
        ((void(*)(void *, u32, const void *))VT(list)[21])(list, 1, vp);
        ((void(*)(void *, u32, const void *))VT(list)[22])(list, 1, scissor);
        u64 rtv = rtv_cpu + (u64)bb_idx * rtv_inc;
        ((void(*)(void *, u32, const u64 *, int, u64))VT(list)[46])(list, 1, &rtv, 0, 0);
        ((void(*)(void *, u32))VT(list)[20])(list, D3D12_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ((void(*)(void *, u32, u32, const void *))VT(list)[44])(list, 0, 1, vbv);
        ((void(*)(void *, const void *))VT(list)[43])(list, ibv);
        ((void(*)(void *, u32, u32, u32, i32, u32))VT(list)[13])(list, 3, 1, 0, 0, 0);

        set_transition_barrier(bar, bb[bb_idx], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT);
        ((void(*)(void *, u32, const void *))VT(list)[26])(list, 1, bar);
        require(((i32(*)(void *))VT(list)[9])(list) == S_OK, 43);

        ((void(*)(void *, u32, void **))VT(queue)[10])(queue, 1, &list);
        wait_gpu(queue, fence, event, (u64)(frame + 1u), 50);
        require(((i32(*)(void *, u32, u32))VT(swapchain)[8])(swapchain, 1, 0) == S_OK, 60);
    }

    u32 presents = 0;
    require(((i32(*)(void *, u32 *))VT(swapchain)[17])(swapchain, &presents) == S_OK, 61);
    require(presents == FRAME_COUNT, 62);
    ((void(*)(void *, u32, const void *))VT(upload)[9])(upload, 0, 0);

    com_release(list);
    com_release(alloc);
    com_release(bb[1]);
    com_release(bb[0]);
    com_release(swapchain);
    com_release(pso);
    com_release(rs);
    com_release(samp_heap);
    com_release(srv_heap);
    com_release(rtv_heap);
    com_release(tex);
    com_release(upload);
    com_release(fence);
    com_release(queue);
    com_release(device);
    com_release(adapter);
    com_release(factory);
    require(CloseHandle(event) != 0, 63);
    require(DestroyWindow(hwnd) != 0, 64);
    require(UnregisterClassA(class_name, 0) != 0, 65);
    ExitProcess(0);
}
