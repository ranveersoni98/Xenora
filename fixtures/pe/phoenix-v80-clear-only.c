// SPDX-License-Identifier: GPL-3.0-or-later
// Original public D3D12/DXGI clear-only guest. No shader or draw is issued.
// The 4x4 swapchain image is cleared to opaque red before Present.
// Based on the independently authored phoenix-first-light-120 fixture.
typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef int i32;
int _fltused = 0;
#define IMPORT __declspec(dllimport)
#define VT(obj) (*(void ***)(obj))
#define S_OK 0
IMPORT u64 CreateEventExW(void *, const u16 *, u32, u32);
IMPORT u32 WaitForSingleObject(u64, u32);
IMPORT int CloseHandle(u64);
IMPORT __declspec(noreturn) void ExitProcess(u32);
IMPORT u16 RegisterClassExA(const void *);
IMPORT u64 CreateWindowExA(u32, const char *, const char *, u32, i32, i32, i32, i32, u64, u64, u64, void *);
IMPORT int DestroyWindow(u64);
IMPORT int UnregisterClassA(const char *, u64);
IMPORT u64 DefWindowProcA(u64, u32, u64, u64);
IMPORT i32 CreateDXGIFactory2(u32, const u8 *, void **);
IMPORT i32 D3D12CreateDevice(void *, u32, const u8 *, void **);
static const u8 IID_IDXGIFactory4[16] = {
    0x02, 0xea, 0xc6, 0x1b, 0x36, 0xef, 0x4f, 0x46, 0xbf, 0x0c, 0x21, 0xca, 0x39, 0xe5, 0x16, 0x8a,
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

static const u8 IID_ID3D12Resource[16] = {
    0xbe, 0x42, 0x64, 0x69, 0x2e, 0xa7, 0x59, 0x40, 0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad,
};
static void zero_bytes(void *dst, u32 n) {
    volatile u8 *p = (volatile u8 *)dst;
    while (n--) *p++ = 0;
}
static void require(int ok, u32 code) { if (!ok) ExitProcess(code); }
static void release(void *p) { (void)((u32(*)(void *))VT(p)[2])(p); }
static u64 wnd_proc(u64 hwnd, u32 msg, u64 wp, u64 lp) {
    return DefWindowProcA(hwnd, msg, wp, lp);
}
static void barrier(u8 *b, void *resource, u32 before, u32 after) {
    zero_bytes(b, 32);
    *(u64 *)(b + 8) = (u64)resource;
    *(u32 *)(b + 16) = 0xffffffffu;
    *(u32 *)(b + 20) = before;
    *(u32 *)(b + 24) = after;
}
void entry(void) {
    const char cls[] = "XenoraV80Clear";
    u8 wc[80];
    zero_bytes(wc, sizeof(wc));
    *(u32 *)(wc + 0) = 80;
    *(u64 *)(wc + 8) = (u64)(void *)wnd_proc;
    *(const char **)(wc + 64) = cls;
    require(RegisterClassExA(wc) != 0, 1);
    u64 hwnd = CreateWindowExA(0, cls, "Xenora V80 Clear", 0x00cf0000u,
                               0, 0, 4, 4, 0, 0, 0, 0);
    require(hwnd != 0, 2);
    void *factory = 0, *device = 0, *queue = 0, *alloc = 0, *list = 0, *fence = 0;
    require(CreateDXGIFactory2(0, IID_IDXGIFactory4, &factory) == S_OK, 3);
    require(D3D12CreateDevice(0, 0xc200u, IID_ID3D12Device11, &device) == S_OK, 4);
    u8 q_desc[16]; zero_bytes(q_desc, sizeof(q_desc));
    require(((i32(*)(void *, const void *, const u8 *, void **))VT(device)[8])(
                device, q_desc, IID_ID3D12CommandQueue, &queue) == S_OK, 5);
    require(((i32(*)(void *, u32, const u8 *, void **))VT(device)[9])(
                device, 0, IID_ID3D12CommandAllocator, &alloc) == S_OK, 6);
    require(((i32(*)(void *, u32, u32, void *, void *, const u8 *, void **))VT(device)[12])(
                device, 0, 0, alloc, 0, IID_ID3D12GraphicsCommandList, &list) == S_OK, 7);
    require(((i32(*)(void *, u64, u32, const u8 *, void **))VT(device)[36])(
                device, 0, 0, IID_ID3D12Fence, &fence) == S_OK, 8);
    u64 event = CreateEventExW(0, 0, 0, 0x1f0003u);
    require(event != 0, 9);
    u8 sc_desc[48]; zero_bytes(sc_desc, sizeof(sc_desc));
    *(u32 *)(sc_desc + 0) = 4;
    *(u32 *)(sc_desc + 4) = 4;
    *(u32 *)(sc_desc + 8) = 28;  // R8G8B8A8_UNORM
    *(u32 *)(sc_desc + 16) = 1; // sample count
    *(u32 *)(sc_desc + 24) = 0x20; // render target output
    *(u32 *)(sc_desc + 28) = 2;
    *(u32 *)(sc_desc + 36) = 3; // flip sequential
    void *swapchain = 0;
    require(((i32(*)(void *, void *, u64, const void *, const void *, void *, void **))VT(factory)[15])(
                factory, queue, hwnd, sc_desc, 0, 0, &swapchain) == S_OK, 10);
    void *backbuffer = 0;
    require(((i32(*)(void *, u32, const u8 *, void **))VT(swapchain)[9])(
                swapchain, 0, IID_ID3D12Resource, &backbuffer) == S_OK, 11);
    u8 h_desc[16]; zero_bytes(h_desc, sizeof(h_desc));
    *(u32 *)(h_desc + 0) = 2; // RTV
    *(u32 *)(h_desc + 4) = 1;
    void *heap = 0;
    require(((i32(*)(void *, const void *, const u8 *, void **))VT(device)[14])(
                device, h_desc, IID_ID3D12DescriptorHeap, &heap) == S_OK, 12);
    // The public Win64 method returns its single-word handle in RAX.
    typedef struct { u64 ptr; } CpuHandle;
    CpuHandle handle = ((CpuHandle(*)(void *))VT(heap)[9])(heap);
    u64 rtv = handle.ptr;
    ((void(*)(void *, void *, const void *, u64))VT(device)[20])(device, backbuffer, 0, rtv);
    u8 b[32];
    barrier(b, backbuffer, 0, 4); // PRESENT -> RENDER_TARGET
    ((void(*)(void *, u32, const void *))VT(list)[26])(list, 1, b);
    const float color[4] = {1.0f, 0.0f, 0.0f, 1.0f};
    // No OM render-target bind is needed for an explicit RTV clear.
    ((void(*)(void *, u64, const float *, u32, const void *))VT(list)[48])(list, rtv, color, 0, 0);
    barrier(b, backbuffer, 4, 0); // RENDER_TARGET -> PRESENT
    ((void(*)(void *, u32, const void *))VT(list)[26])(list, 1, b);
    require(((i32(*)(void *))VT(list)[9])(list) == S_OK, 13);
    void *lists[1] = {list};
    ((void(*)(void *, u32, void **))VT(queue)[10])(queue, 1, lists);
    require(((i32(*)(void *, void *, u64))VT(queue)[14])(queue, fence, 1) == S_OK, 14);
    require(((i32(*)(void *, u64, u64))VT(fence)[9])(fence, 1, event) == S_OK, 15);
    require(WaitForSingleObject(event, 5000) == 0, 16);
    require(((u64(*)(void *))VT(fence)[8])(fence) >= 1, 17);
    require(((i32(*)(void *, u32, u32))VT(swapchain)[8])(swapchain, 1, 0) == S_OK, 18);
    u32 count = 0;
    require(((i32(*)(void *, u32 *))VT(swapchain)[17])(swapchain, &count) == S_OK && count == 1, 19);
    release(heap); release(backbuffer); release(swapchain); release(fence);
    require(CloseHandle(event) != 0, 20);
    release(list); release(alloc); release(queue); release(device); release(factory);
    require(DestroyWindow(hwnd) != 0, 21);
    require(UnregisterClassA(cls, 0) != 0, 22);
    ExitProcess(0);
}
